use serde::{Deserialize, Serialize};

use crate::BundleError;

/// Environment variable overriding `config.yaml`'s `bundles.builtin` selection
/// using the same comma-separated grammar as `--bundles <SPEC>`.
pub const BUILTIN_BUNDLES_ENV: &str = "HYA_BUILTIN_BUNDLES";

/// Named preset groups accepted by [`BuiltinBundleSelection::parse_spec`].
///
/// Each entry pairs an alias name with the registry bundle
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

/// Registry bundle profile (`config.yaml` -> `bundles.builtin.profile`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinBundleProfile {
    /// Enable all registry bundles by default (subject to `disable`).
    #[default]
    Full,
    /// Start with zero registry bundles enabled (`enable` selectively adds bundles).
    Bare,
}

/// Selective enable/disable configuration for registry bundles.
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
    format!("valid profiles: bare, full; presets: {presets}; or a bundle ID")
}

fn expand_builtin_token(token: &str) -> Option<Vec<String>> {
    if let Some((_, members)) = BUILTIN_BUNDLE_PRESETS
        .iter()
        .find(|(alias, _)| *alias == token)
    {
        return Some(members.iter().map(|id| (*id).to_string()).collect());
    }
    let id = if token.contains('/') {
        token.to_owned()
    } else {
        format!("hya/{token}")
    };
    crate::validation::is_bundle_identity(&id).then_some(vec![id])
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_string());
    }
}

impl BuiltinBundleSelection {
    /// Select all registry bundles (`profile: full`).
    #[must_use]
    pub fn full() -> Self {
        Self {
            profile: BuiltinBundleProfile::Full,
            enable: Vec::new(),
            disable: Vec::new(),
        }
    }

    /// Select no registry bundles (`profile: bare`).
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
    /// - `bare` — zero registry bundles (`profile: bare`).
    /// - `full` — all registry bundles (`profile: full`).
    /// - Comma-separated bundle names/IDs and preset aliases (additive on
    ///   `bare` unless `full` appears as the first token):
    ///   - Full IDs (`hya/workflow`) or short names (`workflow`).
    ///   - Preset group aliases (`static` / `presets`, `tui`, `providers`; see
    ///     [`BUILTIN_BUNDLE_PRESETS`]).
    ///   - Negation prefix `-<name>` or `-<preset>` (for example
    ///     `full,-network,-multi-agent` or `tui,-core-commands`).
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::InvalidBuiltinSelection`] when `spec` is empty,
    /// contains an empty comma-separated segment, places `bare`/`full` after
    /// the first token or negates a profile, or names an invalid bundle identifier.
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
                    push_unique(&mut selection.disable, &identity);
                } else {
                    selection.disable.retain(|entry| entry != &identity);
                    if selection.profile == BuiltinBundleProfile::Bare {
                        push_unique(&mut selection.enable, &identity);
                    }
                }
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
                    parts.extend(self.disable.iter().map(|id| format!("-{}", short(id))));
                    parts.join(",")
                }
            }
            BuiltinBundleProfile::Bare => {
                let enabled = self
                    .enable
                    .iter()
                    .map(String::as_str)
                    .filter(|id| self.is_enabled(id))
                    .collect::<Vec<_>>();
                if enabled.is_empty() {
                    "bare".to_string()
                } else {
                    enabled.into_iter().map(short).collect::<Vec<_>>().join(",")
                }
            }
        }
    }

    /// Whether registry bundle `identity` is enabled under this selection.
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

    /// Whether this selection explicitly selects the empty bundle set.
    #[must_use]
    pub fn is_bare(&self) -> bool {
        self.profile == BuiltinBundleProfile::Bare && self.enable.is_empty()
    }

    /// Entries that are not valid bundle IDs.
    #[must_use]
    pub fn unknown_identities(&self) -> Vec<String> {
        self.enable
            .iter()
            .chain(&self.disable)
            .filter(|id| !crate::validation::is_bundle_identity(id))
            .cloned()
            .collect()
    }
}
