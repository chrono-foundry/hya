use std::sync::Arc;

use crate::bundle::{
    AgentRole, Bundle, BundleCatalog, BundleIdentity, ModelPolicy, PreparedAgent, ResourceView,
};
use crate::tool::ToolRegistry;
use hya_native_v3_wire::domain::AgentName;

use crate::engine::RuntimeRegistry;
use crate::engine::agent_catalog::AgentCatalog;

mod stand_ins;
pub(crate) use stand_ins::{stand_in_registry, standard_with_stand_ins};

pub(crate) fn runtime(tools: ToolRegistry) -> Arc<RuntimeRegistry> {
    // `hya-main`, `hya-title`, and the multi-agent workers come from their
    // first-party bundles, so the fixture only has to add the ids these unit
    // tests spawn.
    let bundles = ["resident", "reviewer"]
        .into_iter()
        .map(|stable_id| Bundle {
            profile: None,
            services: None,
            check: None,
            format_version: 5,
            identity: BundleIdentity {
                id: format!("hya/core-unit-tests-{stable_id}"),
                version: "0.0.0".to_string(),
                publisher: "hya-tests".to_string(),
            },
            namespace: None,
            digest: format!("test-only-{stable_id}"),
            agents: vec![PreparedAgent {
                private: false,
                id: AgentName::new(stable_id),
                description: None,
                role: AgentRole::Main,
                color: None,
                prompt: None,
                prompt_source: None,
                prompt_digest: None,
                model_policy: ModelPolicy::default(),
                workdir: None,
                resource_view: ResourceView::default(),
                can_spawn: Vec::new(),
                hook_refs: Vec::new(),
                advertise: Vec::new(),
                handoff: crate::bundle::HandoffPolicy::Model,
            }],
            tools: Vec::new(),
            skills: Vec::new(),
            mcp: Vec::new(),
            hooks: Vec::new(),
            extensions: Vec::new(),
            tui: None,

            schemas: vec![],
            process: None,
            apis: vec![],
            commands: Vec::new(),
            runtime: None,
            permission_modes: vec![],
            cli: Vec::new(),
            requires: Vec::new(),
            default_agent: None,
            overrides: None,
            tool_plane: crate::bundle::BundleToolPlane::InternalPublic,
        })
        .collect::<Vec<_>>();
    let mut bundles = bundles.into_iter().collect::<Vec<_>>();
    bundles.extend(first_party(&["hya/multi-agent", "hya/core-agents"]));
    let catalog = BundleCatalog::from_prepared(&bundles);
    let Ok(catalog) = catalog else {
        panic!("unit-test catalog must be valid: {catalog:?}");
    };
    let catalog = AgentCatalog::new(Arc::new(catalog));
    let Ok(catalog) = catalog else {
        panic!("unit-test agent catalog must be valid: {catalog:?}");
    };
    Arc::new(RuntimeRegistry::new(tools, Arc::new(catalog)))
}

/// The prepared bundles of first-party packages (`hya/core-agents` gives the
/// `hya-main` roster).
pub(crate) fn first_party(ids: &[&str]) -> Vec<Bundle> {
    ids.iter()
        .flat_map(|id| first_party_catalog(id).bundles().to_vec())
        .collect()
}

/// The prepared catalog of the first-party package `id`.
pub(crate) fn first_party_catalog(id: &str) -> &'static crate::bundle::PreparedCatalog {
    stand_ins::fixture_catalog(id)
}

/// Tool ids every first-party manifest declares, as `hya-backend` hands them to
/// [`RuntimeRegistry::set_known_bundle_tools`].
pub(crate) fn first_party_declared_tools() -> std::collections::BTreeSet<String> {
    [
        "hya/hashline",
        "hya/coding-extras",
        "hya/multi-agent",
        "hya/agent-channels",
        "hya/network",
        "hya/plan",
        "hya/workflow",
    ]
    .iter()
    .flat_map(|id| first_party_catalog(id).bundles())
    .flat_map(Bundle::tools)
    .map(|tool| tool.local_id.clone())
    .collect()
}
