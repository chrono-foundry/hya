//! Provider credentials in `auth.json` under the Hya data directory.

use std::collections::BTreeMap;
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

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StoredCredential {
    Api { token: String },
    OAuth(#[serde(with = "StoredOAuth")] OAuthCredential),
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "OAuthCredential")]
struct StoredOAuth {
    oauth_type: String,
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
                oauth.account_id = oauth.account_id.and_then(nonempty);
                oauth.id_token = oauth.id_token.and_then(nonempty);
                Ok(AuthCredential::OAuth(oauth))
            }
        }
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
    /// Load a credential, returning `None` for an unknown provider.
    fn load(&self, provider: &str) -> io::Result<Option<AuthCredential>>;

    /// Replace or add the provider's credential.
    fn save(&self, provider: &str, credential: &AuthCredential) -> io::Result<()>;

    /// Remove a credential and return whether it was present.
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

    fn read(&self) -> io::Result<BTreeMap<String, StoredCredential>> {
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
        let entries: BTreeMap<String, StoredCredential> = serde_json::from_slice(&content)
            .map_err(|error| {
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
        for provider in entries.keys() {
            validate_provider_id(provider)?;
        }
        Ok(entries)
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

    fn write(&self, entries: &BTreeMap<String, StoredCredential>) -> io::Result<()> {
        let body = serde_json::to_string_pretty(entries).map_err(io::Error::other)?;
        crate::agent_model_config::atomic_replace(&self.path, &body, None).map_err(io::Error::other)
    }
}

impl CredentialStore for JsonFileCredentialStore {
    fn load(&self, provider: &str) -> io::Result<Option<AuthCredential>> {
        validate_provider_id(provider)?;
        self.read()?
            .remove(provider)
            .map(StoredCredential::into_credential)
            .transpose()
    }

    fn save(&self, provider: &str, credential: &AuthCredential) -> io::Result<()> {
        validate_provider_id(provider)?;
        let entry = match credential {
            AuthCredential::Api { token } => StoredCredential::Api {
                token: token.clone(),
            },
            AuthCredential::OAuth(oauth) => StoredCredential::OAuth(oauth.clone()),
        };
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        entries.insert(provider.to_string(), entry);
        self.write(&entries)
    }

    fn remove(&self, provider: &str) -> io::Result<bool> {
        validate_provider_id(provider)?;
        let _lock = self.lock()?;
        let mut entries = self.read()?;
        if entries.remove(provider).is_none() {
            return Ok(false);
        }
        self.write(&entries)?;
        Ok(true)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.read()?.into_keys().collect())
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
pub fn save_token_in(dir: &Path, provider: &str, token: &str) -> io::Result<()> {
    save_credential_in(dir, provider, &api_credential(token))
}

/// Save a full credential for `provider` in the given data directory.
pub fn save_credential_in(
    dir: &Path,
    provider: &str,
    credential: &AuthCredential,
) -> io::Result<()> {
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
pub fn save_token(provider: &str, token: &str) -> io::Result<()> {
    save_credential(provider, &api_credential(token))
}

/// Save a full credential for `provider` in the default store.
pub fn save_credential(provider: &str, credential: &AuthCredential) -> io::Result<()> {
    default_store()?.save(provider, credential)
}

/// List provider IDs with saved credentials in the default store.
pub fn list_tokens() -> io::Result<Vec<String>> {
    default_store()?.list()
}

/// Remove the credential for `provider` from the default store.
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
            access_token: "access-abc".into(),
            refresh_token: "refresh-xyz".into(),
            expires_at: "2026-07-22T12:00:00Z".into(),
            account_id: Some("acct-1".into()),
            id_token: Some("id.jwt".into()),
        });
        save_credential_in(&dir, "codex", &oauth).unwrap();
        assert_eq!(
            load_token_in(&dir, "codex").unwrap().as_deref(),
            Some("access-abc")
        );
        assert_eq!(load_credential_in(&dir, "codex").unwrap(), Some(oauth));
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
            Some(AuthCredential::OAuth(ref oauth)) if oauth.oauth_type == "other"
        ));
        fs::write(
            &path,
            r#"{"malformed":{"type":"sk-secret-from-invalid-json"}}"#,
        )
        .unwrap();
        let error = load_credential_in(&dir, "malformed").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("sk-secret-from-invalid-json"));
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
