//! Bundle management rows and failures shared by the bundle routes
//! (`ListBundles`, `InstallBundle`, `UninstallBundle`, `SetBundleEnabled`)
//! and `hya bundle`, both served by
//! [`crate::bundle_tooling::admin::BundleManager`].

/// Stable code: malformed path or package, or a package that fails validation or its self-check.
pub(crate) const BUNDLE_INVALID_REQUEST: &str = "BUNDLE_INVALID_REQUEST";
/// Stable code: no bundle with that id in the named scope.
pub(crate) const BUNDLE_NOT_FOUND: &str = "BUNDLE_NOT_FOUND";
/// Legacy code for immutable bundles.
pub(crate) const BUNDLE_IMMUTABLE: &str = "BUNDLE_IMMUTABLE";
/// Stable code: the install conflicts with an installed bundle (namespace, downgrade, content); `overwrite` replaces it.
pub(crate) const BUNDLE_CONFLICT: &str = "BUNDLE_CONFLICT";
/// Stable code: registry or filesystem failure.
pub(crate) const BUNDLE_CONTROL_FAILURE: &str = "BUNDLE_CONTROL_FAILURE";

/// What one bundle contributes, by id.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BundleListingComponents {
    /// Agent ids.
    pub agents: Vec<String>,
    /// Skill ids.
    pub skills: Vec<String>,
    /// Tool names.
    pub tools: Vec<String>,
    /// MCP server ids.
    pub mcp_servers: Vec<String>,
    /// Permission mode ids.
    pub permission_modes: Vec<String>,
    /// API endpoint names.
    pub apis: Vec<String>,
    /// Hook count.
    pub hooks: u32,
    /// The bundle declares a TUI extension.
    pub tui: bool,
    /// The TUI extension's permissions.
    pub tui_permissions: Vec<String>,
}

/// One bundle as installed or shipped (`ListBundles` row).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BundleListing {
    /// Bundle id.
    pub id: String,
    /// Bundle version.
    pub version: String,
    /// Publisher.
    pub publisher: String,
    /// `user` or `project`.
    pub scope: String,
    /// Manifest kind.
    pub kind: String,
    /// `active`, `shadowed`, `disabled`, or `unreadable`.
    pub state: String,
    /// Not in the disabled set.
    pub enabled: bool,
    /// `UninstallBundle` can remove it.
    pub removable: bool,
    /// Manifest description.
    pub description: String,
    /// Prepared digest; empty when unreadable.
    pub prepared_digest: String,
    /// Why it is unreadable.
    pub error: String,
    /// What it contributes.
    pub(crate) components: BundleListingComponents,
}

/// Bounded structured failure returned by the bundle control port.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleControlError {
    /// Machine-readable stable code.
    pub code: String,
    /// Human-readable diagnostic.
    pub message: String,
}

impl BundleControlError {
    /// Construct one failure.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BundleControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BundleControlError {}
