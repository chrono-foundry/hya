//! Provider credentials and signed-out registrations in the Hya data directory.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind as EK};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use arc_swap::{ArcSwap, ArcSwapOption};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::app::agent_model_config::{atomic_replace, lock_for};
use crate::app::oauth::id_token_email;
pub(crate) use crate::provider::OAuthCredential;

pub(crate) const MISSING_DATA_DIR: &str =
    "no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)";

#[derive(Clone, PartialEq, Eq)]
pub enum AuthCredential {
    Api { token: String },
    OAuth(OAuthCredential),
    SignedOut(SignedOutAccount),
}
use AuthCredential as AC;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SignedOutAccount {
    pub oauth_type: String,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAccount {
    pub id: u32,
    pub active: bool,
    pub credential: AuthCredential,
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
#[derive(Clone)]
enum StoredAccount {
    SignedIn(StoredCred),
    SignedOut(SignedOutAccount),
}

impl StoredAccount {
    fn from_cred(cred: &AC) -> Self {
        match cred {
            AC::Api { token } => Self::SignedIn(StoredCred::Api {
                token: token.clone(),
            }),
            AC::OAuth(o) => Self::SignedIn(StoredCred::OAuth(o.clone())),
            AC::SignedOut(a) => Self::SignedOut(a.clone()),
        }
    }

    fn to_cred(&self) -> io::Result<AC> {
        match self {
            Self::SignedIn(c) => val_cred(c.clone()),
            Self::SignedOut(a) => val_out(a.clone()),
        }
        .map_err(|m| io_err(EK::InvalidData, m))
    }

    fn signed_in(&self) -> bool {
        matches!(self, Self::SignedIn(_))
    }
}

struct Accts {
    active: u32,
    map: BTreeMap<u32, StoredAccount>,
}

impl SignedOutAccount {
    pub(crate) fn hint(&self, p: &str, id: u32) -> String {
        format!(
            "`{p}` account {id} is signed out; run `hya auth login {p} --oauth {} --account {id}`",
            self.oauth_type
        )
    }
}

impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { .. } => f.debug_struct("Api").field("token", &"[REDACTED]").finish(),
            Self::OAuth(o) => f.debug_tuple("OAuth").field(o).finish(),
            Self::SignedOut(a) => f.debug_tuple("SignedOut").field(a).finish(),
        }
    }
}

impl AuthCredential {
    pub(crate) fn signed_in(&self) -> bool {
        !matches!(self, Self::SignedOut(_))
    }

    #[must_use]
    pub fn access_token(&self) -> &str {
        match self {
            Self::Api { token } => token,
            Self::OAuth(o) => &o.access_token,
            Self::SignedOut(_) => "",
        }
    }

    #[must_use]
    pub fn oauth(&self) -> Option<&OAuthCredential> {
        match self {
            Self::OAuth(o) => Some(o),
            _ => None,
        }
    }
}

fn io_err(k: EK, m: impl Into<String>) -> io::Error {
    io::Error::new(k, m.into())
}

pub(crate) fn validate_provider_id(p: &str) -> io::Result<()> {
    let ok = !p.is_empty()
        && !p.starts_with('.')
        && !p.contains("..")
        && !p.contains(['/', '\\', '\0'])
        && !p.chars().any(|c| c.is_whitespace() || c.is_control())
        && matches!(
            Path::new(p).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        );
    ok.then_some(())
        .ok_or_else(|| io_err(EK::InvalidInput, format!("invalid provider id '{p}'")))
}

pub(crate) fn account_identity(o: &OAuthCredential) -> Option<String> {
    o.account_id
        .clone()
        .or_else(|| id_token_email(o.id_token.as_deref()?))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StoredCred {
    Api { token: String },
    OAuth(#[serde(with = "StoredOAuth")] OAuthCredential),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum StoredEntry {
    Accounts {
        active: u32,
        accounts: BTreeMap<String, StoredCred>,
    },
    Single(StoredCred),
}

type Regs = BTreeMap<String, BTreeMap<u32, SignedOutAccount>>;

fn nonempty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn req(s: String, name: &str) -> Result<String, String> {
    nonempty(s).ok_or_else(|| format!("empty {name}"))
}

impl Accts {
    fn find_id(&self, pred: impl Fn(&AC) -> bool) -> Option<u32> {
        self.map
            .iter()
            .rfind(|(_, v)| v.to_cred().is_ok_and(|c| pred(&c)))
            .map(|(&i, _)| i)
    }

    fn select_active(&mut self) {
        if self
            .map
            .get(&self.active)
            .is_some_and(StoredAccount::signed_in)
        {
            return;
        }
        if let Some((&id, _)) = self
            .map
            .iter()
            .find(|(_, v)| v.signed_in())
            .or_else(|| self.map.first_key_value())
        {
            self.active = id;
        }
    }
}

fn val_cred(c: StoredCred) -> Result<AC, String> {
    match c {
        StoredCred::Api { token } => Ok(AC::Api {
            token: req(token, "token")?,
        }),
        StoredCred::OAuth(mut o) => {
            o.oauth_type = req(o.oauth_type, "oauth_type")?;
            o.access_token = req(o.access_token, "access_token")?;
            o.refresh_token = req(o.refresh_token, "refresh_token")?;
            o.expires_at = req(o.expires_at, "expires_at")?;
            o.client_id = o.client_id.filter(|v| !v.is_empty());
            o.account_id = o.account_id.and_then(nonempty);
            o.id_token = o.id_token.and_then(nonempty);
            Ok(AC::OAuth(o))
        }
    }
}

fn val_out(mut a: SignedOutAccount) -> Result<AC, String> {
    a.oauth_type = req(a.oauth_type, "oauth_type")?;
    a.client_id = req(a.client_id, "client_id")?;
    a.email = a.email.and_then(nonempty);
    a.account_id = a.account_id.and_then(nonempty);
    Ok(AC::SignedOut(a))
}

fn same_account(old: &AC, new: &AC) -> bool {
    match (old, new) {
        (AC::Api { .. }, AC::Api { .. }) => true,
        (AC::OAuth(a), AC::OAuth(b)) => {
            a.oauth_type == b.oauth_type
                && match (&a.client_id, &b.client_id) {
                    (Some(x), Some(y)) => x == y,
                    (None, None) => {
                        account_identity(a).is_some_and(|i| Some(i) == account_identity(b))
                    }
                    _ => false,
                }
        }
        (AC::SignedOut(a), AC::OAuth(b)) => {
            a.oauth_type == b.oauth_type && b.client_id.as_ref() == Some(&a.client_id)
        }
        _ => false,
    }
}

fn read_json<T: Default + DeserializeOwned>(path: &Path) -> io::Result<T> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == EK::NotFound => return Ok(T::default()),
        Err(e) => return Err(io_err(e.kind(), format!("read {}: {e}", path.display()))),
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        io_err(
            EK::InvalidData,
            format!(
                "invalid credential JSON in {} at line {}, column {}",
                path.display(),
                e.line(),
                e.column()
            ),
        )
    })
}

fn write_json(path: &Path, val: &impl Serialize) -> io::Result<()> {
    let json = serde_json::to_string_pretty(val).map_err(io::Error::other)?;
    atomic_replace(path, &json, None).map_err(io::Error::other)
}

pub struct JsonFileCredentialStore {
    path: PathBuf,
}

impl JsonFileCredentialStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn regs_path(&self) -> PathBuf {
        self.path.with_file_name("auth-registrations.json")
    }

    fn logout_lock_path(&self, p: &str, id: u32) -> PathBuf {
        self.path.with_extension(format!("logout-{p}-{id}.lock"))
    }

    fn lock(&self) -> io::Result<fs::File> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut b = fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
            b.create(parent)?;
        }
        lock_for(&self.path).map_err(io::Error::other)
    }

    fn read_raw(&self) -> io::Result<(BTreeMap<String, serde_json::Value>, Regs)> {
        let raw_creds: BTreeMap<String, serde_json::Value> = read_json(&self.path)?;
        let regs: Regs = read_json(&self.regs_path())?;
        Ok((raw_creds, regs))
    }

    fn parse_provider(
        &self,
        p: &str,
        raw_creds: &BTreeMap<String, serde_json::Value>,
        regs: &Regs,
    ) -> io::Result<Option<Accts>> {
        let mut saved = if let Some(val) = raw_creds.get(p) {
            let entry: StoredEntry = serde_json::from_value(val.clone()).map_err(|e| {
                io_err(
                    EK::InvalidData,
                    format!(
                        "invalid credential entry for `{p}` in {}: {e}",
                        self.path.display()
                    ),
                )
            })?;
            let (active, raw) = match entry {
                StoredEntry::Single(c) => (1, BTreeMap::from([(1, c)])),
                StoredEntry::Accounts { active, accounts } => {
                    let parsed = accounts
                        .into_iter()
                        .map(|(k, v)| {
                            let id = k.parse::<u32>().map_err(|_| {
                                io_err(
                                    EK::InvalidData,
                                    format!("provider `{p}` has a non-numeric account id"),
                                )
                            })?;
                            Ok((id, v))
                        })
                        .collect::<io::Result<BTreeMap<_, _>>>()?;
                    (active, parsed)
                }
            };
            if !raw.contains_key(&active) {
                return Err(io_err(
                    EK::InvalidData,
                    format!("provider `{p}` has no active account {active}"),
                ));
            }
            let map = raw
                .into_iter()
                .map(|(id, c)| (id, StoredAccount::SignedIn(c)))
                .collect();
            Some(Accts { active, map })
        } else {
            None
        };
        if let Some(map) = regs.get(p).filter(|m| !m.is_empty()) {
            let entry = saved.get_or_insert_with(|| Accts {
                active: 0,
                map: BTreeMap::new(),
            });
            for (&id, r) in map {
                entry
                    .map
                    .entry(id)
                    .or_insert_with(|| StoredAccount::SignedOut(r.clone()));
            }
            entry.select_active();
        }
        Ok(saved)
    }

    fn write_provider(
        &self,
        p: &str,
        updated: Option<Accts>,
        mut raw_creds: BTreeMap<String, serde_json::Value>,
        old_regs: Regs,
        regs_first: bool,
    ) -> io::Result<()> {
        let mut regs = old_regs.clone();
        match updated {
            Some(mut a) => {
                a.select_active();
                let (mut cm, mut rm) = (BTreeMap::new(), BTreeMap::new());
                for (id, acc) in a.map {
                    match acc {
                        StoredAccount::SignedIn(c) => {
                            cm.insert(id.to_string(), c);
                        }
                        StoredAccount::SignedOut(s) => {
                            rm.insert(id, s);
                        }
                    }
                }
                if cm.len() == 1
                    && let Some(c) = cm.remove("1")
                {
                    raw_creds.insert(
                        p.to_owned(),
                        serde_json::to_value(StoredEntry::Single(c)).map_err(io::Error::other)?,
                    );
                } else if !cm.is_empty() {
                    raw_creds.insert(
                        p.to_owned(),
                        serde_json::to_value(StoredEntry::Accounts {
                            active: a.active,
                            accounts: cm,
                        })
                        .map_err(io::Error::other)?,
                    );
                } else {
                    raw_creds.remove(p);
                }
                if !rm.is_empty() {
                    regs.insert(p.to_owned(), rm);
                } else {
                    regs.remove(p);
                }
            }
            None => {
                raw_creds.remove(p);
                regs.remove(p);
            }
        }
        let wc = || write_json(&self.path, &raw_creds);
        let wr = || {
            if regs != old_regs {
                write_json(&self.regs_path(), &regs)
            } else {
                Ok(())
            }
        };
        let res = if regs_first {
            wr().and_then(|()| wc())
        } else {
            wc().and_then(|()| wr())
        };
        self.invalidate_cache();
        res
    }

    fn invalidate_cache(&self) {
        if let Some(cache) = AUTH_CACHES.load().get(&self.path).and_then(Weak::upgrade) {
            cache.changes.invalidate();
        }
    }

    fn read_snapshot_entries(
        &self,
    ) -> io::Result<HashMap<String, Result<Arc<CachedCredential>, io::Error>>> {
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut names = std::collections::BTreeSet::new();
        names.extend(raw_creds.keys().cloned());
        for (p, m) in &regs {
            if !m.is_empty() {
                names.insert(p.clone());
            }
        }
        let mut out = HashMap::with_capacity(names.len());
        for p in names {
            let entry = validate_provider_id(&p)
                .and_then(|()| self.parse_provider(&p, &raw_creds, &regs))
                .and_then(|opt| {
                    let Some(a) = opt else {
                        return Ok(None);
                    };
                    let cred = a.map[&a.active].to_cred()?;
                    Ok(Some(Arc::new(CachedCredential::new(a.active, cred))))
                });
            match entry {
                Ok(Some(c)) => {
                    out.insert(p, Ok(c));
                }
                Ok(None) => {}
                Err(e) => {
                    out.insert(p, Err(e));
                }
            }
        }
        Ok(out)
    }

    fn read_provider<R>(
        &self,
        p: &str,
        f: impl FnOnce(Option<Accts>) -> io::Result<R>,
    ) -> io::Result<R> {
        validate_provider_id(p)?;
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        f(self.parse_provider(p, &raw_creds, &regs)?)
    }

    fn edit<R>(
        &self,
        p: &str,
        regs_first: bool,
        f: impl FnOnce(&mut Option<Accts>) -> io::Result<(bool, R)>,
    ) -> io::Result<R> {
        validate_provider_id(p)?;
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut cur = self.parse_provider(p, &raw_creds, &regs)?;
        let (dirty, out) = f(&mut cur)?;
        if dirty {
            self.write_provider(p, cur, raw_creds, regs, regs_first)?;
        }
        Ok(out)
    }

    fn check_logout(&self, p: &str, id: u32) -> io::Result<bool> {
        let file = match fs::File::open(self.logout_lock_path(p, id)) {
            Ok(f) => f,
            Err(e) if e.kind() == EK::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Err(io_err(
                EK::PermissionDenied,
                format!("`{p}` account {id} is signing out"),
            )),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn load(&self, p: &str) -> io::Result<Option<AC>> {
        self.read_provider(p, |s| s.map(|s| s.map[&s.active].to_cred()).transpose())
    }

    /// Advisory snapshot for read-only previews. Writers must recheck under the store lock.
    pub(crate) fn preview(&self, p: &str) -> io::Result<Option<AC>> {
        validate_provider_id(p)?;
        let (raw, regs) = self.read_raw()?;
        self.parse_provider(p, &raw, &regs)?
            .map(|s| s.map[&s.active].to_cred())
            .transpose()
    }

    pub(crate) fn load_usable(&self, p: &str) -> io::Result<Option<AC>> {
        self.read_provider(p, |s| {
            let Some(s) = s else { return Ok(None) };
            let cred = s.map[&s.active].to_cred()?;
            match &cred {
                AC::SignedOut(a) => Err(io_err(EK::PermissionDenied, a.hint(p, s.active))),
                AC::OAuth(_) => {
                    self.check_logout(p, s.active)?;
                    Ok(Some(cred))
                }
                AC::Api { .. } => Ok(Some(cred)),
            }
        })
    }

    fn save_account(cur: &mut Option<Accts>, p: &str, cred: &AC) -> io::Result<u32> {
        Ok(match cur.as_mut() {
            Some(s) => {
                let id = match s.find_id(|o| same_account(o, cred)) {
                    Some(id) => id,
                    None => s
                        .map
                        .last_key_value()
                        .map_or(0, |(&i, _)| i)
                        .checked_add(1)
                        .ok_or_else(|| {
                            io::Error::other(format!("`{p}` has exhausted its account ids"))
                        })?,
                };
                s.map.insert(id, StoredAccount::from_cred(cred));
                s.active = id;
                id
            }
            None => {
                let map = BTreeMap::from([(1, StoredAccount::from_cred(cred))]);
                *cur = Some(Accts { active: 1, map });
                1
            }
        })
    }

    pub fn save(&self, p: &str, cred: &AC) -> io::Result<u32> {
        self.edit(p, false, |cur| {
            Ok((true, Self::save_account(cur, p, cred)?))
        })
    }

    pub(crate) fn save_if(
        &self,
        p: &str,
        cred: &AC,
        accept: impl FnOnce(Option<&AC>) -> bool,
    ) -> io::Result<Option<u32>> {
        self.edit(p, false, |cur| {
            let existing = cur
                .as_ref()
                .map(|s| s.map[&s.active].to_cred())
                .transpose()?;
            if !accept(existing.as_ref()) {
                return Ok((false, None));
            }
            let id = Self::save_account(cur, p, cred)?;
            Ok((true, Some(id)))
        })
    }

    pub fn remove(&self, p: &str) -> io::Result<bool> {
        validate_provider_id(p)?;
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let existed = raw_creds.contains_key(p) || regs.get(p).is_some_and(|m| !m.is_empty());
        if existed {
            self.write_provider(p, None, raw_creds, regs, true)?;
        }
        Ok(existed)
    }

    pub fn list(&self) -> io::Result<Vec<String>> {
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut names = std::collections::BTreeSet::new();
        for p in raw_creds.keys() {
            validate_provider_id(p)?;
            names.insert(p.clone());
        }
        for (p, m) in &regs {
            validate_provider_id(p)?;
            if !m.is_empty() {
                names.insert(p.clone());
            }
        }
        Ok(names.into_iter().collect())
    }

    pub(crate) fn accounts(&self, p: &str) -> io::Result<Vec<SavedAccount>> {
        self.read_provider(p, |s| {
            let Some(s) = s else { return Ok(Vec::new()) };
            s.map
                .into_iter()
                .map(|(id, r)| {
                    let credential = r.to_cred()?;
                    Ok(SavedAccount {
                        id,
                        active: id == s.active && credential.signed_in(),
                        credential,
                    })
                })
                .collect()
        })
    }

    pub(crate) fn save_refresh(
        &self,
        p: &str,
        prev: &OAuthCredential,
        next: OAuthCredential,
    ) -> io::Result<bool> {
        self.edit(p, false, |cur| {
            let Some(s) = cur.as_mut() else {
                return Ok((false, false));
            };
            let Some(id) = s.find_id(|c| c.oauth() == Some(prev)) else {
                return Ok((false, false));
            };
            match self.check_logout(p, id) {
                Ok(_) => {}
                Err(e) if e.kind() == EK::PermissionDenied => return Ok((false, false)),
                Err(e) => return Err(e),
            }
            s.map
                .insert(id, StoredAccount::SignedIn(StoredCred::OAuth(next)));
            Ok((true, true))
        })
    }

    pub(crate) fn begin_logout(&self, p: &str, id: u32) -> io::Result<Option<AccountLogout<'_>>> {
        self.read_provider(p, |s| {
            let Some(r) = s.and_then(|mut s| s.map.remove(&id)) else {
                return Ok(None);
            };
            let mut opts = fs::OpenOptions::new();
            opts.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let lock = opts.open(self.logout_lock_path(p, id))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::other(format!(
                        "`{p}` account {id} is already signing out"
                    )));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            Ok(Some(AccountLogout {
                store: self,
                provider: p.into(),
                id,
                credential: r.to_cred()?,
                _lock: lock,
            }))
        })
    }

    pub(crate) fn replace_account(&self, p: &str, id: u32, cred: &AC) -> io::Result<bool> {
        self.edit(p, false, |cur| {
            let Some(s) = cur.as_mut().filter(|s| s.map.contains_key(&id)) else {
                return Ok((false, false));
            };
            s.map.insert(id, StoredAccount::from_cred(cred));
            s.active = id;
            Ok((true, true))
        })
    }

    pub(crate) fn activate(&self, p: &str, id: u32) -> io::Result<bool> {
        self.edit(p, false, |cur| {
            let Some(s) = cur.as_mut() else {
                return Ok((false, false));
            };
            match s.map.get(&id) {
                Some(StoredAccount::SignedOut(a)) => {
                    Err(io_err(EK::PermissionDenied, a.hint(p, id)))
                }
                Some(StoredAccount::SignedIn(_)) => {
                    s.active = id;
                    Ok((true, true))
                }
                None => Ok((false, false)),
            }
        })
    }
}

#[derive(Debug)]
pub(crate) struct CachedCredential {
    id: u32,
    credential: AC,
    expiry: Option<Result<chrono::DateTime<chrono::FixedOffset>, String>>,
}

impl CachedCredential {
    fn new(id: u32, credential: AC) -> Self {
        let expiry = credential.oauth().map(|o| {
            crate::app::oauth::parse_expires_at(&o.expires_at).map_err(|e| match e {
                crate::provider::OAuthError::Protocol(detail) => detail,
                other => other.to_string(),
            })
        });
        Self {
            id,
            credential,
            expiry,
        }
    }

    pub(crate) fn expired(
        &self,
        skew: chrono::TimeDelta,
    ) -> Result<bool, crate::provider::OAuthError> {
        let Some(expiry) = &self.expiry else {
            return Ok(false);
        };
        expiry
            .as_ref()
            .map(|expires| chrono::Utc::now() + skew >= *expires)
            .map_err(|detail| crate::provider::OAuthError::Protocol(detail.clone()))
    }

    pub(crate) fn credential(&self) -> &AC {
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
            Ok(meta) => {
                #[cfg(unix)]
                use std::os::unix::fs::MetadataExt as _;
                Ok(Some(Self {
                    modified: meta.modified().ok(),
                    size: meta.len(),
                    #[cfg(unix)]
                    identity: (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec()),
                }))
            }
            Err(e) if e.kind() == EK::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

struct AuthSnapshot {
    generation: Option<u64>,
    fingerprint: Option<FileFingerprint>,
    registrations_fingerprint: Option<FileFingerprint>,
    entries: HashMap<String, Result<Arc<CachedCredential>, io::Error>>,
}

impl AuthSnapshot {
    fn credential(&self, provider: &str) -> io::Result<Option<Arc<CachedCredential>>> {
        self.entries
            .get(provider)
            .map(|entry| {
                entry
                    .as_ref()
                    .map(Arc::clone)
                    .map_err(|e| io_err(e.kind(), e.to_string()))
            })
            .transpose()
    }
}

pub(crate) struct CachedAuth {
    store: JsonFileCredentialStore,
    changes: crate::app::file_changes::FileChanges,
    snapshot: ArcSwapOption<AuthSnapshot>,
    reload: Mutex<()>,
    #[cfg(test)]
    slow_paths: std::sync::atomic::AtomicUsize,
    refreshes: ArcSwap<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

static AUTH_CACHES: LazyLock<ArcSwap<HashMap<PathBuf, Weak<CachedAuth>>>> =
    LazyLock::new(ArcSwap::default);

pub(crate) fn cached_auth_file(path: PathBuf) -> Arc<CachedAuth> {
    if let Some(cache) = AUTH_CACHES.load().get(&path).and_then(Weak::upgrade) {
        return cache;
    }
    static CREATE: Mutex<()> = Mutex::new(());
    let _creation = CREATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cache) = AUTH_CACHES.load().get(&path).and_then(Weak::upgrade) {
        return cache;
    }
    let cache = Arc::new(CachedAuth {
        store: JsonFileCredentialStore::new(path.clone()),
        changes: crate::app::file_changes::FileChanges::new(),
        snapshot: ArcSwapOption::empty(),
        reload: Mutex::new(()),
        #[cfg(test)]
        slow_paths: std::sync::atomic::AtomicUsize::new(0),
        refreshes: ArcSwap::default(),
    });
    let mut live = (**AUTH_CACHES.load()).clone();
    live.retain(|_, entry| entry.strong_count() != 0);
    live.insert(path, Arc::downgrade(&cache));
    AUTH_CACHES.store(Arc::new(live));
    cache
}

#[cfg(test)]
pub(crate) fn cached_auth(dir: &Path) -> Arc<CachedAuth> {
    cached_auth_file(auth_file_in(dir))
}

impl CachedAuth {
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
            let Some(entry) = snapshot.credential(provider)? else {
                return Ok(None);
            };
            match &entry.credential {
                AC::SignedOut(account) => {
                    return Err(io_err(
                        EK::PermissionDenied,
                        account.hint(provider, entry.id),
                    ));
                }
                AC::OAuth(_) => {
                    if self.store.check_logout(provider, entry.id)?
                        && FileFingerprint::read(&self.store.path)? != snapshot.fingerprint
                    {
                        force = true;
                        continue;
                    }
                }
                AC::Api { .. } => {}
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
        let regs_path = self.store.regs_path();
        self.changes.set_paths([
            (
                self.store.path.clone(),
                crate::app::file_changes::WatchPath::File,
            ),
            (regs_path.clone(), crate::app::file_changes::WatchPath::File),
        ]);
        let generation = self.changes.native_generation();
        let fingerprint = FileFingerprint::read(&self.store.path)?;
        let registrations_fingerprint = FileFingerprint::read(&regs_path)?;
        if !force
            && let Some(snapshot) = self.snapshot.load().as_ref()
            && snapshot.fingerprint == fingerprint
            && snapshot.registrations_fingerprint == registrations_fingerprint
            && snapshot.generation == generation
        {
            return Ok(Arc::clone(snapshot));
        }
        let snapshot = Arc::new(AuthSnapshot {
            generation,
            fingerprint,
            registrations_fingerprint,
            entries: self.store.read_snapshot_entries()?,
        });
        self.snapshot.store(Some(Arc::clone(&snapshot)));
        Ok(snapshot)
    }

    #[cfg(test)]
    pub(crate) fn is_watched(&self) -> bool {
        self.changes.native_generation().is_some()
    }

    #[cfg(test)]
    pub(crate) fn slow_paths(&self) -> usize {
        self.slow_paths.load(std::sync::atomic::Ordering::Relaxed)
    }
}

pub(crate) struct AccountLogout<'a> {
    store: &'a JsonFileCredentialStore,
    provider: String,
    id: u32,
    credential: AC,
    _lock: fs::File,
}

impl AccountLogout<'_> {
    pub(crate) fn credential(&self) -> &AC {
        &self.credential
    }

    pub(crate) fn finish(self, forget: bool) -> io::Result<()> {
        if !forget && !self.credential.signed_in() {
            return Err(io::Error::other(format!(
                "`{}` account {} is already signed out; use `hya auth logout {} {} --forget` to remove it",
                self.provider, self.id, self.provider, self.id
            )));
        }
        let changed = || {
            io::Error::other(format!(
                "`{}` account {} changed during logout",
                self.provider, self.id
            ))
        };
        self.store.edit(&self.provider, true, |cur| {
            let s = cur.as_mut().ok_or_else(changed)?;
            if s.map
                .get(&self.id)
                .map(StoredAccount::to_cred)
                .transpose()?
                .as_ref()
                != Some(&self.credential)
            {
                return Err(changed());
            }
            let ret = self.credential.oauth().filter(|_| !forget).and_then(|o| {
                Some(SignedOutAccount {
                    oauth_type: o.oauth_type.clone(),
                    client_id: o.client_id.clone()?,
                    account_id: o.account_id.clone(),
                    email: o.id_token.as_deref().and_then(id_token_email),
                })
            });
            if let Some(a) = ret {
                s.map.insert(self.id, StoredAccount::SignedOut(a));
            } else {
                s.map.remove(&self.id);
            }
            if s.map.is_empty() {
                *cur = None;
            }
            Ok((true, ()))
        })
    }
}

fn token_of(c: Option<AC>) -> Option<String> {
    c.filter(AC::signed_in).map(|c| c.access_token().into())
}

pub(crate) fn auth_dir() -> Option<PathBuf> {
    crate::version::paths::data_dir()
}
pub(crate) fn auth_file_in(dir: &Path) -> PathBuf {
    dir.join("auth.json")
}
pub(crate) fn auth_file_path() -> Option<PathBuf> {
    auth_dir().as_deref().map(auth_file_in)
}
pub(crate) fn default_store() -> io::Result<JsonFileCredentialStore> {
    auth_file_path()
        .map(JsonFileCredentialStore::new)
        .ok_or_else(|| io::Error::other(MISSING_DATA_DIR))
}
pub(crate) fn list_tokens_in(dir: &Path) -> io::Result<Vec<String>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).list()
}
pub fn load_token_in(dir: &Path, p: &str) -> io::Result<Option<String>> {
    Ok(token_of(
        JsonFileCredentialStore::new(auth_file_in(dir)).load(p)?,
    ))
}
pub(crate) fn save_token(p: &str, tok: &str) -> io::Result<u32> {
    default_store()?.save(
        p,
        &AC::Api {
            token: tok.trim().into(),
        },
    )
}
pub(crate) fn list_tokens() -> io::Result<Vec<String>> {
    default_store()?.list()
}
pub fn accounts_in(dir: &Path, p: &str) -> io::Result<Vec<SavedAccount>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).accounts(p)
}
pub(crate) fn remove_token(p: &str) -> io::Result<bool> {
    default_store()?.remove(p)
}
pub fn load_credential(p: &str) -> io::Result<Option<AC>> {
    auth_file_path()
        .map(|f| JsonFileCredentialStore::new(f).load(p))
        .transpose()
        .map(Option::flatten)
}
pub fn load_token(p: &str) -> io::Result<Option<String>> {
    Ok(token_of(load_credential(p)?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn multi_account_roundtrip_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(auth_file_in(dir.path()));
        let api = AC::Api {
            token: "sk-secret-123".into(),
        };
        assert!(!format!("{api:?}").contains("sk-secret-123"));
        assert_eq!(store.save("openai", &api).unwrap(), 1);
        assert_eq!(
            load_token_in(dir.path(), "openai").unwrap().as_deref(),
            Some("sk-secret-123")
        );
        assert!(validate_provider_id("../evil").is_err());
        store
            .begin_logout("openai", 1)
            .unwrap()
            .unwrap()
            .finish(false)
            .unwrap();
        assert!(store.load("openai").unwrap().is_none());
    }

    #[test]
    fn broken_or_empty_provider_entry_does_not_block_saving_unrelated_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = auth_file_in(dir.path());
        fs::write(
            &path,
            serde_json::json!({
                "empty-provider": { "type": "api", "token": "   " },
                "malformed-provider": { "type": "unknown", "garbage": 42 }
            })
            .to_string(),
        )
        .unwrap();
        let store = JsonFileCredentialStore::new(path.clone());
        let valid = AC::Api {
            token: "sk-valid-anthropic".into(),
        };
        assert_eq!(store.save("anthropic", &valid).unwrap(), 1);
        assert_eq!(
            store
                .load("anthropic")
                .unwrap()
                .as_ref()
                .map(AC::access_token),
            Some("sk-valid-anthropic")
        );
        assert_eq!(
            store.load("empty-provider").unwrap_err().kind(),
            EK::InvalidData
        );
        assert_eq!(
            store.load("malformed-provider").unwrap_err().kind(),
            EK::InvalidData
        );
        // Untouched raw entries remain preserved on disk.
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["empty-provider"]["token"], "   ");
        assert_eq!(raw["malformed-provider"]["garbage"], 42);
        // Watcher-backed snapshot isolates broken entries per provider as well.
        let cache = cached_auth(dir.path());
        assert_eq!(
            cache
                .credential("anthropic", false)
                .unwrap()
                .as_deref()
                .map(|c| c.credential().access_token()),
            Some("sk-valid-anthropic")
        );
        assert_eq!(
            cache
                .credential("empty-provider", false)
                .unwrap_err()
                .kind(),
            EK::InvalidData
        );
        assert_eq!(
            cache
                .credential("malformed-provider", false)
                .unwrap_err()
                .kind(),
            EK::InvalidData
        );
    }
}
