//! Provider credentials in `auth.json` under the Hya data directory.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use arc_swap::ArcSwap;
use std::path::{Component, Path, PathBuf};
use std::{fmt, fs, io};

use serde::{Deserialize, Serialize};

pub use hya_provider::OAuthCredential;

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
}

impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { .. } => f.debug_struct("Api").field("token", &"[REDACTED]").finish(),
            Self::OAuth(oauth) => f.debug_tuple("OAuth").field(oauth).finish(),
        }
    }
}

/// Validate that `provider` is a safe single-segment provider ID
/// (no path separators, traversal segments, leading dot, whitespace, or
/// control characters).
///
/// # Errors
/// Returns [`std::io::ErrorKind::InvalidInput`] when `provider` is unsafe.
pub fn validate_provider_id(provider: &str) -> std::io::Result<()> {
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
    /// Bearer material currently usable for HTTP Authorization.
    #[must_use]
    pub fn access_token(&self) -> &str {
        match self {
            Self::Api { token } => token,
            Self::OAuth(oauth) => oauth.access_token.as_str(),
        }
    }

    /// OAuth metadata when this credential is OAuth-backed.
    #[must_use]
    pub fn oauth(&self) -> Option<&OAuthCredential> {
        match self {
            Self::OAuth(oauth) => Some(oauth),
            Self::Api { .. } => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StoredCredential {
    Api { token: String },
    OAuth(#[serde(with = "StoredOAuth")] OAuthCredential),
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

impl From<&AuthCredential> for StoredCredential {
    fn from(credential: &AuthCredential) -> Self {
        match credential {
            AuthCredential::Api { token } => Self::Api {
                token: token.clone(),
            },
            AuthCredential::OAuth(oauth) => Self::OAuth(oauth.clone()),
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
    accounts: BTreeMap<u32, StoredCredential>,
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
        Ok(Self { active, accounts })
    }

    // A lone account 1 keeps the pre-account format, which older versions read.
    fn into_stored(mut self) -> StoredEntry {
        if self.accounts.len() == 1
            && let Some(credential) = self.accounts.remove(&1)
        {
            return StoredEntry::Single(credential);
        }
        StoredEntry::Accounts {
            active: self.active,
            accounts: self
                .accounts
                .into_iter()
                .map(|(id, credential)| (id.to_string(), credential))
                .collect(),
        }
    }

    fn active(&self) -> &StoredCredential {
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
        .or_else(|| crate::oauth::id_token_email(oauth.id_token.as_deref()?))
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

    fn read(&self) -> io::Result<BTreeMap<String, ProviderAccounts>> {
        let content = match fs::read(&self.path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("read {}: {error}", self.path.display()),
                ));
            }
        };
        // Serde errors can include the offending input, which may be a token.
        let entries: BTreeMap<String, StoredEntry> =
            serde_json::from_slice(&content).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid credential JSON in {} at line {}, column {}",
                        self.path.display(),
                        error.line(),
                        error.column()
                    ),
                )
            })?;
        entries
            .into_iter()
            .map(|(provider, entry)| {
                validate_provider_id(&provider)?;
                let accounts = ProviderAccounts::from_stored(&provider, entry)?;
                Ok((provider, accounts))
            })
            .collect()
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
        crate::agent_model_config::lock_for(&self.path).map_err(io::Error::other)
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
        let mut entries = self.read()?;
        let Some(saved) = entries.get_mut(provider) else {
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
        saved
            .accounts
            .insert(id, StoredCredential::OAuth(refreshed));
        self.write(entries)?;
        self.invalidate_cache();
        Ok(true)
    }

    fn write(&self, entries: BTreeMap<String, ProviderAccounts>) -> io::Result<()> {
        let entries: BTreeMap<String, StoredEntry> = entries
            .into_iter()
            .map(|(provider, accounts)| (provider, accounts.into_stored()))
            .collect();
        let body = serde_json::to_string_pretty(&entries).map_err(io::Error::other)?;
        crate::agent_model_config::atomic_replace(&self.path, &body, None).map_err(io::Error::other)
    }
}

pub(crate) struct CachedCredential {
    credential: AuthCredential,
    expiry: Option<Result<time::OffsetDateTime, String>>,
}

impl CachedCredential {
    fn new(credential: AuthCredential) -> Self {
        let expiry = credential.oauth().map(|oauth| {
            crate::oauth::parse_expires_at(&oauth.expires_at).map_err(|error| match error {
                hya_provider::OAuthError::Protocol(detail) => detail,
                other => other.to_string(),
            })
        });
        Self { credential, expiry }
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
    entries: HashMap<String, Result<Arc<CachedCredential>, io::Error>>,
}

pub(crate) struct CachedAuth {
    store: JsonFileCredentialStore,
    changes: crate::file_changes::FileChanges,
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
        changes: crate::file_changes::FileChanges::new(),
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
        force: bool,
    ) -> io::Result<Option<Arc<CachedCredential>>> {
        validate_provider_id(provider)?;
        let snapshot = self.snapshot.load();
        let generation = self.changes.native_generation();
        if !force
            && generation.is_some()
            && let Some(snapshot) = snapshot.as_ref()
            && snapshot.generation == generation
        {
            return snapshot.credential(provider);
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
        if !force
            && let Some(snapshot) = self.snapshot.load().as_ref()
            && snapshot.fingerprint == fingerprint
            && snapshot.generation == generation
        {
            return snapshot.credential(provider);
        }
        self.changes.set_paths([(
            self.store.path.clone(),
            crate::file_changes::WatchPath::File,
        )]);
        // The generation and fingerprint precede the read so a replacement
        // racing this load cannot be marked as already observed.
        let snapshot = Arc::new(AuthSnapshot {
            generation,
            fingerprint,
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
                            .map(CachedCredential::new)
                            .map(Arc::new),
                    )
                })
                .collect(),
        });
        let result = snapshot.credential(provider);
        self.snapshot.store(Some(snapshot));
        result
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
        self.read()?
            .remove(provider)
            .map(|saved| saved.active().clone().into_credential())
            .transpose()
    }

    fn save(&self, provider: &str, credential: &AuthCredential) -> io::Result<u32> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        let id = match entries.get_mut(provider) {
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
                let id = same
                    .unwrap_or_else(|| saved.accounts.last_key_value().map_or(1, |(id, _)| id + 1));
                saved.accounts.insert(id, credential.into());
                saved.active = id;
                id
            }
            None => {
                entries.insert(
                    provider.to_owned(),
                    ProviderAccounts {
                        active: 1,
                        accounts: BTreeMap::from([(1, credential.into())]),
                    },
                );
                1
            }
        };
        self.write(entries)?;
        self.invalidate_cache();
        Ok(id)
    }

    fn remove(&self, provider: &str) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        if entries.remove(provider).is_none() {
            return Ok(false);
        }
        self.write(entries)?;
        self.invalidate_cache();
        Ok(true)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.read()?.into_keys().collect())
    }
}

impl JsonFileCredentialStore {
    /// A provider's accounts in id order; empty for an unknown provider.
    pub fn accounts(&self, provider: &str) -> io::Result<Vec<SavedAccount>> {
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
                    active: id == saved.active,
                    credential: stored.into_credential()?,
                })
            })
            .collect()
    }

    /// Remove one account. When it was active, the lowest remaining id becomes
    /// active. Returns the removed credential, or `None` for an unknown account.
    pub fn remove_account(&self, provider: &str, id: u32) -> io::Result<Option<AuthCredential>> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        let Some(saved) = entries.get_mut(provider) else {
            return Ok(None);
        };
        let Some(removed) = saved.accounts.remove(&id) else {
            return Ok(None);
        };
        match saved.accounts.first_key_value() {
            None => {
                entries.remove(provider);
            }
            Some((&first, _)) if saved.active == id => saved.active = first,
            Some(_) => {}
        }
        self.write(entries)?;
        self.invalidate_cache();
        removed.into_credential().map(Some)
    }

    /// Replace account `id` with a new login of it and make it active.
    /// Returns `false` for an unknown account.
    pub fn replace_account(
        &self,
        provider: &str,
        id: u32,
        credential: &AuthCredential,
    ) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        match entries.get_mut(provider) {
            Some(saved) if saved.accounts.contains_key(&id) => {
                saved.accounts.insert(id, credential.into());
                saved.active = id;
            }
            _ => return Ok(false),
        }
        self.write(entries)?;
        self.invalidate_cache();
        Ok(true)
    }

    /// Make an account the active one. Returns `false` for an unknown account.
    pub fn activate(&self, provider: &str, id: u32) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        match entries.get_mut(provider) {
            Some(saved) if saved.accounts.contains_key(&id) => saved.active = id,
            _ => return Ok(false),
        }
        self.write(entries)?;
        self.invalidate_cache();
        Ok(true)
    }
}

/// Resolve the Hya data directory that contains the credential store.
pub fn auth_dir() -> Option<PathBuf> {
    hya_paths::data_dir()
}

/// Resolve the default credential file under the Hya data directory.
pub fn auth_file_path() -> Option<PathBuf> {
    auth_dir().as_deref().map(auth_file_in)
}

/// Resolve the credential file under an explicit data directory.
pub fn auth_file_in(dir: &Path) -> PathBuf {
    dir.join("auth.json")
}

pub(crate) const MISSING_DATA_DIR: &str =
    "no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)";

/// Open the credential store at the default data path.
pub fn default_store() -> io::Result<JsonFileCredentialStore> {
    auth_file_path()
        .map(JsonFileCredentialStore::new)
        .ok_or_else(|| io::Error::other(MISSING_DATA_DIR))
}

/// Save a plain API token for `provider` in the given data directory.
pub fn save_token_in(dir: &Path, provider: &str, token: &str) -> io::Result<u32> {
    save_credential_in(dir, provider, &api_credential(token))
}

/// Save a full credential for `provider` in the given data directory.
pub fn save_credential_in(
    dir: &Path,
    provider: &str,
    credential: &AuthCredential,
) -> io::Result<u32> {
    JsonFileCredentialStore::new(auth_file_in(dir)).save(provider, credential)
}

/// List provider IDs with saved credentials in the given data directory.
pub fn list_tokens_in(dir: &Path) -> io::Result<Vec<String>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).list()
}

/// Remove the credential for `provider` from the given data directory.
pub fn remove_token_in(dir: &Path, provider: &str) -> io::Result<bool> {
    JsonFileCredentialStore::new(auth_file_in(dir)).remove(provider)
}

/// Load the bearer access token for `provider` from the given data directory.
pub fn load_token_in(dir: &Path, provider: &str) -> io::Result<Option<String>> {
    Ok(load_credential_in(dir, provider)?.map(|credential| credential.access_token().to_string()))
}

/// Load the full credential for `provider` from the given data directory.
pub fn load_credential_in(dir: &Path, provider: &str) -> io::Result<Option<AuthCredential>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).load(provider)
}

fn api_credential(token: &str) -> AuthCredential {
    AuthCredential::Api {
        token: token.trim().to_string(),
    }
}

/// Save a plain API token for `provider` in the default store.
pub fn save_token(provider: &str, token: &str) -> io::Result<u32> {
    save_credential(provider, &api_credential(token))
}

/// Save a full credential for `provider` in the default store.
pub fn save_credential(provider: &str, credential: &AuthCredential) -> io::Result<u32> {
    default_store()?.save(provider, credential)
}

/// List provider IDs with saved credentials in the default store.
pub fn list_tokens() -> io::Result<Vec<String>> {
    default_store()?.list()
}

/// List the accounts of `provider` in the given data directory.
pub fn accounts_in(dir: &Path, provider: &str) -> io::Result<Vec<SavedAccount>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).accounts(provider)
}

/// Remove every saved account of `provider` from the default store.
pub fn remove_token(provider: &str) -> io::Result<bool> {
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
    Ok(load_credential(provider)?.map(|credential| credential.access_token().to_string()))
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
            oauth_type: "openai-codex".into(),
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
