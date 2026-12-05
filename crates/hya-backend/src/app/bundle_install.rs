//! Install policy shared by the user registry and Project directories.

use crate::bundle::{Bundle, BundleCatalog, PreparedRuntimeKind};

use crate::app::bundle_registry::BundleRegistryError;

/// How an install reacts when the incoming bundle's namespace is contested.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceInstallPolicy {
    /// Refuse the install on any namespace or downgrade conflict.
    DenyConflicts,
    /// Upgrade the native ABI artifact within a registry release while
    /// retaining the usual namespace and downgrade protections.
    UpgradeNativeAbi,
    /// Resolve a cross-bundle namespace conflict by replacing the incumbent
    /// bundle, and accept downgrades of the same bundle id.
    OverwriteConflicts,
}

/// What [`crate::app::bundle_registry::BundleRegistry::install`] would do with a candidate, as reported by
/// [`crate::app::bundle_registry::BundleRegistry::plan_install`] without writing anything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleInstallPlan {
    /// Effect on the candidate's own bundle id.
    pub action: BundleInstallAction,
    /// Other installed bundle ids removed because the candidate takes over
    /// their namespace (only under [`NamespaceInstallPolicy::OverwriteConflicts`]).
    pub displaced: Vec<String>,
}

/// Effect of an install on the candidate's bundle id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BundleInstallAction {
    /// The bundle id is not installed yet.
    Install,
    /// The installed release or native ABI artifact would be replaced.
    Replace {
        /// Version currently installed.
        installed_version: String,
    },
    /// The same package content is already installed.
    Unchanged,
}

/// Semver-aware downgrade check: `true` when `incoming` is strictly lower
/// than `installed`. Non-semver versions never count as downgrades (they keep
/// the legacy replace-always behavior). Shared with project-scope installs so
/// both scopes apply one rule.
#[must_use]
pub(crate) fn is_downgrade(incoming: &str, installed: &str) -> bool {
    match (
        semver::Version::parse(incoming),
        semver::Version::parse(installed),
    ) {
        (Ok(incoming), Ok(installed)) => incoming < installed,
        _ => false,
    }
}

/// Where an install lands, which decides the rules [`plan_install`] applies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InstallScope {
    /// The user registry: the merged catalog must validate, and a
    /// same-version content change requires an explicit native ABI upgrade.
    User,
    /// A `.hya/bundles` directory: the caller validates the catalog
    /// ([`validate_install_catalog`]), and overwrite replaces a same-version
    /// content change.
    Project,
}

/// Refuse an incoming bundle that claims one of `reserved_agent_ids`.
///
/// # Errors
/// [`BundleRegistryError::BundleAgentIdReserved`] for the first such agent.
pub(crate) fn check_reserved_agents(
    incoming: &Bundle,
    reserved_agent_ids: &[&str],
) -> Result<(), BundleRegistryError> {
    for agent in incoming.agents() {
        if reserved_agent_ids.contains(&agent.id.as_str()) {
            return Err(BundleRegistryError::BundleAgentIdReserved {
                bundle_id: incoming.identity().id.clone(),
                agent_id: agent.id.as_str().to_string(),
            });
        }
    }
    Ok(())
}

/// Plan against the readable installations. Each scope supplies its own content digest.
///
/// # Errors
/// A downgrade, namespace conflict, or same-version content conflict the
/// policy refuses, or (user scope) a merged catalog that does not validate.
pub(crate) fn plan_install<'a, D: PartialEq + ?Sized + 'a>(
    installed: impl Iterator<Item = (&'a Bundle, &'a D)> + Clone,
    incoming: &Bundle,
    incoming_digest: &D,
    policy: NamespaceInstallPolicy,
    scope: InstallScope,
) -> Result<BundleInstallPlan, BundleRegistryError> {
    let identity = incoming.identity();
    let bundle_id = &identity.id;
    let version = &identity.version;
    if let Some(major) = native_abi_major(incoming) {
        crate::bundle::require_native_abi(bundle_id, Some(major))?;
    }
    let namespace = incoming.namespace();
    let existing = installed
        .clone()
        .find(|(bundle, _)| &bundle.identity().id == bundle_id);
    let installed_version = existing.map(|(bundle, _)| &bundle.identity().version);
    let same_content = existing.is_some_and(|(_, digest)| digest == incoming_digest);
    let deny_conflicts = policy != NamespaceInstallPolicy::OverwriteConflicts;
    let abi_upgrade = policy == NamespaceInstallPolicy::UpgradeNativeAbi
        && scope == InstallScope::User
        && existing.is_some_and(|(old, _)| {
            old.identity().publisher == identity.publisher
                && native_abi_major(old)
                    .zip(native_abi_major(incoming))
                    .is_some_and(|(installed, selected)| {
                        matches!(installed, 1 | 2) && selected == 3
                    })
        });

    if let Some(installed_version) = installed_version
        && !same_content
        && deny_conflicts
        && is_downgrade(version, installed_version)
    {
        return Err(BundleRegistryError::BundleDowngradeRequired {
            bundle_id: bundle_id.clone(),
            installed_version: installed_version.clone(),
            incoming_version: version.clone(),
        });
    }

    let displaced: Vec<String> = installed
        .clone()
        .map(|(bundle, _)| bundle)
        .filter(|bundle| &bundle.identity().id != bundle_id && bundle.namespace() == namespace)
        .map(|bundle| bundle.identity().id.clone())
        .collect();
    if let Some(owner) = displaced.first()
        && deny_conflicts
    {
        return Err(BundleRegistryError::NamespaceConflict {
            namespace: namespace.to_string(),
            existing_bundle_id: owner.clone(),
            incoming_bundle_id: bundle_id.clone(),
        });
    }

    if scope == InstallScope::User {
        let replaces =
            !same_content && installed_version.is_some_and(|old| old != version || abi_upgrade);
        let adds_candidate = existing.is_none() || replaces || !displaced.is_empty();
        validate_install_catalog(
            installed.map(|(bundle, _)| bundle),
            replaces.then_some(bundle_id.as_str()),
            &displaced,
            adds_candidate.then_some(incoming),
        )?;
    }

    let action = match installed_version {
        None => BundleInstallAction::Install,
        Some(_) if same_content => BundleInstallAction::Unchanged,
        Some(old)
            if old == version
                && !abi_upgrade
                && (deny_conflicts || scope == InstallScope::User) =>
        {
            return Err(BundleRegistryError::BundleContentConflict {
                bundle_id: bundle_id.clone(),
                version: version.clone(),
            });
        }
        Some(old) => BundleInstallAction::Replace {
            installed_version: old.clone(),
        },
    };
    Ok(BundleInstallPlan { action, displaced })
}

/// The declared native ABI major, including retired majors in installed records.
pub(crate) fn native_abi_major(bundle: &Bundle) -> Option<u32> {
    bundle
        .runtime()
        .filter(|runtime| runtime.kind == PreparedRuntimeKind::Native)
        .and_then(|runtime| runtime.abi_version)
}

/// Validate the catalog `installed` becomes after an install: without
/// `replaced_id` and the `displaced` ids, plus `incoming`.
///
/// # Errors
/// The resulting catalog does not validate.
pub(crate) fn validate_install_catalog<'a>(
    installed: impl Iterator<Item = &'a Bundle>,
    replaced_id: Option<&str>,
    displaced: &[String],
    incoming: Option<&'a Bundle>,
) -> Result<(), BundleRegistryError> {
    let complete: Vec<_> = installed
        .filter(|bundle| {
            let id = &bundle.identity().id;
            replaced_id != Some(id.as_str()) && !displaced.contains(id)
        })
        .chain(incoming)
        .cloned()
        .collect();
    BundleCatalog::from_prepared(&complete)?;
    Ok(())
}
