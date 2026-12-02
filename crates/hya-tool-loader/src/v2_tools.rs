//! The one load path of a native ABI v2 bundle, first-party or installed:
//! read the bundle's `resources.tools` descriptors, load its library, and
//! register the tools it exports under those descriptors.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use hya_bundle::{Bundle, PreparedNativeCapability, PreparedResource};
use hya_runtime_abi::{AbiError, HostRuntime, NativeRegistrations};
use hya_tool::ResolvedTool;
use hya_tool::effects::{
    EffectClass, EffectSelector, Exclusivity, ToolCallEffects, apply_patch_effects,
};
use hya_tool::{AliasVisibility, Tool, ToolPermission, ToolRegistry, ToolViewFlags};
use serde::Deserialize;
use serde_json::Value;

use crate::v2::{load_v2, load_v2_from_path};

#[derive(Deserialize)]
#[serde(untagged)]
enum DescriptorAlias {
    Name(String),
    Detailed {
        name: String,
        #[serde(default)]
        visibility: Option<AliasVisibility>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DescriptorPermission {
    ReadOnly,
    Tool,
    Command,
    Task,
    Interactive,
}

/// The fields of a tool descriptor (`tools/<id>.json` or one entry of
/// `tools/tools.yaml`) the registry records; hya-bundle validated the rest.
#[derive(Deserialize)]
struct ToolDescriptor {
    name: String,
    #[serde(default)]
    permission: Option<DescriptorPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effects: Option<EffectSelector>,
    #[serde(default)]
    aliases: Vec<DescriptorAlias>,
    #[serde(default)]
    prompt_hint: Option<String>,
    #[serde(default)]
    protected: bool,
    #[serde(default)]
    view: ToolViewFlags,
    #[serde(default)]
    file_operations_rule: Option<String>,
}

/// Load the descriptor selected by a bundle's `resources.tools` entry.
pub(crate) fn descriptor_value(resource: &PreparedResource) -> Result<Value, String> {
    let path = &resource.source_path;
    let mut value: Value = if path.ends_with(".json") {
        serde_json::from_str(&resource.content).map_err(|error| format!("{path}: {error}"))?
    } else {
        serde_norway::from_str(&resource.content).map_err(|error| format!("{path}: {error}"))?
    };
    if let Some(tools) = value.get_mut("tools") {
        return tools
            .as_array_mut()
            .and_then(|tools| {
                tools.iter_mut().find(|tool| {
                    tool.get("name").and_then(Value::as_str) == Some(&resource.local_id)
                })
            })
            .map(Value::take)
            .ok_or_else(|| format!("{path}: no entry for `{}`", resource.local_id));
    }
    Ok(value)
}

/// Read the effects declared by a tool descriptor in a prepared JS bundle.
pub fn tool_effect_selector(resource: &PreparedResource) -> Result<Option<EffectSelector>, String> {
    let path = resource.source_path.as_str();
    if !(path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")) {
        return Ok(None);
    }
    let mut descriptor = descriptor_value(resource)?;
    match descriptor.get_mut("effects") {
        Some(value) => serde_json::from_value(value.take())
            .map_err(|error| format!("{}: {error}", resource.source_path)),
        None => Ok(None),
    }
}

/// One tool a bundle declares, with everything its registry entry records.
struct DeclaredTool {
    name: String,
    permission: ToolPermission,
    effects: Option<EffectSelector>,
    aliases: Vec<(String, AliasVisibility)>,
    prompt: Option<String>,
    protected: bool,
    view: ToolViewFlags,
    /// The bundle whose same-named tool this one replaces (descriptor,
    /// manifest resource, or bundle-level `overrides`).
    overrides: Option<String>,
    /// Replaces the kernel prompt's rule that sends file operations to
    /// `bash` in a round that offers this tool.
    file_operations_rule: Option<String>,
}

fn declared_tools(bundle: &Bundle) -> Result<Vec<DeclaredTool>, String> {
    let identity = bundle.identity().id.as_str();
    let mut declared = Vec::with_capacity(bundle.tools().len());
    for resource in bundle.tools() {
        let path = &resource.source_path;
        let value = descriptor_value(resource).map_err(|error| format!("{identity}: {error}"))?;
        let descriptor: ToolDescriptor = serde_json::from_value(value)
            .map_err(|error| format!("{identity}: {path}: {error}"))?;
        if descriptor.name != resource.local_id {
            return Err(format!(
                "{identity}: {path} declares `{}` but its resource id is `{}`",
                descriptor.name, resource.local_id
            ));
        }
        let mut seen = BTreeSet::new();
        let aliases = descriptor
            .aliases
            .into_iter()
            .map(|alias| match alias {
                DescriptorAlias::Name(name) => (name, AliasVisibility::Hidden),
                DescriptorAlias::Detailed { name, visibility } => {
                    (name, visibility.unwrap_or(AliasVisibility::Hidden))
                }
            })
            .chain(
                resource
                    .aliases
                    .iter()
                    .map(|alias| (alias.clone(), AliasVisibility::Hidden)),
            )
            .filter(|(name, _)| seen.insert(name.clone()))
            .collect();
        declared.push(DeclaredTool {
            name: descriptor.name,
            permission: match descriptor.permission {
                Some(DescriptorPermission::ReadOnly) => ToolPermission::ReadOnly,
                Some(DescriptorPermission::Command) => ToolPermission::Command,
                Some(DescriptorPermission::Task) => ToolPermission::Task,
                Some(DescriptorPermission::Tool | DescriptorPermission::Interactive) | None => {
                    ToolPermission::Tool
                }
            },
            effects: descriptor.effects,
            aliases,
            prompt: descriptor.prompt_hint,
            protected: descriptor.protected,
            view: descriptor.view,
            overrides: resource
                .overrides
                .clone()
                .or_else(|| bundle.overrides().map(str::to_owned)),
            file_operations_rule: descriptor.file_operations_rule,
        });
    }
    Ok(declared)
}

#[cfg(unix)]
pub(crate) fn register_native_tools(
    registry: &ToolRegistry,
    bundle: &Bundle,
    tools: Vec<Arc<dyn Tool>>,
    queries: HashMap<String, Arc<dyn hya_tool::effects::EffectQuery>>,
    bundle_slots: Option<Arc<tokio::sync::Semaphore>>,
) -> Result<(), String> {
    register_declared_with_queries(
        registry,
        &bundle.identity().id,
        declared_tools(bundle)?,
        tools,
        queries,
        bundle_slots,
    )
}

/// The registry origin of `identity`, interned once per process.
fn origin(identity: &str) -> &'static str {
    static ORIGINS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut origins = ORIGINS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(origin) = origins.get(identity) {
        return origin;
    }
    let origin: &'static str = Box::leak(identity.to_string().into_boxed_str());
    origins.insert(origin);
    origin
}

/// Register `tools`, which the library of bundle `identity` exported, under
/// its `declared` descriptors.
///
/// A name another bundle already registered is resolved by `overrides`, never
/// by load order: exactly one of the two must declare `overrides: <the
/// other>` (`hya/bare` for a standard tool), and that one's tool is kept.
fn register_declared(
    registry: &ToolRegistry,
    identity: &str,
    declared: Vec<DeclaredTool>,
    tools: Vec<Arc<dyn Tool>>,
) -> Result<(), String> {
    register_declared_with_queries(registry, identity, declared, tools, HashMap::new(), None)
}

fn register_declared_with_queries(
    registry: &ToolRegistry,
    identity: &str,
    declared: Vec<DeclaredTool>,
    tools: Vec<Arc<dyn Tool>>,
    mut queries: HashMap<String, Arc<dyn hya_tool::effects::EffectQuery>>,
    bundle_slots: Option<Arc<tokio::sync::Semaphore>>,
) -> Result<(), String> {
    let exported = tools
        .iter()
        .map(|tool| tool.name())
        .collect::<BTreeSet<_>>();
    let names = declared
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<BTreeSet<_>>();
    if exported != names || exported.len() != tools.len() {
        return Err(format!(
            "{identity} library exports {:?} but its resources.tools declare {names:?}",
            tools.iter().map(|tool| tool.name()).collect::<Vec<_>>()
        ));
    }
    // Decide every entry before changing the registry.
    let mut replaced = BTreeSet::new();
    let mut kept = Vec::with_capacity(declared.len());
    for tool in declared {
        let Some(existing) = registry.resolve(&tool.name) else {
            kept.push(tool);
            continue;
        };
        let owner = registry
            .builtin_bundle_origin(&tool.name)
            .filter(|_| existing.tool.name() == tool.name)
            .ok_or_else(|| {
                format!(
                    "{identity}: `{}` is already registered as `{}`",
                    tool.name,
                    existing.tool.name()
                )
            })?;
        let ours = tool.overrides.as_deref() == Some(owner);
        let theirs = registry.declared_override(&tool.name).as_deref() == Some(identity);
        match (ours, theirs) {
            (true, false) => {
                replaced.insert(tool.name.clone());
                kept.push(tool);
            }
            (false, true) => {}
            _ => {
                return Err(format!(
                    "`{}` is exported by both {owner} and {identity}; exactly one must declare \
                     `overrides: <the other>`",
                    tool.name
                ));
            }
        }
    }
    // One rule per text, naming every kept tool that declares it, in declaration order.
    let mut file_operations_rules: Vec<(String, Vec<String>)> = Vec::new();
    for tool in &kept {
        let Some(text) = &tool.file_operations_rule else {
            continue;
        };
        match file_operations_rules
            .iter_mut()
            .find(|(known, _)| known == text)
        {
            Some((_, tools)) => tools.push(tool.name.clone()),
            None => file_operations_rules.push((text.clone(), vec![tool.name.clone()])),
        }
    }
    let mut claimed = kept
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<BTreeSet<_>>();
    for (alias, _) in kept.iter().flat_map(|tool| &tool.aliases) {
        let taken = registry
            .resolve(alias)
            .is_some_and(|resolved| !replaced.contains(resolved.tool.name()));
        if hya_tool::is_reserved_kernel_tool(alias) || taken || !claimed.insert(alias.clone()) {
            return Err(format!(
                "{identity}: alias `{alias}` is reserved or already registered"
            ));
        }
    }

    let origin = origin(identity);
    for name in &replaced {
        registry.remove(name);
    }
    let mut tools = tools;
    for tool in kept {
        let implementation = tools
            .iter()
            .position(|exported| exported.name() == tool.name)
            .map(|index| tools.swap_remove(index))
            .ok_or_else(|| format!("{identity} exports no `{}`", tool.name))?;
        let hashline_reader = identity == "hya/hashline"
            && matches!(tool.name.as_str(), "read" | "grep")
            && tool.overrides.as_deref() == Some("hya/bare")
            && !queries.contains_key(&tool.name);
        let resolved = ResolvedTool::new(implementation, tool.permission);
        let mut resolved = if identity == "hya/coding-extras" && tool.name == "apply_patch" {
            resolved.with_effects(Arc::new(apply_patch_effects))
        } else if identity == "hya/multi-agent" && tool.name == "wait" {
            // The v2 tool stages acknowledgments despite its permission class.
            resolved.with_effects(Arc::new(|_, _| {
                ToolCallEffects::new(EffectClass::SessionControl, Exclusivity::Exclusive)
            }))
        } else if hashline_reader {
            let is_read = tool.name == "read";
            let selector = tool.effects;
            resolved
                .with_effects(Arc::new(move |input, workdir| {
                    let effects = if is_read {
                        let path = input
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|path| !path.is_empty())
                            .or_else(|| input.get("filePath").and_then(Value::as_str));
                        ToolCallEffects::read_only().with_path(workdir, path, true, false)
                    } else {
                        hya_tool::effects::grep_effects(input, workdir)
                    };
                    if effects.exclusivity == Exclusivity::Exclusive {
                        return effects;
                    }
                    if let Some(selector) = &selector {
                        let declared = selector.resolve(input, workdir);
                        let mut effects = effects;
                        effects.read_set.extend(declared.read_set);
                        effects.write_set = declared.write_set;
                        effects.effect_class = declared.effect_class;
                        effects.exclusivity = declared.exclusivity;
                        effects.barrier = declared.barrier;
                        effects
                    } else {
                        effects
                    }
                }))
                .with_hashline_reader()
        } else {
            resolved.with_effect_selector(tool.effects)
        };
        resolved.effect_query = queries.remove(&tool.name);
        resolved.bundle_slots = bundle_slots.clone();
        registry.register_resolved_builtin(
            resolved,
            tool.aliases
                .iter()
                .map(|(alias, visibility)| (alias.as_str(), *visibility)),
            origin,
            tool.prompt.as_deref(),
        );
        registry.set_view_flags(&tool.name, tool.view);
        if tool.protected {
            registry.set_protected(&tool.name);
        }
        if let Some(target) = &tool.overrides {
            registry.set_overrides(&tool.name, target);
        }
    }
    for (text, tools) in file_operations_rules {
        registry.add_file_operations_rule(tools, &text);
    }
    Ok(())
}

/// Reject provider kinds from a bundle whose manifest does not declare the
/// `providers` capability; provider kinds are collected only from bundles
/// that declare it, so they would otherwise be dropped silently.
pub(crate) fn check_declared_providers(
    bundle: &Bundle,
    regs: &NativeRegistrations,
) -> Result<(), String> {
    let declared = bundle.runtime().is_some_and(|runtime| {
        runtime
            .capabilities
            .contains(&PreparedNativeCapability::Providers)
    });
    if regs.providers.is_empty() || declared {
        return Ok(());
    }
    Err(format!(
        "{} registers providers but does not declare the providers capability",
        bundle.identity().id
    ))
}

/// Why a native bundle did not load.
#[derive(Debug)]
pub enum LoadError {
    /// Its library is missing, or fails the ABI check or registration.
    Library {
        /// The bundle id.
        bundle: String,
        /// What loading the library reported.
        error: AbiError,
    },
    /// The bundle breaks a loader rule: it is unknown, carries no library,
    /// a descriptor is malformed, its exported tools or provider kinds differ
    /// from what it declares, or a shared tool name is not settled.
    Bundle(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Library { bundle, error } => write!(f, "load {bundle}: {error}"),
            Self::Bundle(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for LoadError {}

/// Stage the library an installed package carries (`runtime.library`).
fn packaged_library(bundle: &Bundle, library: &str) -> Result<std::path::PathBuf, String> {
    let identity = bundle.identity().id.as_str();
    let resource = bundle
        .extensions()
        .iter()
        .find(|resource| resource.source_path == library && resource.binary_base64.is_some())
        .ok_or_else(|| format!("{identity}: package carries no library at {library}"))?;
    let payload = resource
        .source_bytes()
        .map_err(|error| format!("{identity}: {error}"))?;
    let filename = std::path::Path::new(library)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| format!("{identity}: invalid library path {library}"))?;
    crate::library::stage_library(&payload, filename)
}

/// Load the native ABI v2 bundle `bundle` and register its tools into
/// `registry` under its `resources.tools` descriptors, returning its other
/// registrations (services, hooks, rewriters, APIs, reducers, URI handlers,
/// drivers, hook points).
///
/// A package that carries its library (`runtime.library`) loads that library;
/// any other bundle loads the lockstep library built beside the executable.
///
/// # Errors
/// The library is missing or fails the ABI check or registration, its
/// exported tools differ from the declared ones, a descriptor is malformed, a
/// name is kernel-exclusive or already registered, or a name two bundles
/// export is not settled by exactly one `overrides`.
pub fn load_native_bundle(
    registry: &ToolRegistry,
    bundle: &Bundle,
    runtime: Arc<dyn HostRuntime>,
) -> Result<NativeRegistrations, LoadError> {
    let identity = bundle.identity().id.as_str();
    let declared = declared_tools(bundle).map_err(LoadError::Bundle)?;
    let loaded = match bundle
        .runtime()
        .and_then(|runtime| runtime.library.as_deref())
    {
        Some(library) => {
            let staged = packaged_library(bundle, library).map_err(LoadError::Bundle)?;
            let loaded = load_v2_from_path(identity, &staged, runtime);
            crate::library::remove_staged_temp(&staged);
            loaded
        }
        None => load_v2(identity, runtime),
    };
    let mut regs = loaded.map_err(|error| LoadError::Library {
        bundle: identity.to_string(),
        error,
    })?;
    check_declared_providers(bundle, &regs).map_err(LoadError::Bundle)?;
    let tools = std::mem::take(&mut regs.tools);
    register_declared(registry, identity, declared, tools).map_err(LoadError::Bundle)?;
    Ok(regs)
}

/// Load an installed native ABI v2 bundle, which must carry
/// its library, through [`load_native_bundle`].
///
/// # Errors
/// The bundle carries no library, or [`load_native_bundle`] fails.
pub fn load_installed_native_bundle(
    registry: &ToolRegistry,
    bundle: &Bundle,
    runtime: Arc<dyn HostRuntime>,
) -> Result<NativeRegistrations, LoadError> {
    if bundle
        .runtime()
        .and_then(|runtime| runtime.library.as_deref())
        .is_none()
    {
        return Err(LoadError::Bundle(format!(
            "{}: native runtime declares no `library`",
            bundle.identity().id
        )));
    }
    load_native_bundle(registry, bundle, runtime)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use async_trait::async_trait;
    use hya_bundle::{BundleError, BundleSource, SourceFile};
    use hya_bundle_prepare::prepare_package;
    use hya_proto::{ToolName, ToolSchema};
    use hya_provider::ProviderKindEntry;
    use hya_provider_test_support::stub_protocol;
    use hya_tool::{ToolCtx, ToolError};

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new(self.0),
                description: String::new(),
                input_schema: serde_json::json!({ "type": "object" }),
                output_schema: None,
            }
        }
        async fn execute(&self, _ctx: &ToolCtx, _input: Value) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }
    }

    fn declared(json: &str, overrides: Option<&str>) -> DeclaredTool {
        let descriptor: ToolDescriptor = serde_json::from_str(json).unwrap();
        DeclaredTool {
            name: descriptor.name,
            permission: ToolPermission::ReadOnly,
            effects: descriptor.effects,
            aliases: Vec::new(),
            prompt: descriptor.prompt_hint,
            protected: descriptor.protected,
            view: descriptor.view,
            overrides: overrides.map(str::to_owned),
            file_operations_rule: descriptor.file_operations_rule,
        }
    }

    fn load(
        registry: &ToolRegistry,
        identity: &str,
        overrides: Option<&str>,
    ) -> Result<(), String> {
        register_declared(
            registry,
            identity,
            vec![declared(r#"{ "name": "wait" }"#, overrides)],
            vec![Arc::new(Named("wait"))],
        )
    }

    #[test]
    fn native_descriptor_effects_and_hashline_cap_survive_an_alias() {
        use hya_tool::effects::{EffectClass, ResourceKey};
        use serde_json::json;

        let registry = ToolRegistry::default();
        let mut read = declared(
            r#"{"name":"read","effects":{"effect_class":"read_only","read_set":["/filePath"]}}"#,
            Some("hya/bare"),
        );
        read.aliases
            .push(("inspect".into(), AliasVisibility::Hidden));
        register_declared(
            &registry,
            "hya/hashline",
            vec![read, declared(r#"{"name":"grep"}"#, Some("hya/bare"))],
            vec![Arc::new(Named("read")), Arc::new(Named("grep"))],
        )
        .unwrap();
        let snapshot = registry.snapshot();
        let workdir = std::env::current_dir().unwrap();
        for name in ["read", "inspect", "grep"] {
            assert!(snapshot.resolve(name).unwrap().is_hashline_reader());
        }
        let effects = snapshot
            .resolve("inspect")
            .unwrap()
            .call_effects(&json!({"filePath": "Cargo.toml"}), &workdir);
        assert_eq!(effects.effect_class, EffectClass::ReadOnly);
        assert_eq!(
            effects.read_set,
            [ResourceKey::for_path(&workdir, "Cargo.toml").unwrap()].into()
        );
        register_declared(
            &registry,
            "acme/other",
            vec![declared(r#"{"name":"write"}"#, None)],
            vec![Arc::new(Named("write"))],
        )
        .unwrap();
        assert!(!registry.resolve("write").unwrap().is_hashline_reader());
    }

    #[test]
    fn hashline_grep_only_defaults_an_omitted_path_to_workdir() {
        use serde_json::json;

        let registry = ToolRegistry::default();
        register_declared(
            &registry,
            "hya/hashline",
            vec![declared(
                r#"{"name":"grep","effects":{"effect_class":"read_only"}}"#,
                Some("hya/bare"),
            )],
            vec![Arc::new(Named("grep"))],
        )
        .unwrap();
        let grep = registry.resolve("grep").unwrap();
        let workdir = std::path::Path::new(".");
        for input in [json!({}), json!({"path":"."})] {
            assert_eq!(
                grep.call_effects(&input, workdir).exclusivity,
                Exclusivity::Concurrent
            );
        }
        for path in [Value::Null, json!(0), json!(false), json!([]), json!({})] {
            assert_eq!(
                grep.call_effects(&json!({"path":path}), workdir)
                    .exclusivity,
                Exclusivity::Exclusive
            );
        }
    }

    #[test]
    fn native_wait_has_a_session_barrier_even_with_a_read_only_descriptor() {
        let registry = ToolRegistry::default();
        register_declared(
            &registry,
            "hya/multi-agent",
            vec![declared(
                r#"{"name":"wait","effects":{"effect_class":"read_only"}}"#,
                None,
            )],
            vec![Arc::new(Named("wait"))],
        )
        .unwrap();
        let wait = registry.resolve("wait").unwrap();
        assert_eq!(wait.permission, ToolPermission::ReadOnly);
        let effects = wait.call_effects(&serde_json::json!({}), std::path::Path::new("."));
        assert_eq!(effects.effect_class, EffectClass::SessionControl);
        assert_eq!(effects.exclusivity, Exclusivity::Exclusive);
        assert!(effects.barrier);
    }

    #[test]
    fn native_patch_declares_each_touched_path_and_rejects_malformed_footprints() {
        use serde_json::json;
        use std::path::Path;

        let registry = ToolRegistry::default();
        register_declared(
            &registry,
            "hya/coding-extras",
            vec![declared(r#"{"name":"apply_patch"}"#, None)],
            vec![Arc::new(Named("apply_patch"))],
        )
        .unwrap();
        let patch = registry.resolve("apply_patch").unwrap();
        let workdir = Path::new(".");
        let text = "*** Begin Patch\n*** Add File: first.txt\n+new\n*** Update File: Cargo.toml\n*** Move to: moved.toml\n@@\n-old\n+new\n*** Delete File: remove.txt\n*** End Patch";
        let effects = patch.call_effects(&json!({"patchText":text}), workdir);
        assert_eq!(effects.exclusivity, Exclusivity::Concurrent);
        assert_eq!(effects.read_set.len(), 2);
        assert_eq!(effects.write_set.len(), 4);

        for path in [
            "first.txt",
            "Cargo.toml",
            "moved.toml",
            "remove.txt",
            "unrelated.txt",
        ] {
            for (read, write) in [(true, false), (false, true), (true, true)] {
                let class = if write {
                    EffectClass::WorkspaceWrite
                } else {
                    EffectClass::ReadOnly
                };
                let other = ToolCallEffects::new(class, Exclusivity::Concurrent).with_path(
                    workdir,
                    Some(path),
                    read,
                    write,
                );
                assert_eq!(
                    effects.conflicts_with(&other),
                    path != "unrelated.txt",
                    "{path}"
                );
            }
        }
        for input in [
            json!({}),
            json!({"patchText":text, "patch":text}),
            json!({"patchText": "bad"}),
            json!({"patchText":"*** Begin Patch\n*** Add File: a\nbad\n*** End Patch"}),
            json!({"patchText":"*** Begin Patch\n*** Update File: a\n*** Move to:\n*** End Patch"}),
            json!({"patchText":"*** Begin Patch\n*** Add File: ../bad\n+x\n*** End Patch"}),
            json!({"patchText":"*** Begin Patch\n*** Add File: Cargo.toml/child\n+x\n*** End Patch"}),
        ] {
            assert_eq!(
                patch.call_effects(&input, workdir).exclusivity,
                Exclusivity::Exclusive,
                "{input}"
            );
        }
    }

    #[test]
    fn a_shared_name_needs_exactly_one_override_whatever_the_load_order() {
        for order in [["acme/base", "acme/better"], ["acme/better", "acme/base"]] {
            let registry = ToolRegistry::default();
            for identity in order {
                let overrides = (identity == "acme/better").then_some("acme/base");
                load(&registry, identity, overrides).unwrap();
            }
            assert_eq!(registry.builtin_bundle_origin("wait"), Some("acme/better"));
        }

        let none = ToolRegistry::default();
        load(&none, "acme/base", None).unwrap();
        let error = load(&none, "acme/other", None).unwrap_err();
        assert!(error.contains("exactly one must declare"), "{error}");

        // An `overrides:` naming a third bundle settles nothing, in either order.
        for order in [["acme/base", "acme/better"], ["acme/better", "acme/base"]] {
            let wrong = ToolRegistry::default();
            let overrides = |identity| (identity == "acme/better").then_some("acme/third");
            load(&wrong, order[0], overrides(order[0])).unwrap();
            let error = load(&wrong, order[1], overrides(order[1])).unwrap_err();
            assert!(error.contains("exactly one must declare"), "{error}");
        }

        let both = ToolRegistry::default();
        load(&both, "acme/base", Some("acme/better")).unwrap();
        let error = load(&both, "acme/better", Some("acme/base")).unwrap_err();
        assert!(error.contains("exactly one must declare"), "{error}");
        assert_eq!(both.builtin_bundle_origin("wait"), Some("acme/base"));
    }

    #[test]
    fn an_alias_never_takes_another_bundles_tool_name_whatever_the_load_order() {
        // `acme/base` exports `wait`; `acme/aliased` exports `waiting`, aliased `wait`.
        let load_one = |registry: &ToolRegistry, identity: &str, overrides: Option<&str>| {
            if identity == "acme/base" {
                return load(registry, identity, overrides);
            }
            let aliased = DeclaredTool {
                aliases: vec![("wait".to_owned(), AliasVisibility::Hidden)],
                ..declared(r#"{ "name": "waiting" }"#, overrides)
            };
            register_declared(
                registry,
                identity,
                vec![aliased],
                vec![Arc::new(Named("waiting"))],
            )
        };
        for order in [["acme/base", "acme/aliased"], ["acme/aliased", "acme/base"]] {
            // An `overrides:` naming the other bundle settles a shared tool
            // name, never an alias.
            for overrides in [None, Some(order[0])] {
                let registry = ToolRegistry::default();
                load_one(&registry, order[0], None).unwrap();
                let error = load_one(&registry, order[1], overrides).unwrap_err();
                assert!(error.contains("`wait`"), "{order:?} {overrides:?}: {error}");
                // The refused bundle registered nothing.
                let first = if order[0] == "acme/base" {
                    "wait"
                } else {
                    "waiting"
                };
                assert_eq!(registry.resolve("wait").unwrap().tool.name(), first);
                assert_eq!(registry.builtin_bundle_origin(first), Some(order[0]));
                assert_eq!(registry.schemas().len(), 1, "{order:?}");
            }
        }
    }

    #[test]
    fn a_file_operations_rule_applies_only_while_its_tool_is_registered() {
        let base = || {
            (
                vec![declared(
                    r#"{ "name": "wait", "file_operations_rule": "Use wait" }"#,
                    None,
                )],
                vec![Arc::new(Named("wait")) as Arc<dyn Tool>],
            )
        };
        // The replaced tool's rule goes with it.
        let replaced = ToolRegistry::default();
        let (declared, tools) = base();
        register_declared(&replaced, "acme/base", declared, tools).unwrap();
        load(&replaced, "acme/better", Some("acme/base")).unwrap();
        // A tool that is not kept adds no rule.
        let skipped = ToolRegistry::default();
        load(&skipped, "acme/better", Some("acme/base")).unwrap();
        let (declared, tools) = base();
        register_declared(&skipped, "acme/base", declared, tools).unwrap();
        for registry in [replaced, skipped] {
            assert_eq!(registry.builtin_bundle_origin("wait"), Some("acme/better"));
            assert_eq!(
                registry
                    .snapshot()
                    .file_operations_rule(|tool| tool == "wait"),
                None
            );
        }
    }

    #[test]
    fn descriptor_prompt_protected_and_view_reach_the_registry() {
        let registry = ToolRegistry::default();
        register_declared(
            &registry,
            "acme/files",
            vec![
                declared(
                    r#"{ "name": "peek", "prompt_hint": "peek at a file", "protected": true,
                         "view": { "inject": "always" } }"#,
                    Some("hya/bare"),
                ),
                declared(
                    r#"{ "name": "ls", "file_operations_rule": "Use ls, not the shell" }"#,
                    None,
                ),
            ],
            vec![Arc::new(Named("peek")), Arc::new(Named("ls"))],
        )
        .unwrap();
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.prompt_line("peek"), Some("peek at a file"));
        assert_eq!(snapshot.prompt_line("ls"), None);
        assert!(snapshot.is_protected("peek"));
        assert!(!snapshot.is_protected("ls"));
        assert!(snapshot.view_flags("peek").inject.is_some());
        assert_eq!(
            registry.declared_override("peek").as_deref(),
            Some("hya/bare")
        );
        // A descriptor's rule applies to a round that offers its tool.
        assert_eq!(
            snapshot.file_operations_rule(|tool| tool == "ls"),
            Some("Use ls, not the shell")
        );
        assert_eq!(snapshot.file_operations_rule(|tool| tool == "peek"), None);

        let error = register_declared(
            &ToolRegistry::default(),
            "acme/files",
            vec![declared(r#"{ "name": "peek" }"#, None)],
            vec![Arc::new(Named("peek")), Arc::new(Named("extra"))],
        )
        .unwrap_err();
        assert!(error.contains("declare"), "{error}");
    }

    fn native_bundle(capabilities: &str) -> Result<Bundle, BundleError> {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/provider-demo\n  version: 1.0.0\n  publisher: acme\nruntime:\n  kind: native\n  abi_version: 2\n  crate_dir: native\n  capabilities: [{capabilities}]\n"
        );
        let source = BundleSource::new(
            "provider-demo",
            vec![
                SourceFile::new("bundle.yaml", manifest.into_bytes()),
                SourceFile::new("native/Cargo.toml", b"[package]\nname = \"p\"\n".as_slice()),
            ],
        );
        Ok(prepare_package(source)?.bundles()[0].clone())
    }

    #[test]
    fn rejects_providers_without_declared_capability() -> Result<(), BundleError> {
        let mut regs = NativeRegistrations::new();
        assert_eq!(
            check_declared_providers(&native_bundle("tools")?, &regs),
            Ok(())
        );
        regs.providers.push(ProviderKindEntry {
            protocol: stub_protocol("demo"),
            auth_flow: None,
        });
        assert_eq!(
            check_declared_providers(&native_bundle("tools")?, &regs),
            Err(
                "acme/provider-demo registers providers but does not declare the providers capability"
                    .to_string()
            )
        );
        assert_eq!(
            check_declared_providers(&native_bundle("providers, tools")?, &regs),
            Ok(())
        );
        Ok(())
    }
}
