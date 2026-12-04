//! Provider credentials and signed-out registrations in the Hya data directory.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use arc_swap::ArcSwap;
use std::path::{Component, Path, PathBuf};
use std::{fmt, fs, io};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(crate) use hya_provider::OAuthCredential;

/// Saved credential for one provider ID.
///
/// Implements a manual [`fmt::Debug`] that redacts secret tokens.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthCredential {
    /// Static API key / pasted bearer token.
    Api {
        /// Raw token string stored in the JSON `token` field.
        token: String,
    },
    /// OAuth subscription credential with refresh support.
    OAuth(OAuthCredential),
    /// Saved OAuth registration whose tokens were cleared.
    SignedOut(SignedOutAccount),
}

/// A saved OAuth registration with no bearer, refresh, or ID token.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct SignedOutAccount {
    /// Type of the flow that issued the registration.
    pub oauth_type: String,
    /// Issued OAuth client id to reuse on sign-in.
    pub client_id: String,
    /// Account id reported by the OAuth flow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Email from the last ID token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

impl SignedOutAccount {
    pub(crate) fn hint(&self, provider: &str, id: u32) -> String {
        format!(
            "`{provider}` account {id} is signed out; run `hya auth login {provider} --oauth {} --account {id}`",
            self.oauth_type
        )
    }
}

impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { .. } => f.debug_struct("Api").field("token", &"[REDACTED]").finish(),
            Self::OAuth(oauth) => f.debug_tuple("OAuth").field(oauth).finish(),
            Self::SignedOut(account) => f.debug_tuple("SignedOut").field(account).finish(),
        }
    }
}

/// Validate that `provider` is a safe single-segment provider ID
/// (no path separators, traversal segments, leading dot, whitespace, or
/// control characters).
///
/// # Errors
/// Returns [`std::io::ErrorKind::InvalidInput`] when `provider` is unsafe.
pub(crate) fn validate_provider_id(provider: &str) -> std::io::Result<()> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid provider id '{provider}'"),
        )
    };
    if provider.is_empty()
        || provider.starts_with('.')
        || provider.contains("..")
        || provider.contains('/')
        || provider.contains('\\')
        || provider.contains('\0')
        || provider
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid());
    }
    let mut components = Path::new(provider).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(invalid()),
    }
}

impl AuthCredential {
    /// Whether this account currently holds credentials.
    #[must_use]
    pub(crate) fn signed_in(&self) -> bool {
        !matches!(self, Self::SignedOut(_))
    }

    fn reject_retired_oauth(&self, provider: &str) -> io::Result<()> {
        let oauth_type = match self {
            Self::OAuth(credential) => &credential.oauth_type,
            Self::SignedOut(account) => &account.oauth_type,
            Self::Api { .. } => return Ok(()),
        };
        if oauth_type == "openai-codex" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::app::oauth::legacy_codex_hint(provider),
            ));
        }
        Ok(())
    }

    /// Bearer material currently usable for HTTP Authorization, or empty after sign-out.
    #[must_use]
    pub fn access_token(&self) -> &str {
        match self {
            Self::Api { token } => token,
            Self::OAuth(oauth) => oauth.access_token.as_str(),
            Self::SignedOut(_) => "",
        }
    }

    /// OAuth metadata when this credential is OAuth-backed.
    #[must_use]
    pub fn oauth(&self) -> Option<&OAuthCredential> {
        match self {
            Self::OAuth(oauth) => Some(oauth),
            Self::Api { .. } | Self::SignedOut(_) => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StoredCredential {
    Api { token: String },
    OAuth(#[serde(with = "StoredOAuth")] OAuthCredential),
}

#[derive(Clone)]
enum StoredAccount {
    SignedIn(StoredCredential),
    SignedOut(SignedOutAccount),
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "OAuthCredential")]
struct StoredOAuth {
    oauth_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    access_token: String,
    refresh_token: String,
    expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
}

impl StoredCredential {
    fn into_credential(self) -> io::Result<AuthCredential> {
        match self {
            Self::Api { token } => Ok(AuthCredential::Api {
                token: required_field(token, "token")?,
            }),
            Self::OAuth(mut oauth) => {
                oauth.oauth_type = required_field(oauth.oauth_type, "oauth_type")?;
                oauth.access_token = required_field(oauth.access_token, "access_token")?;
                oauth.refresh_token = required_field(oauth.refresh_token, "refresh_token")?;
                oauth.expires_at = required_field(oauth.expires_at, "expires_at")?;
                oauth.client_id = oauth.client_id.filter(|id| !id.is_empty());
                oauth.account_id = oauth.account_id.and_then(nonempty);
                oauth.id_token = oauth.id_token.and_then(nonempty);
                Ok(AuthCredential::OAuth(oauth))
            }
        }
    }
}

impl StoredAccount {
    fn into_credential(self) -> io::Result<AuthCredential> {
        match self {
            Self::SignedIn(credential) => credential.into_credential(),
            Self::SignedOut(mut account) => {
                account.oauth_type = required_field(account.oauth_type, "oauth_type")?;
                account.client_id = required_field(account.client_id, "client_id")?;
                account.email = account.email.and_then(nonempty);
                account.account_id = account.account_id.and_then(nonempty);
                Ok(AuthCredential::SignedOut(account))
            }
        }
    }
}

impl From<&AuthCredential> for StoredAccount {
    fn from(credential: &AuthCredential) -> Self {
        match credential {
            AuthCredential::Api { token } => Self::SignedIn(StoredCredential::Api {
                token: token.clone(),
            }),
            AuthCredential::OAuth(oauth) => Self::SignedIn(StoredCredential::OAuth(oauth.clone())),
            AuthCredential::SignedOut(account) => Self::SignedOut(account.clone()),
        }
    }
}

/// One `auth.json` entry: a provider's accounts, or a lone credential (account 1).
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum StoredEntry {
    // String keys: untagged enums cannot deserialize integer map keys.
    Accounts {
        active: u32,
        accounts: BTreeMap<String, StoredCredential>,
    },
    Single(StoredCredential),
}

/// The accounts saved under one provider id; `active` is the one in use.
struct ProviderAccounts {
    active: u32,
    accounts: BTreeMap<u32, StoredAccount>,
}

type Registrations = BTreeMap<String, BTreeMap<u32, SignedOutAccount>>;

struct AuthEntries {
    providers: BTreeMap<String, ProviderAccounts>,
    registrations_on_disk: Registrations,
}

enum WriteOrder {
    CredentialsFirst,
    RegistrationsFirst,
}

impl ProviderAccounts {
    fn from_stored(provider: &str, entry: StoredEntry) -> io::Result<Self> {
        let (active, accounts) = match entry {
            StoredEntry::Single(credential) => (1, BTreeMap::from([(1, credential)])),
            StoredEntry::Accounts { active, accounts } => {
                let accounts = accounts
                    .into_iter()
                    .map(|(id, credential)| match id.parse::<u32>() {
                        Ok(id) => Ok((id, credential)),
                        Err(_) => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("provider `{provider}` has a non-numeric account id"),
                        )),
                    })
                    .collect::<io::Result<_>>()?;
                (active, accounts)
            }
        };
        if !accounts.contains_key(&active) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("provider `{provider}` has no active account {active}"),
            ));
        }
        Ok(Self {
            active,
            accounts: accounts
                .into_iter()
                .map(|(id, credential)| (id, StoredAccount::SignedIn(credential)))
                .collect(),
        })
    }

    fn into_stored(mut self) -> (Option<StoredEntry>, BTreeMap<u32, SignedOutAccount>) {
        self.select_active();
        let mut credentials = BTreeMap::new();
        let mut registrations = BTreeMap::new();
        for (id, account) in self.accounts {
            match account {
                StoredAccount::SignedIn(credential) => {
                    credentials.insert(id.to_string(), credential);
                }
                StoredAccount::SignedOut(registration) => {
                    registrations.insert(id, registration);
                }
            }
        }
        let entry = if credentials.is_empty() {
            None
        } else if credentials.len() == 1
            && let Some(credential) = credentials.remove("1")
        {
            Some(StoredEntry::Single(credential))
        } else {
            Some(StoredEntry::Accounts {
                active: self.active,
                accounts: credentials,
            })
        };
        (entry, registrations)
    }

    // If every account is signed out, keep an id to use in the sign-in hint.
    fn select_active(&mut self) {
        if self
            .accounts
            .get(&self.active)
            .is_some_and(|c| matches!(c, StoredAccount::SignedIn(_)))
        {
            return;
        }
        if let Some((&id, _)) = self
            .accounts
            .iter()
            .find(|(_, c)| matches!(c, StoredAccount::SignedIn(_)))
            .or_else(|| self.accounts.first_key_value())
        {
            self.active = id;
        }
    }

    fn active(&self) -> &StoredAccount {
        &self.accounts[&self.active]
    }
}

/// One saved account of a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAccount {
    /// Account id, unique within the provider: one more than the highest saved id.
    pub id: u32,
    /// Whether requests to the provider use this account.
    pub active: bool,
    /// The account's credential.
    pub credential: AuthCredential,
}

/// The identity a flow reported for an OAuth account: its account id, else
/// the ID-token email.
pub(crate) fn account_identity(oauth: &OAuthCredential) -> Option<String> {
    oauth
        .account_id
        .clone()
        .or_else(|| crate::app::oauth::id_token_email(oauth.id_token.as_deref()?))
}

/// Whether a login without a named account signed in to the saved account
/// `old`, so it replaces it. API keys are one account per provider. OAuth
/// accounts match only on positive evidence: the same issued client id (one
/// registration), or for flows without client ids the same identity.
fn same_account(old: &AuthCredential, new: &AuthCredential) -> bool {
    match (old, new) {
        (AuthCredential::Api { .. }, AuthCredential::Api { .. }) => true,
        (AuthCredential::OAuth(old), AuthCredential::OAuth(new)) => {
            old.oauth_type == new.oauth_type
                && match (&old.client_id, &new.client_id) {
                    (Some(old), Some(new)) => old == new,
                    (None, None) => {
                        account_identity(old).is_some_and(|id| Some(id) == account_identity(new))
                    }
                    _ => false,
                }
        }
        (AuthCredential::SignedOut(old), AuthCredential::OAuth(new)) => {
            old.oauth_type == new.oauth_type && new.client_id.as_ref() == Some(&old.client_id)
        }
        _ => false,
    }
}

fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn required_field(value: String, name: &str) -> io::Result<String> {
    nonempty(value)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("empty {name}")))
}

/// Storage for API and OAuth credentials keyed by provider ID.
pub trait CredentialStore: Send + Sync {
    /// Load the active account's credential, returning `None` for an unknown provider.
    fn load(&self, provider: &str) -> io::Result<Option<AuthCredential>>;

    /// Save a credential as the provider's active account: it replaces the
    /// same account (the API key, or the same OAuth account) or adds a new
    /// one. Returns the account id.
    fn save(&self, provider: &str, credential: &AuthCredential) -> io::Result<u32>;

    /// Remove all of a provider's accounts and return whether it had any.
    fn remove(&self, provider: &str) -> io::Result<bool>;

    /// List provider IDs with stored credentials in sorted order.
    fn list(&self) -> io::Result<Vec<String>>;
}

/// One JSON file containing credentials for all providers.
///
/// Writes lock a sidecar across the entire read-modify-write and atomically
/// replace the file. On Unix, new directories and files use private modes.
pub struct JsonFileCredentialStore {
    path: PathBuf,
}

impl JsonFileCredentialStore {
    /// Use the given file as the credential store.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn registrations_path(&self) -> PathBuf {
        self.path.with_file_name("auth-registrations.json")
    }

    fn read(&self) -> io::Result<BTreeMap<String, ProviderAccounts>> {
        let _lock = self.lock()?;
        Ok(self.read_locked()?.providers)
    }

    fn read_locked(&self) -> io::Result<AuthEntries> {
        let entries: BTreeMap<String, StoredEntry> = read_auth_json(&self.path)?;
        let mut providers = entries
            .into_iter()
            .map(|(provider, entry)| {
                validate_provider_id(&provider)?;
                let accounts = ProviderAccounts::from_stored(&provider, entry)?;
                Ok((provider, accounts))
            })
            .collect::<io::Result<BTreeMap<_, _>>>()?;
        let registrations_on_disk: Registrations = read_auth_json(&self.registrations_path())?;
        for (provider, registrations) in &registrations_on_disk {
            validate_provider_id(provider)?;
            if registrations.is_empty() {
                continue;
            }
            let saved = providers
                .entry(provider.clone())
                .or_insert_with(|| ProviderAccounts {
                    active: 0,
                    accounts: BTreeMap::new(),
                });
            for (&id, registration) in registrations {
                saved
                    .accounts
                    .entry(id)
                    .or_insert_with(|| StoredAccount::SignedOut(registration.clone()));
            }
            saved.select_active();
        }
        Ok(AuthEntries {
            providers,
            registrations_on_disk,
        })
    }

    fn lock(&self) -> io::Result<fs::File> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(parent)?;
        }
        crate::app::agent_model_config::lock_for(&self.path).map_err(io::Error::other)
    }

    fn logout_lock_path(&self, provider: &str, id: u32) -> PathBuf {
        self.path
            .with_extension(format!("logout-{provider}-{id}.lock"))
    }

    fn check_logout(&self, provider: &str, id: u32) -> io::Result<bool> {
        let file = match fs::File::open(self.logout_lock_path(provider, id)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("`{provider}` account {id} is signing out"),
            )),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    fn invalidate_cache(&self) {
        if let Some(cache) = self
            .path
            .parent()
            .and_then(|dir| AUTH_CACHES.load().get(dir).and_then(Weak::upgrade))
        {
            cache.changes.invalidate();
        }
    }

    // The final write is a compare-and-replace under the sidecar lock.
    // An external login or logout during the HTTP request wins.
    pub(crate) fn save_refresh(
        &self,
        provider: &str,
        previous: &OAuthCredential,
        refreshed: OAuthCredential,
    ) -> io::Result<bool> {
        let _lock = self.lock()?;
        let mut entries = self.read_locked()?;
        let Some(saved) = entries.providers.get_mut(provider) else {
            return Ok(false);
        };
        // The refreshed account may no longer be the active one.
        let mut refreshed_account = None;
        for (id, stored) in &saved.accounts {
            if stored
                .clone()
                .into_credential()
                .is_ok_and(|current| current.oauth() == Some(previous))
            {
                refreshed_account = Some(*id);
            }
        }
        let Some(id) = refreshed_account else {
            return Ok(false);
        };
        match self.check_logout(provider, id) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(false),
            Err(error) => return Err(error),
        }
        saved.accounts.insert(
            id,
            StoredAccount::SignedIn(StoredCredential::OAuth(refreshed)),
        );
        self.write(entries, WriteOrder::CredentialsFirst)?;
        Ok(true)
    }

    fn write(&self, entries: AuthEntries, order: WriteOrder) -> io::Result<()> {
        let mut credentials = BTreeMap::new();
        let mut registrations = BTreeMap::new();
        for (provider, accounts) in entries.providers {
            let (entry, signed_out) = accounts.into_stored();
            if let Some(entry) = entry {
                credentials.insert(provider.clone(), entry);
            }
            if !signed_out.is_empty() {
                registrations.insert(provider, signed_out);
            }
        }
        let write_credentials = || write_auth_json(&self.path, &credentials);
        let write_registrations = || {
            if registrations != entries.registrations_on_disk {
                write_auth_json(&self.registrations_path(), &registrations)?;
            }
            Ok(())
        };
        // If interrupted between the replacements, the signed-in entry wins
        // any collision. Keep the registration until re-login is persisted,
        // and persist it before deleting the credentials during logout.
        let result = match order {
            WriteOrder::CredentialsFirst => {
                write_credentials().and_then(|()| write_registrations())
            }
            WriteOrder::RegistrationsFirst => {
                write_registrations().and_then(|()| write_credentials())
            }
        };
        self.invalidate_cache();
        result
    }
}

fn read_auth_json<T: Default + DeserializeOwned>(path: &Path) -> io::Result<T> {
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("read {}: {error}", path.display()),
            ));
        }
    };
    // Serde errors can include the offending input, which may be a token.
    serde_json::from_slice(&content).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid credential JSON in {} at line {}, column {}",
                path.display(),
                error.line(),
                error.column()
            ),
        )
    })
}

fn write_auth_json(path: &Path, entries: &impl Serialize) -> io::Result<()> {
    let body = serde_json::to_string_pretty(entries).map_err(io::Error::other)?;
    crate::app::agent_model_config::atomic_replace(path, &body, None).map_err(io::Error::other)
}

pub(crate) struct CachedCredential {
    id: u32,
    credential: AuthCredential,
    expiry: Option<Result<time::OffsetDateTime, String>>,
}

impl CachedCredential {
    fn new(id: u32, credential: AuthCredential) -> Self {
        let expiry = credential.oauth().map(|oauth| {
            crate::app::oauth::parse_expires_at(&oauth.expires_at).map_err(|error| match error {
                hya_provider::OAuthError::Protocol(detail) => detail,
                other => other.to_string(),
            })
        });
        Self {
            id,
            credential,
            expiry,
        }
    }

    pub(crate) fn expired(&self, skew: time::Duration) -> Result<bool, hya_provider::OAuthError> {
        let Some(expiry) = &self.expiry else {
            return Ok(false);
        };
        expiry
            .as_ref()
            .map(|expires| time::OffsetDateTime::now_utc() + skew >= *expires)
            .map_err(|detail| hya_provider::OAuthError::Protocol(detail.clone()))
    }

    pub(crate) fn credential(&self) -> &AuthCredential {
        &self.credential
    }
}

#[derive(PartialEq, Eq)]
struct FileFingerprint {
    modified: Option<std::time::SystemTime>,
    size: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileFingerprint {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(metadata) => {
                #[cfg(unix)]
                use std::os::unix::fs::MetadataExt as _;
                Ok(Some(Self {
                    modified: metadata.modified().ok(),
                    size: metadata.len(),
                    #[cfg(unix)]
                    identity: (
                        metadata.dev(),
                        metadata.ino(),
                        metadata.mtime(),
                        metadata.mtime_nsec(),
                    ),
                }))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

struct AuthSnapshot {
    generation: Option<u64>,
    fingerprint: Option<FileFingerprint>,
    registrations_fingerprint: Option<FileFingerprint>,
    entries: HashMap<String, Result<Arc<CachedCredential>, io::Error>>,
}

pub(crate) struct CachedAuth {
    store: JsonFileCredentialStore,
    changes: crate::app::file_changes::FileChanges,
    snapshot: arc_swap::ArcSwapOption<AuthSnapshot>,
    reload: Mutex<()>,
    #[cfg(test)]
    slow_paths: std::sync::atomic::AtomicUsize,
    refreshes: ArcSwap<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

static AUTH_CACHES: LazyLock<ArcSwap<HashMap<PathBuf, Weak<CachedAuth>>>> =
    LazyLock::new(ArcSwap::default);

pub(crate) fn cached_auth(dir: &Path) -> Arc<CachedAuth> {
    if let Some(cache) = AUTH_CACHES.load().get(dir).and_then(Weak::upgrade) {
        return cache;
    }
    static CREATE: Mutex<()> = Mutex::new(());
    let _creation = CREATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cache) = AUTH_CACHES.load().get(dir).and_then(Weak::upgrade) {
        return cache;
    }
    let cache = Arc::new(CachedAuth {
        store: JsonFileCredentialStore::new(auth_file_in(dir)),
        changes: crate::app::file_changes::FileChanges::new(),
        snapshot: arc_swap::ArcSwapOption::empty(),
        reload: Mutex::new(()),
        #[cfg(test)]
        slow_paths: std::sync::atomic::AtomicUsize::new(0),
        refreshes: ArcSwap::default(),
    });
    let mut live = (**AUTH_CACHES.load()).clone();
    live.retain(|_, entry| entry.strong_count() != 0);
    live.insert(dir.to_path_buf(), Arc::downgrade(&cache));
    AUTH_CACHES.store(Arc::new(live));
    cache
}

impl CachedAuth {
    #[cfg(test)]
    pub(crate) fn is_watched(&self) -> bool {
        self.changes.native_generation().is_some()
    }

    #[cfg(test)]
    pub(crate) fn slow_paths(&self) -> usize {
        self.slow_paths.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn store(&self) -> &JsonFileCredentialStore {
        &self.store
    }

    pub(crate) fn refresh_lock(&self, provider: &str) -> Arc<tokio::sync::Mutex<()>> {
        if let Some(lock) = self.refreshes.load().get(provider) {
            return Arc::clone(lock);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let previous = self.refreshes.rcu(|current| {
            if current.contains_key(provider) {
                return Arc::clone(current);
            }
            let mut next = (**current).clone();
            next.insert(provider.to_owned(), Arc::clone(&lock));
            Arc::new(next)
        });
        previous.get(provider).cloned().unwrap_or(lock)
    }

    pub(crate) fn credential(
        &self,
        provider: &str,
        mut force: bool,
    ) -> io::Result<Option<Arc<CachedCredential>>> {
        validate_provider_id(provider)?;
        loop {
            let snapshot = self.snapshot(force)?;
            let entry = snapshot.credential(provider)?;
            let Some(entry) = entry else { return Ok(None) };
            entry.credential.reject_retired_oauth(provider)?;
            match &entry.credential {
                AuthCredential::SignedOut(account) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        account.hint(provider, entry.id),
                    ));
                }
                AuthCredential::OAuth(_) => {
                    // A logout can finish before the file watcher sees the replacement.
                    if self.store.check_logout(provider, entry.id)?
                        && FileFingerprint::read(&self.store.path)? != snapshot.fingerprint
                    {
                        force = true;
                        continue;
                    }
                }
                AuthCredential::Api { .. } => {}
            }
            return Ok(Some(entry));
        }
    }

    fn snapshot(&self, force: bool) -> io::Result<Arc<AuthSnapshot>> {
        let snapshot = self.snapshot.load();
        let generation = self.changes.native_generation();
        if !force
            && generation.is_some()
            && let Some(snapshot) = snapshot.as_ref()
            && snapshot.generation == generation
        {
            return Ok(Arc::clone(snapshot));
        }
        drop(snapshot);
        #[cfg(test)]
        self.slow_paths
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _reload = self
            .reload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = self.changes.native_generation();
        let fingerprint = FileFingerprint::read(&self.store.path)?;
        let registrations_path = self.store.registrations_path();
        let registrations_fingerprint = FileFingerprint::read(&registrations_path)?;
        if !force
            && let Some(snapshot) = self.snapshot.load().as_ref()
            && snapshot.fingerprint == fingerprint
            && snapshot.registrations_fingerprint == registrations_fingerprint
            && snapshot.generation == generation
        {
            return Ok(Arc::clone(snapshot));
        }
        self.changes.set_paths([
            (
                self.store.path.clone(),
                crate::app::file_changes::WatchPath::File,
            ),
            (
                registrations_path,
                crate::app::file_changes::WatchPath::File,
            ),
        ]);
        // The generation and fingerprint precede the read so a replacement
        // racing this load cannot be marked as already observed.
        let snapshot = Arc::new(AuthSnapshot {
            generation,
            fingerprint,
            registrations_fingerprint,
            entries: self
                .store
                .read()?
                .into_iter()
                .map(|(id, entry)| {
                    (
                        id,
                        entry
                            .active()
                            .clone()
                            .into_credential()
                            .map(|credential| CachedCredential::new(entry.active, credential))
                            .map(Arc::new),
                    )
                })
                .collect(),
        });
        self.snapshot.store(Some(Arc::clone(&snapshot)));
        Ok(snapshot)
    }
}

impl AuthSnapshot {
    fn credential(&self, provider: &str) -> io::Result<Option<Arc<CachedCredential>>> {
        self.entries
            .get(provider)
            .map(|entry| {
                entry
                    .as_ref()
                    .map(Arc::clone)
                    .map_err(|error| io::Error::new(error.kind(), error.to_string()))
            })
            .transpose()
    }
}

impl CredentialStore for JsonFileCredentialStore {
    fn load(&self, provider: &str) -> io::Result<Option<AuthCredential>> {
        validate_provider_id(provider)?;
        let credential = self
            .read()?
            .remove(provider)
            .map(|saved| saved.active().clone().into_credential())
            .transpose()?;
        if let Some(credential) = &credential {
            credential.reject_retired_oauth(provider)?;
        }
        Ok(credential)
    }

    fn save(&self, provider: &str, credential: &AuthCredential) -> io::Result<u32> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read_locked()?;
        let id = match entries.providers.get_mut(provider) {
            Some(saved) => {
                let mut same = None;
                for (id, stored) in &saved.accounts {
                    // A corrupt account never matches, so the login is saved as a new account.
                    if stored
                        .clone()
                        .into_credential()
                        .is_ok_and(|old| same_account(&old, credential))
                    {
                        same = Some(*id);
                    }
                }
                let id = match same {
                    Some(id) => id,
                    None => saved
                        .accounts
                        .last_key_value()
                        .map_or(0, |(&id, _)| id)
                        .checked_add(1)
                        .ok_or_else(|| {
                            io::Error::other(format!("`{provider}` has exhausted its account ids"))
                        })?,
                };
                saved.accounts.insert(id, credential.into());
                saved.active = id;
                id
            }
            None => {
                entries.providers.insert(
                    provider.to_owned(),
                    ProviderAccounts {
                        active: 1,
                        accounts: BTreeMap::from([(1, credential.into())]),
                    },
                );
                1
            }
        };
        self.write(entries, WriteOrder::CredentialsFirst)?;
        Ok(id)
    }

    fn remove(&self, provider: &str) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read_locked()?;
        if entries.providers.remove(provider).is_none() {
            return Ok(false);
        }
        self.write(entries, WriteOrder::RegistrationsFirst)?;
        Ok(true)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.read()?.into_keys().collect())
    }
}

impl JsonFileCredentialStore {
    /// A provider's accounts in id order; empty for an unknown provider.
    pub(crate) fn accounts(&self, provider: &str) -> io::Result<Vec<SavedAccount>> {
        validate_provider_id(provider)?;
        let Some(saved) = self.read()?.remove(provider) else {
            return Ok(Vec::new());
        };
        saved
            .accounts
            .into_iter()
            .map(|(id, stored)| {
                Ok(SavedAccount {
                    id,
                    active: id == saved.active && !matches!(stored, StoredAccount::SignedOut(_)),
                    credential: stored.into_credential()?,
                })
            })
            .collect()
    }

    /// Remove one account. When it was active, the lowest signed-in id becomes
    /// active. Returns the removed credential, or `None` for an unknown account.
    #[cfg(test)]
    pub(crate) fn remove_account(
        &self,
        provider: &str,
        id: u32,
    ) -> io::Result<Option<AuthCredential>> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read_locked()?;
        let Some(saved) = entries.providers.get_mut(provider) else {
            return Ok(None);
        };
        let Some(removed) = saved.accounts.remove(&id) else {
            return Ok(None);
        };
        if saved.accounts.is_empty() {
            entries.providers.remove(provider);
        }
        self.write(entries, WriteOrder::RegistrationsFirst)?;
        removed.into_credential().map(Some)
    }

    /// Reserve an account for logout so new requests cannot use it during revocation.
    pub(crate) fn begin_logout(
        &self,
        provider: &str,
        id: u32,
    ) -> io::Result<Option<AccountLogout<'_>>> {
        validate_provider_id(provider)?;
        let _write = self.lock()?;
        let Some(stored) = self
            .read_locked()?
            .providers
            .remove(provider)
            .and_then(|mut saved| saved.accounts.remove(&id))
        else {
            return Ok(None);
        };
        let path = self.logout_lock_path(provider, id);
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let lock = options.open(path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::other(format!(
                    "`{provider}` account {id} is already signing out"
                )));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(Some(AccountLogout {
            store: self,
            provider: provider.to_owned(),
            id,
            credential: stored.into_credential()?,
            _lock: lock,
        }))
    }

    /// Replace account `id` with a new login of it and make it active.
    /// Returns `false` for an unknown account.
    pub(crate) fn replace_account(
        &self,
        provider: &str,
        id: u32,
        credential: &AuthCredential,
    ) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read_locked()?;
        match entries.providers.get_mut(provider) {
            Some(saved) if saved.accounts.contains_key(&id) => {
                saved.accounts.insert(id, credential.into());
                saved.active = id;
            }
            _ => return Ok(false),
        }
        self.write(entries, WriteOrder::CredentialsFirst)?;
        Ok(true)
    }

    /// Make an account the active one. Returns `false` for an unknown account.
    pub(crate) fn activate(&self, provider: &str, id: u32) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read_locked()?;
        let Some(saved) = entries.providers.get_mut(provider) else {
            return Ok(false);
        };
        match saved.accounts.get(&id) {
            Some(StoredAccount::SignedOut(account)) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    account.hint(provider, id),
                ));
            }
            Some(credential) => {
                credential
                    .clone()
                    .into_credential()?
                    .reject_retired_oauth(provider)?;
                saved.active = id;
            }
            None => return Ok(false),
        }
        self.write(entries, WriteOrder::CredentialsFirst)?;
        Ok(true)
    }
}

/// An account reserved for logout until this guard is dropped.
pub(crate) struct AccountLogout<'a> {
    store: &'a JsonFileCredentialStore,
    provider: String,
    id: u32,
    credential: AuthCredential,
    _lock: fs::File,
}

impl AccountLogout<'_> {
    /// Credential to revoke before clearing the local tokens.
    pub(crate) fn credential(&self) -> &AuthCredential {
        &self.credential
    }

    /// Finish logout, keeping the issued registration unless asked to forget it.
    pub(crate) fn finish(self, forget: bool) -> io::Result<()> {
        if !forget && !self.credential.signed_in() {
            return Err(io::Error::other(format!(
                "`{}` account {} is already signed out; use `hya auth logout {} {} --forget` to remove it",
                self.provider, self.id, self.provider, self.id
            )));
        }
        let _write = self.store.lock()?;
        let mut entries = self.store.read_locked()?;
        let saved = entries
            .providers
            .get_mut(&self.provider)
            .ok_or_else(|| self.changed())?;
        if saved
            .accounts
            .get(&self.id)
            .cloned()
            .map(StoredAccount::into_credential)
            .transpose()?
            .as_ref()
            != Some(&self.credential)
        {
            return Err(self.changed());
        }
        let retained = self
            .credential
            .oauth()
            .filter(|_| !forget)
            .and_then(|oauth| {
                Some(SignedOutAccount {
                    oauth_type: oauth.oauth_type.clone(),
                    client_id: oauth.client_id.clone()?,
                    account_id: oauth.account_id.clone(),
                    email: oauth
                        .id_token
                        .as_deref()
                        .and_then(crate::app::oauth::id_token_email),
                })
            });
        if let Some(account) = retained {
            saved
                .accounts
                .insert(self.id, StoredAccount::SignedOut(account));
        } else {
            saved.accounts.remove(&self.id);
        }
        if saved.accounts.is_empty() {
            entries.providers.remove(&self.provider);
        }
        self.store.write(entries, WriteOrder::RegistrationsFirst)
    }

    fn changed(&self) -> io::Error {
        io::Error::other(format!(
            "`{}` account {} changed during logout",
            self.provider, self.id
        ))
    }
}

/// Resolve the Hya data directory that contains the credential store.
pub(crate) fn auth_dir() -> Option<PathBuf> {
    hya_version::paths::data_dir()
}

/// Resolve the default credential file under the Hya data directory.
pub(crate) fn auth_file_path() -> Option<PathBuf> {
    auth_dir().as_deref().map(auth_file_in)
}

/// Resolve the credential file under an explicit data directory.
pub(crate) fn auth_file_in(dir: &Path) -> PathBuf {
    dir.join("auth.json")
}

pub(crate) const MISSING_DATA_DIR: &str =
    "no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)";

/// Open the credential store at the default data path.
pub(crate) fn default_store() -> io::Result<JsonFileCredentialStore> {
    auth_file_path()
        .map(JsonFileCredentialStore::new)
        .ok_or_else(|| io::Error::other(MISSING_DATA_DIR))
}

/// Save a plain API token for `provider` in the given data directory.
#[cfg(test)]
pub(crate) fn save_token_in(dir: &Path, provider: &str, token: &str) -> io::Result<u32> {
    save_credential_in(dir, provider, &api_credential(token))
}

/// Save a full credential for `provider` in the given data directory.
#[cfg(test)]
pub(crate) fn save_credential_in(
    dir: &Path,
    provider: &str,
    credential: &AuthCredential,
) -> io::Result<u32> {
    JsonFileCredentialStore::new(auth_file_in(dir)).save(provider, credential)
}

/// List provider IDs with saved credentials in the given data directory.
pub(crate) fn list_tokens_in(dir: &Path) -> io::Result<Vec<String>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).list()
}

/// Remove the credential for `provider` from the given data directory.
#[cfg(test)]
pub(crate) fn remove_token_in(dir: &Path, provider: &str) -> io::Result<bool> {
    JsonFileCredentialStore::new(auth_file_in(dir)).remove(provider)
}

/// Load the bearer access token for `provider` from the given data directory.
pub fn load_token_in(dir: &Path, provider: &str) -> io::Result<Option<String>> {
    Ok(load_credential_in(dir, provider)?
        .filter(AuthCredential::signed_in)
        .map(|credential| credential.access_token().to_string()))
}

/// Load the full credential for `provider` from the given data directory.
pub(crate) fn load_credential_in(dir: &Path, provider: &str) -> io::Result<Option<AuthCredential>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).load(provider)
}

fn api_credential(token: &str) -> AuthCredential {
    AuthCredential::Api {
        token: token.trim().to_string(),
    }
}

/// Save a plain API token for `provider` in the default store.
pub(crate) fn save_token(provider: &str, token: &str) -> io::Result<u32> {
    save_credential(provider, &api_credential(token))
}

/// Save a full credential for `provider` in the default store.
pub(crate) fn save_credential(provider: &str, credential: &AuthCredential) -> io::Result<u32> {
    default_store()?.save(provider, credential)
}

/// List provider IDs with saved credentials in the default store.
pub(crate) fn list_tokens() -> io::Result<Vec<String>> {
    default_store()?.list()
}

/// List the accounts of `provider` in the given data directory.
pub fn accounts_in(dir: &Path, provider: &str) -> io::Result<Vec<SavedAccount>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).accounts(provider)
}

/// Remove every saved account of `provider` from the default store.
pub(crate) fn remove_token(provider: &str) -> io::Result<bool> {
    default_store()?.remove(provider)
}

/// Load the full credential for `provider` from the default store, if available.
pub fn load_credential(provider: &str) -> io::Result<Option<AuthCredential>> {
    match auth_file_path() {
        Some(path) => JsonFileCredentialStore::new(path).load(provider),
        None => Ok(None),
    }
}

/// Load the bearer access token for `provider` from the default store.
pub fn load_token(provider: &str) -> io::Result<Option<String>> {
    Ok(load_credential(provider)?
        .filter(AuthCredential::signed_in)
        .map(|credential| credential.access_token().to_string()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn tempdir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let serial = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hya-auth-{nanos}-{serial}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn api_and_oauth_credentials_round_trip_list_and_remove() {
        let dir = tempdir();
        assert_eq!(load_token_in(&dir, "anthropic").unwrap(), None);
        save_token_in(&dir, "anthropic", "  tok-123\n").unwrap();
        let special = r#"sk-a:b"c\d e"#;
        save_token_in(&dir, "openai", special).unwrap();
        std::fs::write(dir.join("notes.txt"), "ignore").unwrap();

        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(auth_file_in(&dir)).unwrap()).unwrap();
        assert_eq!(
            stored["anthropic"],
            serde_json::json!({"type": "api", "token": "tok-123"})
        );
        assert_eq!(
            load_token_in(&dir, "anthropic").unwrap().as_deref(),
            Some("tok-123")
        );
        assert_eq!(
            load_token_in(&dir, "openai").unwrap().as_deref(),
            Some(special)
        );
        assert_eq!(list_tokens_in(&dir).unwrap(), vec!["anthropic", "openai"]);
        assert!(
            remove_token_in(&dir, "openai").unwrap() && !remove_token_in(&dir, "missing").unwrap()
        );
        assert_eq!(list_tokens_in(&dir).unwrap(), vec!["anthropic"]);

        let oauth = AuthCredential::OAuth(OAuthCredential {
            oauth_type: "chatgpt-plan".into(),
            client_id: Some("issued-client".into()),
            access_token: "access-abc".into(),
            refresh_token: "refresh-xyz".into(),
            expires_at: "2026-07-22T12:00:00Z".into(),
            account_id: Some("acct-1".into()),
            id_token: Some("id.jwt".into()),
        });
        save_credential_in(&dir, "codex", &oauth).unwrap();
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(auth_file_in(&dir)).unwrap()).unwrap();
        assert_eq!(stored["codex"]["client_id"], "issued-client");
        assert_eq!(
            load_token_in(&dir, "codex").unwrap().as_deref(),
            Some("access-abc")
        );
        assert_eq!(load_credential_in(&dir, "codex").unwrap(), Some(oauth));
    }

    fn oauth(account: &str, access: &str) -> AuthCredential {
        AuthCredential::OAuth(OAuthCredential {
            oauth_type: "chatgpt-plan".into(),
            client_id: None,
            access_token: access.into(),
            refresh_token: format!("refresh-{access}"),
            expires_at: "2030-01-01T00:00:00Z".into(),
            account_id: Some(account.into()),
            id_token: None,
        })
    }

    #[test]
    fn accounts_add_replace_switch_refresh_and_remove() {
        let dir = tempdir();
        let store = JsonFileCredentialStore::new(auth_file_in(&dir));
        assert_eq!(store.save("chatgpt", &oauth("alice", "a1")).unwrap(), 1);
        assert_eq!(store.save("chatgpt", &oauth("bob", "b1")).unwrap(), 2);
        // A second login of the same account replaces it and makes it active.
        assert_eq!(store.save("chatgpt", &oauth("alice", "a2")).unwrap(), 1);
        assert_eq!(store.load("chatgpt").unwrap(), Some(oauth("alice", "a2")));
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(auth_file_in(&dir)).unwrap()).unwrap();
        assert_eq!(stored["chatgpt"]["active"], 1);
        assert_eq!(stored["chatgpt"]["accounts"]["2"]["access_token"], "b1");

        assert!(store.activate("chatgpt", 2).unwrap() && !store.activate("chatgpt", 9).unwrap());
        assert_eq!(
            load_token_in(&dir, "chatgpt").unwrap().as_deref(),
            Some("b1")
        );
        // A refresh started on account 1 lands there even though 2 is now active.
        let AuthCredential::OAuth(refreshed) = oauth("alice", "a3") else {
            unreachable!()
        };
        let AuthCredential::OAuth(previous) = oauth("alice", "a2") else {
            unreachable!()
        };
        assert!(store.save_refresh("chatgpt", &previous, refreshed).unwrap());
        let accounts = store.accounts("chatgpt").unwrap();
        assert_eq!(
            accounts,
            vec![
                SavedAccount {
                    id: 1,
                    active: false,
                    credential: oauth("alice", "a3")
                },
                SavedAccount {
                    id: 2,
                    active: true,
                    credential: oauth("bob", "b1")
                },
            ]
        );

        // Removing the active account activates the lowest remaining id.
        assert_eq!(
            store.remove_account("chatgpt", 2).unwrap(),
            Some(oauth("bob", "b1"))
        );
        assert_eq!(store.remove_account("chatgpt", 2).unwrap(), None);
        assert_eq!(store.load("chatgpt").unwrap(), Some(oauth("alice", "a3")));
        assert_eq!(store.save("chatgpt", &oauth("carol", "c1")).unwrap(), 2);
        assert_eq!(
            store.remove_account("chatgpt", 1).unwrap(),
            Some(oauth("alice", "a3"))
        );
        assert_eq!(
            store.remove_account("chatgpt", 2).unwrap(),
            Some(oauth("carol", "c1"))
        );
        assert_eq!(list_tokens_in(&dir).unwrap(), Vec::<String>::new());

        // Matching needs positive evidence: one subject with two issued
        // clients is two registrations, and credentials without an identity
        // never match.
        let registration = |client: &str, account: Option<&str>| {
            AuthCredential::OAuth(OAuthCredential {
                oauth_type: "chatgpt-plan".into(),
                client_id: Some(client.into()),
                access_token: format!("access-{client}"),
                refresh_token: "refresh".into(),
                expires_at: "2030-01-01T00:00:00Z".into(),
                account_id: account.map(str::to_owned),
                id_token: None,
            })
        };
        assert_eq!(
            store
                .save("multi", &registration("c1", Some("sub")))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .save("multi", &registration("c2", Some("sub")))
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .save("multi", &registration("c1", Some("sub")))
                .unwrap(),
            1
        );
        let anonymous = AuthCredential::OAuth(OAuthCredential {
            oauth_type: "grok-build".into(),
            client_id: None,
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            account_id: None,
            id_token: None,
        });
        assert_eq!(store.save("grok", &anonymous).unwrap(), 1);
        assert_eq!(store.save("grok", &anonymous).unwrap(), 2);
        // A named re-login replaces exactly that account.
        assert!(
            store
                .replace_account("multi", 2, &registration("c2", Some("sub")))
                .unwrap()
        );
        assert!(
            !store
                .replace_account("multi", 7, &registration("c7", None))
                .unwrap()
        );
        assert_eq!(
            store
                .accounts("multi")
                .unwrap()
                .into_iter()
                .map(|account| (account.id, account.active))
                .collect::<Vec<_>>(),
            vec![(1, false), (2, true)]
        );

        // An API key replaces the provider's API-key account.
        assert_eq!(save_token_in(&dir, "openai", "sk-1").unwrap(), 1);
        assert_eq!(save_token_in(&dir, "openai", "sk-2").unwrap(), 1);
        assert_eq!(
            load_token_in(&dir, "openai").unwrap().as_deref(),
            Some("sk-2")
        );
    }

    #[tokio::test]
    async fn signed_out_accounts_stop_requests_and_cannot_be_restored_by_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(auth_file_in(dir.path()));
        let cache = cached_auth(dir.path());
        store.save("other", &api_credential("other-key")).unwrap();
        let credential = |id: u32| OAuthCredential {
            oauth_type: "chatgpt-plan".into(),
            client_id: Some(format!("client-{id}")),
            access_token: format!("secret-access-{id}"),
            refresh_token: format!("secret-refresh-{id}"),
            expires_at: "2099-01-01T00:00:00Z".into(),
            account_id: Some(format!("account-{id}")),
            id_token: Some("e30.eyJlbWFpbCI6Im1lQGV4YW1wbGUuaW52YWxpZCJ9.secret-id-token".into()),
        };
        for id in 1..=3 {
            assert_eq!(
                store
                    .save("chatgpt", &AuthCredential::OAuth(credential(id)))
                    .unwrap(),
                id
            );
        }
        assert_eq!(cache.credential("chatgpt", false).unwrap().unwrap().id, 3);
        let logout = store.begin_logout("chatgpt", 3).unwrap().unwrap();
        let Err(pending) = cache.credential("chatgpt", false) else {
            panic!("account was usable while revoking")
        };
        assert!(pending.to_string().contains("is signing out"));
        assert!(
            !store
                .save_refresh("chatgpt", &credential(3), credential(3))
                .unwrap()
        );
        logout.finish(false).unwrap();
        assert!(
            !store
                .save_refresh("chatgpt", &credential(3), credential(3))
                .unwrap()
        );
        assert_eq!(
            store
                .accounts("chatgpt")
                .unwrap()
                .into_iter()
                .find(|a| a.active)
                .unwrap()
                .id,
            1
        );

        let json: serde_json::Value = read_auth_json(&store.path).unwrap();
        assert_eq!(json["chatgpt"]["active"], 1);
        assert_eq!(json["chatgpt"]["accounts"].as_object().unwrap().len(), 2);
        assert_eq!(json["chatgpt"]["accounts"]["1"]["type"], "oauth");
        assert_eq!(json["chatgpt"]["accounts"]["2"]["type"], "oauth");

        for id in 1..3 {
            store
                .begin_logout("chatgpt", id)
                .unwrap()
                .unwrap()
                .finish(false)
                .unwrap();
        }
        let hint = "`chatgpt` account 1 is signed out; run `hya auth login chatgpt --oauth chatgpt-plan --account 1`";
        let Err(error) = cache.credential("chatgpt", false) else {
            panic!("signed-out account was usable")
        };
        assert_eq!(error.to_string(), hint);
        assert_eq!(store.activate("chatgpt", 1).unwrap_err().to_string(), hint);
        assert!(
            store
                .accounts("chatgpt")
                .unwrap()
                .iter()
                .all(|account| !account.active)
        );
        assert_eq!(load_token_in(dir.path(), "chatgpt").unwrap(), None);
        // The 0.57.0 parser only accepts api and oauth credentials. The
        // remaining entry uses its original flat API credential form.
        let json: serde_json::Value = read_auth_json(&store.path).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"other": {"type": "api", "token": "other-key"}})
        );
        assert_eq!(
            load_token_in(dir.path(), "other").unwrap().as_deref(),
            Some("other-key")
        );
        assert!(matches!(
            store.load("chatgpt").unwrap(),
            Some(AuthCredential::SignedOut(_))
        ));
        let path = store.registrations_path();
        let json: serde_json::Value = read_auth_json(&path).unwrap();
        assert_eq!(
            json["chatgpt"]["3"],
            serde_json::json!({
                "oauth_type": "chatgpt-plan", "client_id": "client-3",
                "account_id": "account-3", "email": "me@example.invalid",
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn signed_in_downgrade_collision_wins_and_new_ids_include_registrations() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(auth_file_in(dir.path()));
        let registration = |id| SignedOutAccount {
            oauth_type: "chatgpt-plan".into(),
            client_id: format!("client-{id}"),
            account_id: None,
            email: None,
        };
        let path = store.registrations_path();
        write_auth_json(
            &path,
            &Registrations::from([(
                "chatgpt".into(),
                BTreeMap::from([(1, registration(1)), (3, registration(3))]),
            )]),
        )
        .unwrap();
        // An older Hya sees no signed-out registrations and allocates id 1.
        write_auth_json(
            &store.path,
            &serde_json::json!({
                "chatgpt": {"type": "api", "token": "downgrade-key"}
            }),
        )
        .unwrap();

        let accounts = store.accounts("chatgpt").unwrap();
        assert_eq!(
            accounts
                .iter()
                .map(|a| (a.id, a.active))
                .collect::<Vec<_>>(),
            [(1, true), (3, false)]
        );
        assert_eq!(accounts[0].credential, api_credential("downgrade-key"));
        assert_eq!(
            store
                .save("chatgpt", &oauth("new-account", "new-access"))
                .unwrap(),
            4
        );
        let registrations: Registrations = read_auth_json(&path).unwrap();
        assert_eq!(
            registrations["chatgpt"],
            BTreeMap::from([(3, registration(3))])
        );

        assert!(store.remove("chatgpt").unwrap());
        assert!(store.list().unwrap().is_empty());
        assert!(read_auth_json::<Registrations>(&path).unwrap().is_empty());
    }

    #[test]
    fn hand_written_malformed_and_unknown_oauth_type_documents() {
        let dir = tempdir();
        let path = auth_file_in(&dir);
        fs::write(&path, r#"{"hand":{"type":"api","token":"sk-hand"}}"#).unwrap();
        assert!(matches!(
            load_credential_in(&dir, "hand").unwrap(),
            Some(AuthCredential::Api { ref token }) if token == "sk-hand"
        ));
        fs::write(&path, r#"{"broken":{"type":"oauth","token":"x"}}"#).unwrap();
        assert_eq!(
            load_credential_in(&dir, "broken").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(
            &path,
            r#"{"unknown":{"type":"oauth","oauth_type":"other","access_token":"a","refresh_token":"r","expires_at":"x"}}"#,
        )
        .unwrap();
        assert!(matches!(
            load_credential_in(&dir, "unknown").unwrap(),
            Some(AuthCredential::OAuth(ref oauth))
                if oauth.oauth_type == "other" && oauth.client_id.is_none()
        ));
        fs::write(
            &path,
            r#"{"malformed":{"type":"sk-secret-from-invalid-json"}}"#,
        )
        .unwrap();
        let error = load_credential_in(&dir, "malformed").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("sk-secret-from-invalid-json"));
        fs::write(
            &path,
            r#"{"lost":{"active":2,"accounts":{"1":{"type":"api","token":"sk"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            load_credential_in(&dir, "lost").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn concurrent_saves_preserve_all_providers() {
        let root = tempdir();
        let dir = root.join("data");
        let ready = std::sync::Barrier::new(12);
        std::thread::scope(|scope| {
            for index in 0..12 {
                let (dir, ready) = (&dir, &ready);
                scope.spawn(move || {
                    ready.wait();
                    save_token_in(dir, &format!("provider-{index}"), "sk-test").unwrap();
                });
            }
        });
        assert_eq!(list_tokens_in(&dir).unwrap().len(), 12);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(auth_file_in(&dir))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_unsafe_provider_ids_for_save_load_and_remove() {
        let dir = tempdir();
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "../escape",
            "a/b",
            "a\\b",
            "bad..id",
            "has space",
            "tab\tid",
            "nul\0id",
        ] {
            let err = save_token_in(&dir, bad, "sk-test").unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "save {bad:?}");
            let err = load_credential_in(&dir, bad).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "load {bad:?}");
            let err = remove_token_in(&dir, bad).unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "remove {bad:?}"
            );
        }
    }

    #[test]
    fn auth_credential_debug_redacts_api_and_oauth_secrets() {
        let api = AuthCredential::Api {
            token: "sk-super-secret-api".into(),
        };
        let rendered = format!("{api:?}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        assert!(!rendered.contains("sk-super-secret-api"), "{rendered}");

        let oauth = AuthCredential::OAuth(OAuthCredential {
            oauth_type: "openai-codex".into(),
            client_id: None,
            access_token: "at-secret".into(),
            refresh_token: "rt-secret".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            account_id: Some("acct-1".into()),
            id_token: Some("id-secret".into()),
        });
        let rendered = format!("{oauth:?}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        assert!(!rendered.contains("at-secret"), "{rendered}");
        assert!(!rendered.contains("rt-secret"), "{rendered}");
        assert!(!rendered.contains("id-secret"), "{rendered}");
    }
}
