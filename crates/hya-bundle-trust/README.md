# Bundle trust verification

This Rust library implements Hya's bundle trust policy (see [Open Static Registry Protocol v1](../../docs/extend/registry-protocol.md)). It verifies signed artifact digests offline and classifies artifacts that satisfy the official release policy. The caller supplies the artifact digest, detached Sigstore bundle, trust root and release policy.

## Verify an artifact

```rust
use hya_bundle_trust::{
    OfficialPolicy, TrustError, load_trusted_root, verify_artifact_bundle,
};
use sha2::{Digest, Sha256};
use std::path::Path;

fn check(cache_dir: &Path, artifact: &[u8], signature_json: &str) -> Result<bool, TrustError> {
    let root = load_trusted_root(Some(cache_dir))?;
    let provenance = verify_artifact_bundle(
        Sha256::digest(artifact).into(),
        signature_json,
        &root,
        &OfficialPolicy::hya_official_bundles(),
    )?;
    Ok(provenance.trust_tier.allows_full_tool_plane())
}
```

Pass the cache directory, typically `$XDG_CACHE_HOME/hya/sigstore`, to `load_trusted_root`. A nonempty `HYA_SIGSTORE_TRUSTED_ROOT` names a required JSON file. Otherwise the loader uses a valid cached `trusted_root.json` or the embedded Sigstore production root. Run `refresh_trusted_root_tuf(cache_dir.join("trusted_root.json").as_path()).await` on Tokio to refresh the production cache over HTTPS. TUF checks metadata and target integrity before the atomic replacement. Keep the cache and any root override under the caller's control.

`verify_artifact_bundle` accepts a 32-byte SHA-256 and Sigstore bundle JSON carrying a DSSE/in-toto attestation or message signature. Success returns `VerifiedProvenance` with `TrustTier::Official`, the authenticated Fulcio claims and the optional verified Rekor index. Errors are typed as `TrustError`. The tier serializes as `official`, `verified` or `local`. Only `official` is eligible for the full tool plane.

The official bundle policy accepts the exact `chrono-foundry/hya-bundles` and `chrono-foundry/hya-registry` source repository URLs and the `hya-bundles/.github/workflows/release-official-bundle.yml` signer on a tagged ref. The advisory policy accepts `chrono-foundry/hya-registry` and its `.github/workflows/release-advisories.yml` signer on a tagged ref. Both require GitHub Actions issuer v2, owner ID `338064108`, a tagged source ref and `github-hosted` runners. `OfficialPolicy::new` accepts an explicit repository allowlist and workflow URI for deployments with a different workflow filename.

## Verify registry advisories

Pass the original bytes of `/v1/advisories.json`, the detached bundle JSON, the root and `OfficialPolicy::hya_official_advisories()` to `verify_advisories`. The v1 document contains `schema_version` (integer, exactly 1), `generated_at` (RFC 3339 string) and `advisories` (array). Each entry contains `bundle_id`, `version`, `sha256`, `severity` and `reason`, all strings. Digests contain exactly 64 hexadecimal characters.

Call `list.check_artifact("hya/example", digest_hex)` before accepting a download. Matching the bundle ID and digest returns `TrustError::Yanked`, regardless of hexadecimal letter case.
