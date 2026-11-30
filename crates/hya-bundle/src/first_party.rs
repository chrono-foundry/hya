//! Runtime discovery of hya's trusted first-party bundles.
//!
//! First-party tools, agents, skills, commands, channel policy and workflows are bundle
//! sources. The backend loads them when it starts instead of compiling them
//! into the binary. An installed backend (`<prefix>/bin/hya`) trusts
//! only the allowlisted packages in `<prefix>/bundles/`. A Cargo build reads the
//! in-tree sources, so edits apply on restart and a stale staged package cannot
//! shadow them.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::{
    Bundle, BundleError, BundleSource, PUBLIC_PACKAGE_MAX_BYTES, PreparedCatalog,
    inspect_public_package, prepare_source_via_hook,
};

/// Identities of every trusted first-party bundle, in load order.
pub const FIRST_PARTY_BUNDLES: &[&str] = &[
    "hya/hashline",
    "hya/coding-extras",
    "hya/multi-agent",
    "hya/network",
    "hya/core-skills",
    "hya/core-commands",
    "hya/core-agents",
    "hya/agent-channels",
    "hya/goal",
    "hya/loop",
    "hya/workflow",
    "hya/plan",
    "hya/basic-tui-components",
    "hya/compaction",
    "hya/workspace-files",
    "hya/session-title",
    "hya/provider-anthropic",
    "hya/provider-google",
    "hya/provider-openai",
    "hya/provider-grok",
    "hya/direct-shell",
];

/// Whether `identity` is a trusted first-party bundle identity.
#[must_use]
pub fn is_trusted_first_party(identity: &str) -> bool {
    FIRST_PARTY_BUNDLES.contains(&identity)
}

/// Whether `bundle` is granted the full Harness tool plane (ADR-0012): it must
/// explicitly declare `tool_plane: full` in its manifest AND carry a trusted
/// first-party identity. Third-party bundles are always clamped to the
/// internal-public plane even if their manifest sets `tool_plane: full`.
#[must_use]
pub fn grants_full_tool_plane(bundle: &Bundle) -> bool {
    bundle.tool_plane() == crate::BundleToolPlane::Full
        && is_trusted_first_party(&bundle.identity().id)
}

/// Whether a bundle requests the full Harness plane and has verified provenance for it.
#[must_use]
pub fn grants_full_tool_plane_for_tier(bundle: &Bundle, tier: hya_bundle_trust::TrustTier) -> bool {
    bundle.tool_plane() == crate::BundleToolPlane::Full && tier.allows_full_tool_plane()
}

/// First-party bundles that are immutable trusted presets: an installed or
/// project bundle cannot take their id, and they cannot be removed or
/// disabled through the bundle registry. Every other first-party bundle can be
/// overridden by an installed bundle of the same id.
pub const PRESET_BUNDLES: &[&str] = &[
    "hya/hashline",
    "hya/coding-extras",
    "hya/multi-agent",
    "hya/network",
    "hya/core-skills",
    "hya/core-commands",
    "hya/core-agents",
    "hya/agent-channels",
    "hya/compaction",
    "hya/session-title",
    "hya/provider-anthropic",
    "hya/provider-google",
    "hya/provider-openai",
    "hya/provider-grok",
    "hya/direct-shell",
];

/// In-tree source groups searched for a first-party bundle directory.
const SOURCE_GROUPS: &[&str] = &["builtin"];

/// Where one first-party bundle is loaded from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirstPartySource {
    /// An in-tree bundle source directory (Cargo builds).
    Directory(PathBuf),
    /// A public `.hyabundle` package (installed layouts).
    Package(PathBuf),
}

/// Environment override of [`first_party_source_root`]: a directory with the
/// same `builtin/` layout. A daemon rolling back a failed
/// restart sets it for its pinned previous build, so that build loads the
/// first-party sources it ran with instead of the since-edited tree.
pub const FIRST_PARTY_SOURCE_ROOT_ENV: &str = "HYA_FIRST_PARTY_SOURCE_ROOT";

/// Root of the in-tree first-party bundle sources for this build
/// ([`FIRST_PARTY_SOURCE_ROOT_ENV`] when set).
#[must_use]
pub fn first_party_source_root() -> PathBuf {
    std::env::var_os(FIRST_PARTY_SOURCE_ROOT_ENV)
        .filter(|root| !root.is_empty())
        .map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundles"),
            PathBuf::from,
        )
}

/// Package file name for a first-party identity, such as `hya-core-agents.hyabundle`.
#[must_use]
pub fn first_party_package_name(identity: &str) -> Option<String> {
    FIRST_PARTY_BUNDLES
        .contains(&identity)
        .then(|| identity.strip_prefix("hya/"))
        .flatten()
        .map(|name| format!("hya-{name}.hyabundle"))
}

/// In-tree source directory of a trusted first-party bundle.
#[must_use]
pub fn first_party_source_directory(identity: &str) -> Option<PathBuf> {
    first_party_package_name(identity)?;
    let name = identity.strip_prefix("hya/")?;
    let root = first_party_source_root();
    SOURCE_GROUPS
        .iter()
        .map(|group| root.join(group).join(name))
        .find(|directory| directory.join("bundle.yaml").is_file())
}

/// Resolve where `identity` loads from for an executable in `executable_dir`.
///
/// `bin/` is the installed layout and only uses `../bundles/`. Any other
/// directory is a Cargo layout: the in-tree source wins, then a package staged
/// under the profile's `bundles/` directory. Unknown identities never resolve.
#[must_use]
pub fn first_party_source(executable_dir: &Path, identity: &str) -> Option<FirstPartySource> {
    let package_name = first_party_package_name(identity)?;
    let file_name = executable_dir.file_name().and_then(std::ffi::OsStr::to_str);
    let prefix = match file_name {
        Some("bin" | "deps") => executable_dir.parent().unwrap_or(executable_dir),
        _ => executable_dir,
    };
    let package = prefix.join("bundles").join(package_name);
    if file_name == Some("bin") {
        return package
            .is_file()
            .then_some(FirstPartySource::Package(package));
    }
    first_party_source_directory(identity)
        .map(FirstPartySource::Directory)
        .or_else(|| {
            package
                .is_file()
                .then_some(FirstPartySource::Package(package))
        })
}

/// Prepare one first-party bundle and check that it is exactly `identity`.
///
/// # Errors
///
/// Returns the source, package, or preparation failure, or
/// [`BundleError::FirstPartyBundle`] when the catalog is not exactly the
/// requested bundle.
pub fn load_first_party(
    source: &FirstPartySource,
    identity: &str,
) -> Result<PreparedCatalog, BundleError> {
    let mut catalog = match source {
        FirstPartySource::Directory(directory) => {
            prepare_source_via_hook(BundleSource::read_directory(directory)?)?
        }
        FirstPartySource::Package(package) => {
            let max_bytes = u64::try_from(PUBLIC_PACKAGE_MAX_BYTES).unwrap_or(u64::MAX);
            let metadata = std::fs::metadata(package).map_err(|error| BundleError::Io {
                path: package.display().to_string(),
                detail: error.to_string(),
            })?;
            if metadata.len() > max_bytes {
                return Err(BundleError::PackageLimitExceeded {
                    limit: "archive bytes",
                });
            }
            let file = std::fs::File::open(package).map_err(|error| BundleError::Io {
                path: package.display().to_string(),
                detail: error.to_string(),
            })?;
            let mut bytes = Vec::new();
            file.take(max_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|error| BundleError::Io {
                    path: package.display().to_string(),
                    detail: error.to_string(),
                })?;
            if bytes.len() > PUBLIC_PACKAGE_MAX_BYTES {
                return Err(BundleError::PackageLimitExceeded {
                    limit: "archive bytes",
                });
            }
            inspect_public_package(&bytes)?
        }
    };
    match catalog.bundles() {
        [bundle] if bundle.identity().id == identity => {
            catalog.full_tool_plane = grants_full_tool_plane(bundle);
            Ok(catalog)
        }
        bundles => Err(BundleError::FirstPartyBundle {
            identity: identity.to_string(),
            detail: format!(
                "expected exactly `{identity}`, found [{}]",
                bundles
                    .iter()
                    .map(|bundle| bundle.identity().id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
    }
}

/// Environment variable overriding `config.yaml`'s `bundles.builtin` selection
/// using the same comma-separated grammar as `--bundles <SPEC>`.
pub const BUILTIN_BUNDLES_ENV: &str = "HYA_BUILTIN_BUNDLES";

/// Named preset groups accepted by [`BuiltinBundleSelection::parse_spec`].
///
/// Each entry pairs an alias name with the built-in first-party bundle
/// identities it expands to.
pub const BUILTIN_BUNDLE_PRESETS: &[(&str, &[&str])] = &[
    (
        "static",
        &["hya/core-agents", "hya/core-skills", "hya/core-commands"],
    ),
    (
        "presets",
        &["hya/core-agents", "hya/core-skills", "hya/core-commands"],
    ),
    (
        "tui",
        &[
            "hya/basic-tui-components",
            "hya/core-agents",
            "hya/core-skills",
            "hya/core-commands",
        ],
    ),
    (
        "providers",
        &[
            "hya/provider-anthropic",
            "hya/provider-google",
            "hya/provider-openai",
            "hya/provider-grok",
        ],
    ),
];

/// Known manifest `requires:` prerequisites among [`FIRST_PARTY_BUNDLES`].
///
/// [`BuiltinBundleSelection::parse_spec`] automatically closes over these
/// prerequisites so enabling a bundle such as `session-title` also enables
/// `hya/core-agents` unless the user explicitly negated it (`-core-agents`).
pub const FIRST_PARTY_PREREQUISITES: &[(&str, &[&str])] =
    &[("hya/session-title", &["hya/core-agents"])];

/// Built-in first-party bundle profile (`config.yaml` -> `bundles.builtin.profile`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinBundleProfile {
    /// Enable all built-in first-party bundles by default (subject to `disable`).
    #[default]
    Full,
    /// Start with zero built-in bundles enabled (`enable` selectively adds built-ins).
    Bare,
}

/// Selective enable/disable configuration for built-in first-party bundles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuiltinBundleSelection {
    /// Base profile (`full` or `bare`).
    pub profile: BuiltinBundleProfile,
    /// Built-in identities explicitly enabled (additive on `bare`, or overriding absence on `full`).
    pub enable: Vec<String>,
    /// Built-in identities explicitly disabled (takes precedence over `profile` and `enable`).
    pub disable: Vec<String>,
}

fn valid_builtin_tokens_help() -> String {
    let presets = BUILTIN_BUNDLE_PRESETS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let bundles = FIRST_PARTY_BUNDLES
        .iter()
        .map(|id| id.strip_prefix("hya/").unwrap_or(id))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "valid profiles: bare, full; presets: {presets}; bundles (short or `hya/<name>`): {bundles}"
    )
}

fn expand_builtin_token(token: &str) -> Option<Vec<&'static str>> {
    if let Some((_, members)) = BUILTIN_BUNDLE_PRESETS
        .iter()
        .find(|(alias, _)| *alias == token)
    {
        return Some(members.to_vec());
    }
    if let Some(&identity) = FIRST_PARTY_BUNDLES
        .iter()
        .find(|&&id| id == token || id.strip_prefix("hya/").is_some_and(|short| short == token))
    {
        return Some(vec![identity]);
    }
    None
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_string());
    }
}

impl BuiltinBundleSelection {
    /// Select all built-in bundles (`profile: full`).
    #[must_use]
    pub fn full() -> Self {
        Self {
            profile: BuiltinBundleProfile::Full,
            enable: Vec::new(),
            disable: Vec::new(),
        }
    }

    /// Select no built-in bundles (`profile: bare`).
    #[must_use]
    pub fn bare() -> Self {
        Self {
            profile: BuiltinBundleProfile::Bare,
            enable: Vec::new(),
            disable: Vec::new(),
        }
    }

    /// Parse a `--bundles <SPEC>` / `HYA_BUILTIN_BUNDLES=<SPEC>` specification.
    ///
    /// Grammar:
    /// - `bare` — zero built-in bundles (`profile: bare`).
    /// - `full` — all built-in bundles (`profile: full`).
    /// - Comma-separated bundle names/IDs and preset aliases (additive on
    ///   `bare` unless `full` appears as the first token):
    ///   - Full IDs (`hya/workflow`) or short names (`workflow`).
    ///   - Preset group aliases (`static` / `presets`, `tui`, `providers`; see
    ///     [`BUILTIN_BUNDLE_PRESETS`]).
    ///   - Negation prefix `-<name>` or `-<preset>` (for example
    ///     `full,-network,-multi-agent` or `tui,-core-commands`).
    /// - Automatic prerequisite closure over [`FIRST_PARTY_PREREQUISITES`]
    ///   (for example enabling `session-title` automatically enables
    ///   `hya/core-agents` unless `-core-agents` was explicitly requested).
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::InvalidBuiltinSelection`] when `spec` is empty,
    /// contains an empty comma-separated segment, places `bare`/`full` after
    /// the first token or negates a profile, or names an unknown bundle or
    /// preset.
    pub fn parse_spec(spec: &str) -> Result<Self, BundleError> {
        let trimmed = spec.trim();
        let invalid = |detail: String| BundleError::InvalidBuiltinSelection {
            spec: spec.to_string(),
            detail,
        };
        if trimmed.is_empty() {
            return Err(invalid(format!(
                "specification cannot be empty ({})",
                valid_builtin_tokens_help()
            )));
        }

        let mut selection = Self::bare();
        for (index, raw_part) in trimmed.split(',').enumerate() {
            let token = raw_part.trim();
            if token.is_empty() {
                return Err(invalid(
                    "empty entry in comma-separated bundle list".to_string(),
                ));
            }
            if token == "bare" {
                if index != 0 {
                    return Err(invalid(
                        "`bare` profile must be the first token when combined with other entries"
                            .to_string(),
                    ));
                }
                selection.profile = BuiltinBundleProfile::Bare;
                continue;
            }
            if token == "full" {
                if index != 0 {
                    return Err(invalid(
                        "`full` profile must be the first token when combined with other entries"
                            .to_string(),
                    ));
                }
                selection.profile = BuiltinBundleProfile::Full;
                continue;
            }

            let (negated, target) = match token.strip_prefix('-') {
                Some(rest) => (true, rest.trim()),
                None => (false, token),
            };
            if target.is_empty() {
                return Err(invalid(format!(
                    "expected a bundle or preset name after `-` ({})",
                    valid_builtin_tokens_help()
                )));
            }
            if negated && matches!(target, "bare" | "full") {
                return Err(invalid(format!(
                    "cannot negate profile `{target}`; pass `bare` or `full` directly"
                )));
            }
            let Some(identities) = expand_builtin_token(target) else {
                return Err(invalid(format!(
                    "unknown bundle or preset `{token}`; {}",
                    valid_builtin_tokens_help()
                )));
            };
            for identity in identities {
                if negated {
                    push_unique(&mut selection.disable, identity);
                } else {
                    selection.disable.retain(|entry| entry != identity);
                    if selection.profile == BuiltinBundleProfile::Bare {
                        push_unique(&mut selection.enable, identity);
                    }
                }
            }
        }

        // Fixed-point prerequisite closure for known built-in `requires` edges.
        // Explicit `-<prereq>` negations stay respected.
        loop {
            let mut added = Vec::new();
            for &(bundle_id, requires) in FIRST_PARTY_PREREQUISITES {
                if !selection.is_enabled(bundle_id) {
                    continue;
                }
                for &prereq in requires {
                    if !selection.is_enabled(prereq)
                        && !selection.disable.iter().any(|entry| entry == prereq)
                    {
                        added.push(prereq);
                    }
                }
            }
            if added.is_empty() {
                break;
            }
            for prereq in added {
                push_unique(&mut selection.enable, prereq);
            }
        }

        Ok(selection)
    }

    /// Format this selection as a canonical `--bundles <SPEC>` string that
    /// round-trips through [`Self::parse_spec`].
    #[must_use]
    pub fn to_spec(&self) -> String {
        fn short(id: &str) -> &str {
            id.strip_prefix("hya/").unwrap_or(id)
        }
        match self.profile {
            BuiltinBundleProfile::Full => {
                if self.disable.is_empty() {
                    "full".to_string()
                } else {
                    let mut parts = vec!["full".to_string()];
                    for id in FIRST_PARTY_BUNDLES {
                        if !self.is_enabled(id) {
                            parts.push(format!("-{}", short(id)));
                        }
                    }
                    parts.join(",")
                }
            }
            BuiltinBundleProfile::Bare => {
                let enabled = self.enabled_identities();
                if enabled.is_empty() {
                    "bare".to_string()
                } else {
                    enabled.into_iter().map(short).collect::<Vec<_>>().join(",")
                }
            }
        }
    }

    /// Whether built-in bundle `identity` is enabled under this selection.
    ///
    /// `disable` takes precedence over both `profile` and `enable`.
    #[must_use]
    pub fn is_enabled(&self, identity: &str) -> bool {
        if self.disable.iter().any(|entry| entry == identity) {
            return false;
        }
        match self.profile {
            BuiltinBundleProfile::Full => true,
            BuiltinBundleProfile::Bare => self.enable.iter().any(|entry| entry == identity),
        }
    }

    /// All trusted first-party identities enabled by this selection, in load order.
    #[must_use]
    pub fn enabled_identities(&self) -> Vec<&'static str> {
        FIRST_PARTY_BUNDLES
            .iter()
            .copied()
            .filter(|identity| self.is_enabled(identity))
            .collect()
    }

    /// Any configured `enable` or `disable` entries not present in [`FIRST_PARTY_BUNDLES`].
    #[must_use]
    pub fn unknown_identities(&self) -> Vec<String> {
        let mut unknown = Vec::new();
        for entry in self.enable.iter().chain(&self.disable) {
            if !FIRST_PARTY_BUNDLES.contains(&entry.as_str()) && !unknown.contains(entry) {
                unknown.push(entry.clone());
            }
        }
        unknown
    }
}

/// Resolution status for one built-in first-party bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuiltinBundleStatus {
    /// Built-in bundle was enabled and loaded cleanly.
    Loaded,
    /// Built-in bundle was disabled by profile or `disable` configuration.
    Disabled,
    /// Built-in bundle was superseded by a project or user-installed bundle.
    Overridden {
        /// Identity of the overriding bundle.
        by: String,
    },
    /// Built-in bundle source or packaged `.hyabundle` was not found on disk.
    Missing {
        /// Diagnostic detail explaining why it was missing.
        reason: String,
    },
    /// Built-in bundle source/package existed, but failed to prepare or validate.
    Failed {
        /// Diagnostic error detail.
        reason: String,
    },
}

/// Resolution entry for a single built-in bundle in [`BuiltinResolutionReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinBundleEntry {
    /// Built-in bundle identity from [`FIRST_PARTY_BUNDLES`].
    pub identity: &'static str,
    /// Outcome of resolving this built-in bundle.
    pub status: BuiltinBundleStatus,
}

/// Non-panicking resolution outcome across all trusted first-party bundles.
#[derive(Clone, Debug)]
pub struct BuiltinResolutionReport {
    /// Active selection used to resolve built-ins.
    pub selection: BuiltinBundleSelection,
    /// Catalogs successfully loaded from enabled, non-overridden built-ins.
    pub loaded: Vec<PreparedCatalog>,
    /// Per-builtin status entries in [`FIRST_PARTY_BUNDLES`] order.
    pub entries: Vec<BuiltinBundleEntry>,
    /// Configured `enable`/`disable` identities not matching [`FIRST_PARTY_BUNDLES`].
    pub unknown_configured: Vec<String>,
}

impl BuiltinResolutionReport {
    /// Loaded [`Bundle`] payloads from enabled, non-overridden built-ins.
    pub fn loaded_bundles(&self) -> impl Iterator<Item = &Bundle> {
        self.loaded
            .iter()
            .flat_map(|catalog| catalog.bundles().iter())
    }

    /// Find a loaded built-in bundle by identity.
    #[must_use]
    pub fn bundle(&self, identity: &str) -> Option<&Bundle> {
        self.loaded_bundles()
            .find(|bundle| bundle.identity().id == identity)
    }

    /// Look up the resolution status for a built-in bundle identity.
    #[must_use]
    pub fn status(&self, identity: &str) -> Option<&BuiltinBundleStatus> {
        self.entries
            .iter()
            .find(|entry| entry.identity == identity)
            .map(|entry| &entry.status)
    }
}

/// Load a first-party bundle if its trusted source or package exists, without
/// treating missing bundles as a fatal error.
///
/// # Errors
///
/// Returns [`BundleError::FirstPartyBundle`] when the identity is unknown, or
/// the preparation/package error if a present source/package is invalid.
pub fn first_party_bundle_optional(
    identity: &str,
) -> Result<Option<&'static PreparedCatalog>, BundleError> {
    if !FIRST_PARTY_BUNDLES.contains(&identity) {
        return Err(BundleError::FirstPartyBundle {
            identity: identity.to_owned(),
            detail: "unknown first-party identity".into(),
        });
    }
    let missing = |detail: String| BundleError::FirstPartyBundle {
        identity: identity.to_string(),
        detail,
    };
    let executable = std::env::current_exe().map_err(|error| missing(error.to_string()))?;
    let directory = executable
        .parent()
        .ok_or_else(|| missing("executable has no parent directory".to_string()))?;
    if first_party_source(directory, identity).is_none() {
        return Ok(None);
    }
    first_party_bundle(identity).map(Some)
}

/// Resolve all [`FIRST_PARTY_BUNDLES`] according to `selection` and `external_bundles`
/// (project `.hya/bundles/` and user-installed bundles), filtering and reporting
/// disabled, overridden, missing, or invalid built-ins cleanly without panicking.
#[must_use]
pub fn resolve_first_party_bundles(
    selection: &BuiltinBundleSelection,
    external_bundles: &[&Bundle],
) -> BuiltinResolutionReport {
    resolve_first_party_bundles_with(selection, external_bundles, |identity| {
        first_party_bundle_optional(identity).map(|opt| opt.cloned())
    })
}

/// Resolve [`FIRST_PARTY_BUNDLES`] using a custom loader callback.
///
/// This enables deterministic handling and testing of missing or failing
/// built-in bundles without touching process-global environment or caches.
pub fn resolve_first_party_bundles_with<F>(
    selection: &BuiltinBundleSelection,
    external_bundles: &[&Bundle],
    mut load: F,
) -> BuiltinResolutionReport
where
    F: FnMut(&str) -> Result<Option<PreparedCatalog>, BundleError>,
{
    let mut loaded = Vec::new();
    let mut entries = Vec::with_capacity(FIRST_PARTY_BUNDLES.len());
    for &identity in FIRST_PARTY_BUNDLES {
        if !selection.is_enabled(identity) {
            entries.push(BuiltinBundleEntry {
                identity,
                status: BuiltinBundleStatus::Disabled,
            });
            continue;
        }
        if let Some(overrider) = external_bundles
            .iter()
            .find(|bundle| bundle.identity().id == identity || bundle.overrides() == Some(identity))
        {
            entries.push(BuiltinBundleEntry {
                identity,
                status: BuiltinBundleStatus::Overridden {
                    by: overrider.identity().id.clone(),
                },
            });
            continue;
        }
        match load(identity) {
            Ok(Some(catalog)) => {
                loaded.push(catalog);
                entries.push(BuiltinBundleEntry {
                    identity,
                    status: BuiltinBundleStatus::Loaded,
                });
            }
            Ok(None) => {
                entries.push(BuiltinBundleEntry {
                    identity,
                    status: BuiltinBundleStatus::Missing {
                        reason: format!("no trusted source or package found for `{identity}`"),
                    },
                });
            }
            Err(error) => {
                let status = if matches!(error, BundleError::FirstPartyBundle { .. })
                    && error.to_string().contains("no trusted source or package")
                {
                    BuiltinBundleStatus::Missing {
                        reason: error.to_string(),
                    }
                } else {
                    BuiltinBundleStatus::Failed {
                        reason: error.to_string(),
                    }
                };
                entries.push(BuiltinBundleEntry { identity, status });
            }
        }
    }
    BuiltinResolutionReport {
        selection: selection.clone(),
        loaded,
        entries,
        unknown_configured: selection.unknown_identities(),
    }
}

/// Load a first-party bundle for the running executable, once per process.
///
/// # Errors
///
/// Returns [`BundleError::FirstPartyBundle`] when the identity is unknown or
/// its source/package is missing, or the load failure from [`load_first_party`].
pub fn first_party_bundle(identity: &str) -> Result<&'static PreparedCatalog, BundleError> {
    type Slot = Arc<Mutex<Option<&'static PreparedCatalog>>>;
    static LOADED: OnceLock<Mutex<HashMap<String, Slot>>> = OnceLock::new();
    if !FIRST_PARTY_BUNDLES.contains(&identity) {
        return Err(BundleError::FirstPartyBundle {
            identity: identity.to_owned(),
            detail: "unknown first-party identity".into(),
        });
    }
    let slot = LOADED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(identity.to_owned())
        .or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone();
    let mut loaded = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(catalog) = *loaded {
        return Ok(catalog);
    }
    let missing = |detail: String| BundleError::FirstPartyBundle {
        identity: identity.to_string(),
        detail,
    };
    let executable = std::env::current_exe().map_err(|error| missing(error.to_string()))?;
    let directory = executable
        .parent()
        .ok_or_else(|| missing("executable has no parent directory".to_string()))?;
    let source = first_party_source(directory, identity).ok_or_else(|| {
        missing(format!(
            "no trusted source or package near {}",
            executable.display()
        ))
    })?;
    // Loaded bundles are immutable process-lifetime data, like mapped tool libraries.
    let catalog: &'static PreparedCatalog =
        Box::leak(Box::new(load_first_party(&source, identity)?));
    *loaded = Some(catalog);
    Ok(catalog)
}
