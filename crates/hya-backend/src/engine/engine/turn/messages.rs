use std::collections::BTreeMap;
use std::path::Path;

use crate::provider::ReasoningEffort;
use crate::tool::{NAMESPACE_SEPARATOR, ToolRegistrySnapshot};
use hya_native_v3_wire::domain::{ModelRef, Projection, Role};

use crate::engine::engine::{AgentSpec, CodeTool};
use crate::engine::hooks::ToolVisibilityOutcome;
use crate::engine::runtime_registry::CompiledResourceView;

pub(super) use crate::core_kernel::kernel::request::AttachmentData;
use crate::core_kernel::kernel::request::compacted_messages;
pub(crate) use crate::core_kernel::kernel::request::map_parts;

/// Blob hashes (with their image type) of the prompt images in the messages
/// a request sends (after the latest compaction).
pub(super) fn attachment_blobs(
    projection: &Projection,
) -> impl Iterator<Item = (String, String)> + '_ {
    compacted_messages(projection)
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| crate::engine::attachments::recorded_attachments(&message.files))
        .map(|attachment| (attachment.blob, attachment.mime))
}

/// The kernel prompt for `workdir` and the `tools` this round offers, then
/// the agent prompt and the recorded initial context.
///
/// The kernel lists its own tools; another tool is listed with the line
/// recorded at its registration in `registry`, or only by its schema.
pub(super) fn system_prompt(
    agent: &AgentSpec,
    workdir: &Path,
    initial_context: Option<&str>,
    tools: &[hya_native_v3_wire::domain::ToolSchema],
    registry: &ToolRegistrySnapshot,
) -> String {
    let offered = |name: &str| tools.iter().any(|schema| schema.name.as_str() == name);
    let lines = tools
        .iter()
        .filter_map(|schema| {
            let name = schema.name.as_str();
            registry
                .prompt_line(name)
                .or_else(|| {
                    (name == crate::core_kernel::kernel::tools::SKILL)
                        .then_some(crate::core_kernel::kernel::tools::SKILL_PROMPT)
                })
                .map(|line| (name, line))
        })
        .collect::<Vec<_>>();
    let file_ops_rule = registry.file_operations_rule(offered);
    let kernel =
        crate::core_kernel::kernel::prompt::compose(workdir, offered, &lines, file_ops_rule);
    [
        Some(kernel.as_str()),
        Some(agent.system_prompt.trim_end()),
        initial_context,
    ]
    .into_iter()
    .flatten()
    .filter(|section| !section.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// Lowercase hex SHA-256 digests of a request's system prompt text and of its
/// JSON-serialized tool schema list.
pub(super) fn prompt_digests(
    system: &str,
    tools: &[hya_native_v3_wire::domain::ToolSchema],
) -> Result<(String, String), crate::core_kernel::CoreError> {
    use sha2::{Digest, Sha256};
    let tools = serde_json::to_vec(tools).map_err(|error| {
        crate::core_kernel::CoreError::Invalid(format!("tool schemas: {error}"))
    })?;
    Ok((
        format!("{:x}", Sha256::digest(system.as_bytes())),
        format!("{:x}", Sha256::digest(tools)),
    ))
}

/// Effort for a cross-model fallback attempt: the candidate's own `#variant`
/// wins; otherwise the effort resolved for the preferred model carries over.
///
/// A `#suffix` is an explicit choice: a valid variant wins, and an invalid one
/// sends no effort rather than silently inheriting the default.
pub(super) fn reasoning_for_model(
    model: &ModelRef,
    fallback: Option<ReasoningEffort>,
) -> Option<ReasoningEffort> {
    match model.as_str().rsplit_once('#') {
        Some((_, variant)) => ReasoningEffort::parse(variant),
        None => fallback,
    }
}

/// Whether a tool (by advertised schema name or canonical tool name) passes
/// the active `tool.visibility` hook outcome.
pub(in crate::engine::engine) fn tool_visible_by_outcome(
    schema_name: &str,
    canonical_name: &str,
    outcome: &ToolVisibilityOutcome,
) -> bool {
    match outcome {
        ToolVisibilityOutcome::Preserve => true,
        ToolVisibilityOutcome::Hide { tools } => !tools
            .iter()
            .any(|hidden| hidden == schema_name || hidden == canonical_name),
        ToolVisibilityOutcome::AllowOnly { tools } => tools
            .iter()
            .any(|allowed| allowed == schema_name || allowed == canonical_name),
    }
}

/// The tools a round offers: the advertised ones `visibility` keeps. Where
/// the Code Mode tool is offered, the tools behind it are not; they are
/// described inside it instead.
pub(super) fn filtered_tool_schemas(
    resources: &CompiledResourceView,
    visibility: &ToolVisibilityOutcome,
    code: Option<&CodeTool>,
    model: &ModelRef,
) -> Vec<hya_native_v3_wire::domain::ToolSchema> {
    let offered = offered_tool_schemas(resources, visibility, model);
    let Some(code) = code_in_effect(&offered, code) else {
        return offered;
    };
    let mut shown = Vec::new();
    let mut declared = Vec::new();
    let mut namespaces = BTreeMap::new();
    for schema in offered {
        let name = schema.name.as_str();
        match resources.resolve_tool(name) {
            Some(resolved) if name != &*code.name && !resolved.tool.ends_turn() => {
                if resolved.is_code_only() {
                    let namespace = name
                        .rsplit_once(NAMESPACE_SEPARATOR)
                        .map_or(name, |(ns, _)| ns);
                    let description = resolved.namespace().and_then(|ns| ns.description.clone());
                    namespaces.insert(namespace.to_owned(), description);
                } else if code.exclusive {
                    declared.push(schema);
                } else {
                    shown.push(schema);
                }
            }
            _ => shown.push(schema),
        }
    }
    if let Some(tool) = shown
        .iter_mut()
        .find(|schema| schema.name.as_str() == &*code.name)
    {
        if code.exclusive {
            tool.description
                .push_str(&declared_tools_section(&declared));
        }
        if !namespaces.is_empty() {
            tool.description.push_str(&namespaces_section(&namespaces));
        }
    }
    shown
}

fn offered_tool_schemas(
    resources: &CompiledResourceView,
    visibility: &ToolVisibilityOutcome,
    model: &ModelRef,
) -> Vec<hya_native_v3_wire::domain::ToolSchema> {
    resources
        .tool_schemas()
        .into_iter()
        .filter(|schema| {
            let name = schema.name.as_str();
            advertise_tool(name, model)
                && resources.resolve_tool(name).is_some_and(|resolved| {
                    tool_visible_by_outcome(name, resolved.tool.name(), visibility)
                })
                && resources.advertises(name)
        })
        .collect()
}

fn code_in_effect<'a>(
    offered: &[hya_native_v3_wire::domain::ToolSchema],
    code: Option<&'a CodeTool>,
) -> Option<&'a CodeTool> {
    code.filter(|code| {
        offered
            .iter()
            .any(|schema| schema.name.as_str() == &*code.name)
    })
}

/// The Code Mode tool a model call of `name` has to go through instead, when
/// `name` is behind it: not in the round's `offered` schemas while the Code
/// Mode tool is, and code-only or every tool is behind it.
pub(super) fn hidden_behind<'a>(
    offered: &[hya_native_v3_wire::domain::ToolSchema],
    code: Option<&'a CodeTool>,
    name: &str,
    code_only: bool,
) -> Option<&'a str> {
    code_in_effect(offered, code)
        .filter(|code| {
            (code.exclusive || code_only)
                && !offered.iter().any(|schema| schema.name.as_str() == name)
        })
        .map(|code| &*code.name)
}

/// Characters of declarations the exclusive tool's description lists (about
/// 3000 tokens); tools past it are named only, for `describeTool()`.
const DECLARATION_BUDGET: usize = 12_000;

/// What the exclusive Code Mode tool's description says about the tools the
/// model is not offered: it is the model's way to learn their names and
/// arguments without a call.
fn declared_tools_section(declared: &[hya_native_v3_wire::domain::ToolSchema]) -> String {
    let mut declarations = String::new();
    let mut undeclared = Vec::new();
    for schema in declared {
        let declaration = crate::tool::declaration::declaration(schema);
        if undeclared.is_empty() && declarations.len() + declaration.len() <= DECLARATION_BUDGET {
            for line in declaration.lines() {
                declarations.push_str("\n  ");
                declarations.push_str(line);
            }
        } else {
            undeclared.push(schema.name.as_str());
        }
    }
    let mut section = format!(
        "\n\nYou are offered no other tool. These tools exist only inside this one, as methods of the `tools` object a script calls:\n\n```ts\ndeclare const tools: {{{declarations}\n}};\n```"
    );
    if !undeclared.is_empty() {
        section.push_str(&format!(
            "\n\nAlso callable, declared by `describeTool(name)`: {}.",
            undeclared.join(", ")
        ));
    }
    section
}

/// The namespaces of the code-only tools, by name and the user's summary:
/// their tools are not declared, so the description stays the same as tools
/// come and go.
fn namespaces_section(namespaces: &BTreeMap<String, Option<String>>) -> String {
    let mut section = String::from(
        "\n\nScripts can also call the tools of these namespaces. Find them with `searchTools(query, { namespace })` or `ALL_TOOLS`, and read one with `describeTool(name)` or a namespace with `describeNamespace(name)`:",
    );
    for (name, description) in namespaces {
        section.push_str(&format!("\n- `{name}`"));
        if let Some(description) = description {
            section.push_str(&format!(": {description}"));
        }
    }
    section
}

/// Whether a canonical builtin belongs in `model`'s model-facing schemas.
///
/// Hashline `write` and `edit` are advertised to every model; `apply_patch`
/// only to a GPT-family model. Its hidden `patch` alias dispatches for all.
pub(crate) fn advertise_tool(name: &str, model: &ModelRef) -> bool {
    name != "apply_patch" || gpt_family(model)
}

/// Whether `model` is a GPT-family model: the last `/` segment of its id,
/// without a `#variant` and lowercased, starts with `gpt` or contains `codex`.
fn gpt_family(model: &ModelRef) -> bool {
    let id = model.as_str();
    let id = id.split_once('#').map_or(id, |(id, _)| id);
    let name = id
        .rsplit_once('/')
        .map_or(id, |(_, name)| name)
        .to_ascii_lowercase();
    name.starts_with("gpt") || name.contains("codex")
}

/// The parts a request sends: those a step cut folded stay in the
/// projection but are represented by the compaction summary.
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn only(name: &str) -> CodeTool {
        CodeTool {
            name: name.into(),
            exclusive: true,
        }
    }

    fn model() -> ModelRef {
        ModelRef::new("test")
    }

    fn bundle_advertise_view(
        fields: &str,
    ) -> Result<std::sync::Arc<CompiledResourceView>, Box<dyn std::error::Error>> {
        agent_view(fields, "selective-agent")
    }

    /// `agent`'s compiled view, next to a bundle agent `selective-agent`
    /// declared with `fields`.
    fn agent_view(
        fields: &str,
        agent: &str,
    ) -> Result<std::sync::Arc<CompiledResourceView>, Box<dyn std::error::Error>> {
        let binding = advertise_binding(fields)?;
        let policy = binding.agent_resource_policy(agent)?;
        Ok(binding.compile_agent_resources(&policy)?)
    }

    /// A binding of the first-party builtins and a bundle agent
    /// `selective-agent` declared with `fields`.
    fn advertise_binding(
        fields: &str,
    ) -> Result<crate::engine::runtime_registry::TurnBinding, Box<dyn std::error::Error>> {
        use crate::bundle::prepare::prepare_package;
        use crate::bundle::{BundleCatalog, BundleSource, SourceFile};
        use crate::engine::{AgentCatalog, RuntimeRegistry};

        let prepared = prepare_package(BundleSource::new(
            "advertise",
            vec![SourceFile::new(
                "bundle.yaml",
                format!(
                    "schema_version: 2\nkind: Bundle\nidentity: {{ id: acme/advertise, version: 1.0.0, publisher: acme }}\nagents:\n  - id: selective-agent\n    role: main\n    can_spawn: [hya-scout]\n    {fields}\n"
                ),
            )],
        ))?;
        let multi_agent = crate::engine::test_support::first_party_catalog("hya/multi-agent");
        let catalog = AgentCatalog::new(std::sync::Arc::new(
            BundleCatalog::from_verified_catalogs(&[
                &prepared,
                multi_agent,
                crate::engine::test_support::first_party_catalog("hya/core-agents"),
            ])?,
        ))?;
        let tools = crate::engine::test_support::stand_in_registry();
        tools.add_file_operations_rule(
            ["ls", "glob", "find"].map(str::to_owned).to_vec(),
            FILE_OPERATIONS_RULE,
        );
        let registry = RuntimeRegistry::new(tools, std::sync::Arc::new(catalog));
        Ok(registry.bind_turn(std::path::Path::new("/tmp/hya-advertise"))?)
    }

    /// The rule a loaded bundle with `ls`, `glob`, and `find` records in
    /// place of the kernel's "use bash for file operations" rule.
    const FILE_OPERATIONS_RULE: &str =
        "Use the file tools, not shell commands, to list, find, and search files";

    /// The system prompt of a round of `agent` on `model`.
    fn round_prompt(agent: &str, model: &str) -> Result<String, Box<dyn std::error::Error>> {
        let model = ModelRef::new(model);
        let binding = advertise_binding("")?;
        let resources = binding.compile_agent_resources(&binding.agent_resource_policy(agent)?)?;
        let mut tools =
            filtered_tool_schemas(&resources, &ToolVisibilityOutcome::Preserve, None, &model);
        tools.extend([
            crate::core_kernel::kernel::tools::rewrite_schema(),
            crate::core_kernel::kernel::tools::todo_schema(),
        ]);
        let spec = AgentSpec {
            name: hya_native_v3_wire::domain::AgentName::new(agent),
            model,
            system_prompt: "AGENT PROMPT".to_string(),
            workdir: "/work".into(),
            reasoning: None,
        };
        Ok(system_prompt(
            &spec,
            Path::new("/work"),
            Some("INITIAL CONTEXT"),
            &tools,
            binding.tools(),
        ))
    }

    #[test]
    fn system_prompt_is_the_kernel_prompt_for_the_offered_tools_then_the_agents()
    -> Result<(), Box<dyn std::error::Error>> {
        let rule = FILE_OPERATIONS_RULE;
        let main = round_prompt("hya-main", "anthropic/claude-opus-5-5")?;
        let kernel_end = main.find("</cwd>").ok_or("kernel prompt")?;
        assert!(main.starts_with("You are a coding assistant running inside hya"));
        assert!(main.ends_with("<cwd>\n/work\n</cwd>\n\nAGENT PROMPT\n\nINITIAL CONTEXT"));
        assert!(main[..kernel_end].contains("- bash: run a shell command\n"));
        assert!(main.contains("- todo: track completion criteria"));
        let grep = "search file contents by literal text or regex";
        assert!(main.contains(&format!("- grep: {grep}\n")));
        assert!(main.contains(&format!("<rules>\n- {rule}\n")));
        assert!(!main.contains("Use bash for shell commands"));
        assert!(!main.contains("- apply_patch:"));

        let gpt = round_prompt("hya-main", "openai/gpt-5.5")?;
        assert!(gpt.contains("- apply_patch: "));

        let scout = round_prompt("hya-scout", "openai/gpt-5.5")?;
        assert!(!scout.contains("- bash:"), "{scout}");
        assert!(!scout.contains("Use bash"), "{scout}");
        assert!(!scout.contains("- apply_patch:"), "{scout}");
        assert!(
            scout.contains("- read: read a text file, directory listing, or image\n"),
            "{scout}"
        );
        assert!(scout.contains(&format!("<rules>\n- {rule}\n")), "{scout}");
        Ok(())
    }

    #[test]
    fn advertise_filtering_aliases_and_validation() -> Result<(), Box<dyn std::error::Error>> {
        // Explicit advertise limits schemas while keeping executable view; the
        // undeniable `report` stays offered.
        let resources = bundle_advertise_view(
            "advertise: [bash]\n    resource_view: { allow: ['harness:tool/bash', 'harness:tool/read'] }",
        )?;
        let mut names: Vec<_> =
            filtered_tool_schemas(&resources, &ToolVisibilityOutcome::Preserve, None, &model())
                .into_iter()
                .map(|s| s.name.to_string())
                .collect();
        names.sort();
        assert_eq!(names, ["bash", "report"]);
        for name in ["bash", "read", "wait", "task", "archive", "report"] {
            assert!(resources.resolve_tool(name).is_some(), "{name}");
        }

        // Public aliases work in advertise; missing/empty advertise offers every tool.
        let aliased = bundle_advertise_view(
            "advertise: [run]\n    resource_view: { allow: ['harness:tool/bash'], aliases: { run: 'harness:tool/bash' } }",
        )?;
        let names: Vec<_> =
            filtered_tool_schemas(&aliased, &ToolVisibilityOutcome::Preserve, None, &model())
                .into_iter()
                .map(|s| s.name.to_string())
                .collect();
        assert_eq!(names, ["report", "run"]);
        for fields in ["", "advertise: []"] {
            let view = bundle_advertise_view(fields)?;
            let expected: BTreeSet<_> = view
                .tool_schemas()
                .into_iter()
                .filter(|s| advertise_tool(s.name.as_str(), &model()))
                .map(|s| s.name.to_string())
                .collect();
            let actual: BTreeSet<_> =
                filtered_tool_schemas(&view, &ToolVisibilityOutcome::Preserve, None, &model())
                    .into_iter()
                    .map(|s| s.name.to_string())
                    .collect();
            assert_eq!(actual, expected);
        }

        // Unknown/excluded advertise entries and reserved kernel tool aliases fail compile.
        for name in ["missing-tool", "write"] {
            let Err(err) = bundle_advertise_view(&format!(
                "advertise: [{name}]\n    resource_view: {{ allow: ['harness:tool/bash'] }}"
            )) else {
                panic!("{name} must fail");
            };
            assert!(
                err.downcast_ref::<crate::bundle::BundleError>()
                    .is_some_and(|e| matches!(
                        e,
                        crate::bundle::BundleError::InvalidManifest { .. }
                    ))
            );
            assert!(err.to_string().contains("selective-agent") && err.to_string().contains(name));
        }
        for reserved in ["rewrite", "todo"] {
            let Err(err) = bundle_advertise_view(&format!(
                "resource_view: {{ allow: ['harness:tool/bash'], aliases: {{ {reserved}: 'harness:tool/bash' }} }}"
            )) else {
                panic!("{reserved} must fail");
            };
            assert!(
                err.to_string()
                    .contains(&format!("`{reserved}` is reserved"))
            );
        }
        Ok(())
    }

    #[test]
    fn exclusive_tool_and_headless_human_tool_filtering() -> Result<(), Box<dyn std::error::Error>>
    {
        let preserve = ToolVisibilityOutcome::Preserve;
        let resources = bundle_advertise_view(
            "resource_view: { allow: ['harness:tool/bash', 'harness:tool/read'] }",
        )?;
        {
            let offered =
                filtered_tool_schemas(&resources, &preserve, Some(&only("bash")), &model());
            let mut names: Vec<_> = offered.iter().map(|s| s.name.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["bash", "report"]);
            let bash = offered
                .iter()
                .find(|s| s.name.as_str() == "bash")
                .ok_or("bash")?;
            let read = resources.resolve_tool("read").ok_or("read")?.tool.schema();
            assert!(
                bash.description.contains("\n  read(args: {")
                    && bash.description.contains(
                        &crate::tool::declaration::signature(&read).replace('\n', "\n  ")
                    )
                    && !bash.description.contains("  bash(args:")
                    && !bash.description.contains("  report(args:")
            );
        }
        assert_eq!(
            hidden_behind(
                &filtered_tool_schemas(&resources, &preserve, Some(&only("bash")), &model()),
                Some(&only("bash")),
                "read",
                false
            ),
            Some("bash")
        );
        assert_eq!(
            hidden_behind(
                &filtered_tool_schemas(&resources, &preserve, Some(&only("bash")), &model()),
                Some(&only("bash")),
                "report",
                false
            ),
            None
        );
        assert_eq!(
            hidden_behind(
                &filtered_tool_schemas(&resources, &preserve, Some(&only("absent")), &model()),
                Some(&only("absent")),
                "read",
                false
            ),
            None
        );

        // Exclusive tool outside offered set changes nothing.
        for fields in [
            "resource_view: { allow: ['harness:tool/read'] }",
            "advertise: [read]\n    resource_view: { allow: ['harness:tool/bash', 'harness:tool/read'] }",
        ] {
            let view = bundle_advertise_view(fields)?;
            assert_eq!(
                filtered_tool_schemas(&view, &preserve, Some(&only("bash")), &model()),
                filtered_tool_schemas(&view, &preserve, None, &model())
            );
        }

        // Headless surface omits human tools (canonical or aliased) from schemas and exclusive docs.
        // Both `ask_user` (`hya/coding-extras`) and `plan_exit` (`hya/plan`) visibility are
        // controlled by `tool.visibility` native hooks (never hardcoded in `hya-engine`).
        for aliases in [
            "",
            ", aliases: { ask: 'harness:tool/ask_user', approve: 'harness:tool/plan_exit' }",
        ] {
            let view = bundle_advertise_view(&format!(
                "resource_view: {{ allow: ['harness:tool/bash', 'harness:tool/ask_user', 'harness:tool/plan_exit']{aliases} }}"
            ))?;
            let human = if aliases.is_empty() {
                ["ask_user", "plan_exit"]
            } else {
                ["ask", "approve"]
            };
            // Without visibility hooks hiding them, neither human tool is hardcoded out.
            let without_hook = filtered_tool_schemas(&view, &preserve, None, &model());
            for name in human {
                assert!(
                    without_hook.iter().any(|t| t.name.as_str() == name),
                    "{name} visibility is owned by the tool.visibility hook, not hardcoded"
                );
            }

            for interactive in [false, true] {
                let visibility = if interactive {
                    ToolVisibilityOutcome::Preserve
                } else {
                    ToolVisibilityOutcome::Hide {
                        tools: vec!["ask_user".to_string(), "plan_exit".to_string()],
                    }
                };
                let offered = filtered_tool_schemas(&view, &visibility, None, &model());
                let exclusive =
                    filtered_tool_schemas(&view, &visibility, Some(&only("bash")), &model());
                let bash = exclusive
                    .iter()
                    .find(|t| t.name.as_str() == "bash")
                    .ok_or("bash")?;
                for name in human {
                    assert_eq!(offered.iter().any(|t| t.name.as_str() == name), interactive);
                    assert_eq!(
                        bash.description.contains(&format!("\n  {name}(args:")),
                        interactive
                    );
                    assert!(view.resolve_tool(name).is_some());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn hidden_tools_past_the_budget_are_named_only() {
        let tool = |name: &str, size: usize| hya_native_v3_wire::domain::ToolSchema {
            name: hya_native_v3_wire::domain::ToolName::new(name),
            description: "x".repeat(size),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
        };
        let section = declared_tools_section(&[
            tool("first", 100),
            tool("large", DECLARATION_BUDGET),
            tool("small", 10),
        ]);
        assert!(section.contains("\n  first(args: Record<string, any>): Promise<any>;"));
        assert!(!section.contains("small(args:"));
        assert!(
            section.ends_with("Also callable, declared by `describeTool(name)`: large, small.")
        );
    }

    #[test]
    fn reasoning_variants_and_gpt_apply_patch_rules() {
        let default = Some(ReasoningEffort::Low);
        assert_eq!(
            reasoning_for_model(&ModelRef::new("fallback#high"), default),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            reasoning_for_model(&ModelRef::new("fallback"), default),
            default
        );
        assert_eq!(
            reasoning_for_model(&ModelRef::new("fallback#unknown"), default),
            None
        );

        let builtins: BTreeSet<_> = crate::engine::test_support::stand_in_registry()
            .schemas()
            .into_iter()
            .map(|s| s.name.to_string())
            .collect();
        // The six standard tools plus the nineteen first-party bundle tools.
        assert_eq!(builtins.len(), 25);
        for (model, gpt) in [
            ("openai/gpt-5.5", true),
            ("x/y/gpt-6.2-sol#high", true),
            ("GPT-4o", true),
            ("openai-codex/codex-mini", true),
            ("anthropic/claude-opus-5-5", false),
            ("gpt/claude-opus-5-5", false),
            ("glm-5.3#gpt", false),
        ] {
            let model = ModelRef::new(model);
            for name in &builtins {
                assert_eq!(
                    advertise_tool(name, &model),
                    name != "apply_patch" || gpt,
                    "{name} {model:?}"
                );
            }
        }
    }
}
