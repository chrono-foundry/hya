//! The tools of hya itself. Only this file names the crates that implement them.
use crate::tool::ToolRegistry;

#[cfg(feature = "code-mode")]
pub use hya_code_mode::code_mode::{
    CodeModeConfig, JudgeConfig, Persistence, tool_name as code_tool_name,
};

/// Default tools for this build, before adding any runtime sources.
#[must_use]
pub fn bare_tool_registry() -> ToolRegistry {
    #[cfg(feature = "builtins")]
    {
        hya_builtins::tools::standard_registry()
    }
    #[cfg(not(feature = "builtins"))]
    {
        ToolRegistry::default()
    }
}

/// Add the tool that runs scripts. Agents and prompts refer to it by name, so
/// no other source can take that name.
#[cfg(feature = "code-mode")]
pub fn add_code_tool(
    tools: &ToolRegistry,
    config: CodeModeConfig,
) -> Result<(), crate::tool::DuplicateName> {
    use hya_code_mode::code_mode::{CodeModeTool, register};
    let name = code_tool_name(config.persistence == Persistence::Session);
    register(tools, std::sync::Arc::new(CodeModeTool::new(config)))?;
    tools.set_protected(name);
    Ok(())
}

#[cfg(all(test, feature = "code-mode"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        AgentCatalog, RuntimeRegistry, RuntimeSource, RuntimeSourceExport, RuntimeSourceId,
        RuntimeSourceKind,
        bundle::BundleCatalog,
        tool::{NamedTool, ToolPermission},
    };
    use std::sync::Arc;

    #[test]
    fn the_code_tool_is_mounted_and_keeps_its_name() {
        let tools = bare_tool_registry();
        add_code_tool(&tools, CodeModeConfig::default()).unwrap();
        let name = code_tool_name(CodeModeConfig::default().persistence == Persistence::Session);
        let tool = tools.get(name).unwrap();
        let catalog = BundleCatalog::from_entries([]).unwrap();
        let catalog = Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap());
        let registry = RuntimeRegistry::new(tools, catalog);

        let plugin = |id: &str, canonical: &str, alias: &str| {
            let tool = Arc::new(NamedTool::new(canonical, Arc::clone(&tool)));
            let aliases = vec![alias.to_owned()];
            let export =
                RuntimeSourceExport::tool("x", canonical, aliases, tool, ToolPermission::Tool);
            let id = RuntimeSourceId::plugin(id);
            RuntimeSource::new(id, [1; 32], Arc::new(()), vec![export])
        };
        registry
            .refresh(|c| {
                let sources = vec![
                    plugin("alias", "alias__x", name),
                    plugin("same", name, "other"),
                    plugin("good", "good__x", "look"),
                ];
                let isolated =
                    c.replace_sources_of_kind_isolating(RuntimeSourceKind::Plugin, sources);
                let ids: Vec<_> = isolated.iter().map(|s| s.id.configured_id()).collect();
                assert_eq!(ids, ["alias", "same"]);
                Ok(())
            })
            .unwrap();
        let snapshot = registry.active_snapshot();
        let point = snapshot
            .mount_table()
            .exclusive(&format!("hya.tool/{name}"));
        let layers = point.unwrap().stack.iter().map(|n| n.provider_id.as_str());
        assert_eq!(layers.collect::<Vec<_>>(), ["builtin"]);
        assert!(snapshot.tools().resolve("look").is_some());
    }
}
