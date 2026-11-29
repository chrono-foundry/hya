use std::{env, ffi::OsStr, path::Path};

use sigstore_trust_root::{SIGSTORE_PRODUCTION_TRUSTED_ROOT, TufConfig};
use sigstore_verify::Verifier;

use crate::{TrustError, TrustedRoot};

const ROOT_FILE: &str = "trusted_root.json";
const ROOT_OVERRIDE: &str = "HYA_SIGSTORE_TRUSTED_ROOT";

/// Load an offline root from the environment, cache directory or embedded root.
///
/// A nonempty `HYA_SIGSTORE_TRUSTED_ROOT` names a required file. A missing or
/// invalid cached `trusted_root.json` falls back to the embedded production root.
pub fn load_trusted_root(cache_dir: Option<&Path>) -> Result<TrustedRoot, TrustError> {
    load_root(cache_dir, env::var_os(ROOT_OVERRIDE).as_deref())
}

fn load_root(
    cache_dir: Option<&Path>,
    override_path: Option<&OsStr>,
) -> Result<TrustedRoot, TrustError> {
    if let Some(path) = override_path
        .filter(|value| !value.is_empty())
        .map(Path::new)
    {
        let root = TrustedRoot::from_file(path).map_err(|err| root_error(path.display(), err))?;
        validate(&root).map_err(|err| root_error(path.display(), err))?;
        return Ok(root);
    }
    if let Some(dir) = cache_dir
        && let Ok(root) = TrustedRoot::from_file(dir.join(ROOT_FILE))
        && validate(&root).is_ok()
    {
        return Ok(root);
    }
    let root = TrustedRoot::from_json(SIGSTORE_PRODUCTION_TRUSTED_ROOT)
        .map_err(|err| root_error("embedded production root", err))?;
    validate(&root).map_err(|err| root_error("embedded production root", err))?;
    Ok(root)
}

fn validate(root: &TrustedRoot) -> Result<(), sigstore_verify::Error> {
    crate::crypto::ensure_provider();
    if root.media_type != "application/vnd.dev.sigstore.trustedroot+json;version=0.1"
        || root.certificate_authorities.is_empty()
        || root.ctlogs.is_empty()
        || (root.tlogs.is_empty() && root.timestamp_authorities.is_empty())
    {
        return Err(sigstore_verify::Error::InvalidTrustRoot(
            "expected a v0.1 root with Fulcio, CT and signing-time authorities".into(),
        ));
    }
    Verifier::new(root).map(|_| ())
}

/// Fetch the production root using authenticated TUF metadata and replace the cache file.
///
/// Run on a Tokio runtime. Pass the full path to the cached `trusted_root.json`.
/// TUF metadata is kept beside it in `tuf/` for subsequent refreshes.
pub async fn refresh_trusted_root_tuf(cache_path: &Path) -> Result<(), TrustError> {
    crate::crypto::ensure_provider();
    let context = || cache_path.display();
    let dir = cache_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // The upstream TUF repository builds a reqwest client at construction.
    // With rustls-no-provider, reqwest needs a process-wide provider first.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let config = TufConfig::production().with_cache_dir(dir.join("tuf"));
    let root = TrustedRoot::from_tuf(config)
        .await
        .map_err(|err| root_error(context(), err))?;
    validate(&root).map_err(|err| root_error(context(), err))?;
    std::fs::create_dir_all(dir).map_err(|err| root_error(context(), err))?;
    let temp = tempfile::NamedTempFile::new_in(dir).map_err(|err| root_error(context(), err))?;
    serde_json::to_writer(temp.as_file(), &root).map_err(|err| root_error(context(), err))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| root_error(context(), err))?;
    temp.persist(cache_path)
        .map_err(|err| root_error(context(), err))?;
    Ok(())
}

fn root_error(
    context: impl std::fmt::Display,
    source: impl std::error::Error + Send + Sync + 'static,
) -> TrustError {
    TrustError::TrustedRoot {
        context: context.to_string(),
        source: Box::new(source),
    }
}
