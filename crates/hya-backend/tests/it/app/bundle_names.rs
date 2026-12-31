//! Which bundle an agent, a skill and a command name mean when several provide it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::support::{ProjectHarness, project, project_harness};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hya_backend::app::bundle_registry::{
    BundleInstallCandidate, BundleRegistry, NamespaceInstallPolicy,
};
use hya_backend::bundle::{BundleSource, SourceFile};
use hya_backend::engine::mount_table::{MountDiagnostic, ScopeTier};
use hya_backend::engine::runtime_registry::{CompiledResourceView, RuntimeSourceSkill};
use hya_backend::engine::{
    BARE_AGENT_ID, CatalogScope, RuntimeCandidate, RuntimeSource, RuntimeSourceId, TurnBinding,
};
use hya_backend::tool::{SkillCatalogEntry, SkillCatalogOrigin};
use sha2::{Digest, Sha256};

fn temp_path(suffix: &str) -> PathBuf {
    let path = crate::common::fixture_path!("hya-bundle-names-{nanos}-{pid}-{id}-{suffix}");
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// The files of `acme/<name>`, whose manifest ends with `rest`.
fn files(name: &str, version: &str, rest: &str) -> Vec<SourceFile> {
    let skill = format!("---\nname: review\ndescription: review of {name}\n---\nBODY of {name}\n");
    let commands = format!(
        "schema_version: 1\ncommands: [{{ name: check, description: listed by {name}, template: check }}]\n"
    );
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, version: {version}, publisher: acme }}\n{rest}"
    );
    vec![
        SourceFile::new("bundle.yaml", manifest),
        SourceFile::new("review.md", skill),
        SourceFile::new("commands.yaml", commands),
    ]
}

fn copy_into_project(root: &Path, name: &str, rest: &str) {
    let dir = root.join(".hya/bundles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for file in files(name, "1.0.0", rest) {
        std::fs::write(dir.join(file.path()), file.bytes()).unwrap();
    }
}

fn write_skill(root: &Path, name: &str) {
    let dir = root.join(".hya/skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let skill = format!("---\nname: {name}\ndescription: {name} on disk\n---\nDISK\n");
    std::fs::write(dir.join("SKILL.md"), skill).unwrap();
}

async fn harness(state: &Path, root: &Path) -> ProjectHarness {
    let (h, _refresh) = project_harness(state, &[root]).await;
    let tools = hya_builtins::tools::standard_registry().snapshot();
    for name in ["grep", "skill"] {
        let tool = tools.resolve(name).unwrap().tool;
        h.runtime.refresh(|c| c.register_tool(tool)).unwrap();
    }
    h
}

async fn registry(state: &Path) -> BundleRegistry {
    BundleRegistry::connect(state.join("registry.db").to_str().unwrap())
        .await
        .unwrap()
}

async fn install(registry: &BundleRegistry, name: &str, version: &str, rest: &str) {
    let source = BundleSource::new(name, files(name, version, rest));
    let prepared = hya_backend::bundle::prepare::prepare_package(source).unwrap();
    let candidate = BundleInstallCandidate {
        source_digest: Sha256::digest(prepared.bytes()).into(),
        prepared_digest: prepared.digest().to_owned(),
        prepared_bytes: prepared.bytes().to_vec(),
    };
    registry
        .install(&[], NamespaceInstallPolicy::DenyConflicts, candidate)
        .await
        .unwrap();
}

/// The bundle that has the name, then every one that lost it to a conflict.
fn contest(binding: &TurnBinding, point: &str) -> Vec<String> {
    let table = binding.mount_table();
    let owner = table.exclusive(point).unwrap().active().unwrap();
    let losers = table.conflicts().find_map(|d| match d {
        MountDiagnostic::MountConflict {
            point: at,
            candidates,
            ..
        } if at == point => Some(candidates[1..].to_vec()),
        _ => None,
    });
    let owner = owner.provider_id.clone();
    std::iter::once(owner)
        .chain(losers.into_iter().flatten())
        .collect()
}

fn view(binding: &TurnBinding, agent: &str) -> Arc<CompiledResourceView> {
    let policy = binding.agent_resource_policy(agent).unwrap();
    binding.compile_agent_resources(&policy).unwrap()
}

const SCOUT: &str = "agents: [{ id: scout, role: main, description: DESC }]\n";

fn scout(description: &str) -> String {
    SCOUT.replace("DESC", description)
}

fn described(binding: &TurnBinding, agent: &str) -> String {
    let agent = binding.resolve_agent(agent).unwrap();
    agent.description.unwrap_or_default().to_owned()
}

#[tokio::test]
async fn an_agent_name_means_the_first_installed_bundle_until_one_replaces_it() {
    let _env = crate::environment::env_read_lock().await;
    let state = temp_path("agents");
    let root = temp_path("agents-root");
    let registry = registry(&state).await;
    let global_scope = CatalogScope::Directory(root.clone());
    let scope = project(&[&root]);
    let point = "hya.agent/scout";

    install(&registry, "zeta", "1.0.0", &scout("zeta")).await;
    let alpha = "agents:\n  - { id: scout, role: main, description: alpha }\n  - { id: lead, role: main, can_spawn: [scout] }\n  - { id: boss, role: main, can_spawn: ['*'] }\n";
    install(&registry, "alpha", "1.0.0", alpha).await;
    let h = harness(&state, &root).await;
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, point), ["acme/zeta", "acme/alpha"]);
    assert_eq!(described(&global, "scout"), "zeta");
    assert_eq!(described(&global, "bundle:acme/alpha/agent/scout"), "alpha");
    let listed = global.agent_catalog().all();
    assert_eq!(listed.iter().filter(|a| a.name == "scout").count(), 1);
    // `alpha` keeps its other agents, and its `lead` means its own `scout`.
    let spawned = |binding: &TurnBinding, by: &str| {
        let agent = binding.resolve_spawn(by, "scout").unwrap();
        (
            agent.stable_id.to_owned(),
            agent.description.unwrap_or_default().to_owned(),
        )
    };
    let own = (
        "bundle:acme/alpha/agent/scout".to_owned(),
        "alpha".to_owned(),
    );
    assert_eq!(spawned(&global, "lead"), own);
    assert_eq!(spawned(&global, "boss"), ("scout".into(), "zeta".into()));

    // Neither an update nor a restart changes the owner.
    install(&registry, "zeta", "2.0.0", &scout("zeta 2")).await;
    assert_eq!(described(&h.bind(&global_scope).await, "scout"), "zeta 2");
    let h = harness(&state, &root).await;
    assert_eq!(described(&h.bind(&global_scope).await, "scout"), "zeta 2");

    // Only the project uses its own agent, with what that agent may do.
    let local = "tool_plane: full\nagents: [{ id: scout, role: main, description: local, resource_view: { deny: [harness:tool/grep] } }]\n";
    copy_into_project(&root, "local", local);
    write_skill(&root, "review");
    let in_project = h.bind(&scope).await;
    let stack = in_project.mount_table().exclusive(point).unwrap();
    assert_eq!(stack.active().unwrap().tier, ScopeTier::Project);
    assert_eq!(described(&in_project, "scout"), "local");
    assert_eq!(spawned(&in_project, "lead"), own);
    assert_eq!(
        spawned(&in_project, "boss"),
        ("scout".into(), "local".into())
    );
    // Only an agent with the full tool plane sees the skills on disk.
    assert!(!view(&in_project, BARE_AGENT_ID).skills().is_empty());
    assert!(view(&in_project, "scout").skills().is_empty());
    assert!(view(&in_project, "scout").resolve_tool("grep").is_none());
    let global = h.bind(&global_scope).await;
    assert_eq!(described(&global, "scout"), "zeta 2");
    assert!(view(&global, "scout").resolve_tool("grep").is_some());

    // Two copied bundles have no install time.
    copy_into_project(&root, "copied", &scout("copied"));
    let in_project = h.bind(&project(&[&root])).await;
    assert_eq!(contest(&in_project, point), ["acme/copied", "acme/local"]);

    // A declared replacement is no conflict. The removal of a bundle frees the name.
    let over = format!("overrides: acme/zeta\n{}", scout("over"));
    install(&registry, "over", "1.0.0", &over).await;
    let global = h.bind(&global_scope).await;
    assert_eq!(described(&global, "scout"), "over");
    registry.uninstall("acme/over").await.unwrap();
    registry.uninstall("acme/zeta").await.unwrap();
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, point), ["acme/alpha"]);
    assert_eq!(spawned(&global, "lead"), ("scout".into(), "alpha".into()));
    install(&registry, "zeta", "2.0.0", &scout("zeta 2")).await;
    assert_eq!(described(&h.bind(&global_scope).await, "scout"), "alpha");

    // A mount without the agent takes no name.
    let hollow = "mounts:\n  exports: [{ point: hya.agent/scout, topology: exclusive, mode: pure, replaces: [acme/alpha] }]\n";
    install(&registry, "hollow", "1.0.0", hollow).await;
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, point), ["acme/alpha", "acme/zeta"]);
    assert_eq!(described(&global, "scout"), "alpha");
}

#[tokio::test]
async fn a_skill_name_means_the_first_installed_bundle_until_one_replaces_it() {
    let _env = crate::environment::env_read_lock().await;
    let state = temp_path("skills");
    let root = temp_path("skills-root");
    let registry = registry(&state).await;
    let global_scope = CatalogScope::Directory(root.clone());
    let point = "hya.skill/review";
    let review = "resources:\n  skills: [{ id: review, path: review.md }]\n";

    install(&registry, "zeta", "1.0.0", review).await;
    install(&registry, "alpha", "1.0.0", review).await;
    // The skills of a bundle with agents are only for these.
    let owner = format!("{review}{}", scout("owner"));
    install(&registry, "owner", "1.0.0", &owner).await;
    let h = harness(&state, &root).await;
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, point), ["acme/zeta", "acme/alpha"]);
    let stack = global.mount_table().exclusive(point).unwrap();
    assert_eq!(stack.stack.len(), 2);
    // Every name of the skills that an agent sees, with the bundle it means.
    let seen = |binding: &TurnBinding, agent: &str| {
        let view = view(binding, agent);
        let mut skills: Vec<_> = view
            .skills()
            .iter()
            .map(|s| format!("{} = {}", s.name, s.description))
            .collect();
        skills.sort();
        skills
    };
    let both = [
        "bundle:acme/alpha/skill/review = review of alpha",
        "bundle:acme/zeta/skill/review = review of zeta",
        "review = review of zeta",
    ];
    assert_eq!(seen(&global, BARE_AGENT_ID), both);
    let own = seen(&global, "scout");
    assert!(
        own.contains(&"review = review of owner".to_owned()),
        "{own:?}"
    );

    let scope = project(&[&root]);
    copy_into_project(&root, "local", review);
    let in_project = h.bind(&scope).await;
    let skills = seen(&in_project, BARE_AGENT_ID);
    assert!(
        skills.contains(&"review = review of local".to_owned()),
        "{skills:?}"
    );
    assert_eq!(seen(&h.bind(&global_scope).await, BARE_AGENT_ID), both);

    let over = format!("overrides: acme/zeta\n{review}");
    install(&registry, "over", "1.0.0", &over).await;
    let skills = seen(&h.bind(&global_scope).await, BARE_AGENT_ID);
    assert!(
        skills.contains(&"review = review of over".to_owned()),
        "{skills:?}"
    );
    for id in ["acme/over", "acme/zeta"] {
        registry.uninstall(id).await.unwrap();
    }
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, point), ["acme/alpha"]);

    // A plugin offers its skills in the same way.
    let entry = SkillCatalogEntry {
        name: "plugged".into(),
        description: "review of a plugin".into(),
        content: "BODY".into(),
        allowed_tools: Vec::new(),
        model: None,
        path: "plugged".into(),
        dir: "".into(),
        origin: SkillCatalogOrigin::Virtual,
        disable_model_invocation: false,
    };
    let id = RuntimeSourceId::plugin("plug");
    let skill = RuntimeSourceSkill::new(
        "plugin:plug/skill/plugged",
        "plugged",
        Vec::new(),
        "digest",
        "BODY",
        entry,
    );
    let plugin = RuntimeSource::new(id, [1; 32], Arc::new(()), Vec::new()).with_skills(vec![skill]);
    let add = |c: &mut RuntimeCandidate| c.upsert_sources(vec![plugin.clone()]);
    h.runtime.refresh(add).unwrap();
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, "hya.skill/plugged"), ["plugin:plug"]);
    let skills = seen(&global, BARE_AGENT_ID);
    let plugged = "plugged = review of a plugin".to_owned();
    assert!(skills.contains(&plugged), "{skills:?}");

    // A skill on disk comes before every bundle.
    write_skill(&root, "review");
    let skills = seen(&h.bind(&global_scope).await, BARE_AGENT_ID);
    assert!(
        skills.contains(&"review = review on disk".to_owned()),
        "{skills:?}"
    );
    assert!(
        skills.contains(&"bundle:acme/alpha/skill/review = review of alpha".to_owned()),
        "{skills:?}"
    );

    // An agent's own skill comes before both, also under an alias.
    registry.uninstall("acme/owner").await.unwrap();
    let aliased = format!(
        "resources:\n  skills: [{{ id: review, path: review.md, aliases: [r] }}]\n{}",
        scout("aliased")
    );
    install(&registry, "aliased", "1.0.0", &aliased).await;
    write_skill(&root, "r");
    h.runtime
        .set_full_plane_grants(["acme/aliased".to_owned()].into());
    let global = h.bind(&global_scope).await;
    let skills = seen(&global, "scout");
    assert!(
        skills.contains(&"review = review of aliased".to_owned()),
        "{skills:?}"
    );
    assert!(!skills.contains(&"r = r on disk".to_owned()), "{skills:?}");
    assert!(seen(&global, BARE_AGENT_ID).contains(&"r = r on disk".to_owned()));
}

#[tokio::test]
async fn a_command_name_means_the_first_installed_bundle_until_one_replaces_it() {
    let _env = crate::environment::env_read_lock().await;
    let state = temp_path("commands");
    let root = temp_path("commands-root");
    let registry = registry(&state).await;
    let global_scope = CatalogScope::Directory(root.clone());
    let point = "hya.command/check";
    let check = "resources:\n  commands: [{ id: check, path: review.md }]\n";
    // The other form of a command, which the manifest does not name.
    let listed =
        "assets: [{ id: commands, path: commands.yaml }, { id: check, path: review.md }]\n";
    let with_agent = format!("{check}agents: [{{ id: other, role: main }}]\n");
    let seen = |binding: &TurnBinding| {
        let commands = binding.bundle_commands().into_iter();
        let mut commands: Vec<_> = commands
            .filter(|c| c.name == "check")
            .map(|c| c.description.unwrap_or_default())
            .collect();
        assert_eq!(commands.len(), 1, "{commands:?}");
        commands.remove(0)
    };

    install(&registry, "zeta", "1.0.0", listed).await;
    install(&registry, "alpha", "1.0.0", &with_agent).await;
    let h = harness(&state, &root).await;
    let global = h.bind(&global_scope).await;
    assert_eq!(contest(&global, point), ["acme/zeta", "acme/alpha"]);
    assert_eq!(seen(&global), "listed by zeta");
    assert!(global.resolve_agent("other").is_some());
    let own: Vec<_> = global.builtin_commands().map(|c| c.name).collect();
    assert_eq!(own, ["help", "model", "clear", "sessions"]);

    copy_into_project(&root, "local", check);
    let in_project = h.bind(&project(&[&root])).await;
    assert_eq!(seen(&in_project), "review of local");

    let over = format!("overrides: acme/zeta\n{listed}");
    install(&registry, "over", "1.0.0", &over).await;
    let global = h.bind(&global_scope).await;
    assert_eq!(seen(&global), "listed by over");
    registry.uninstall("acme/over").await.unwrap();
    registry.uninstall("acme/zeta").await.unwrap();
    assert_eq!(seen(&h.bind(&global_scope).await), "review of alpha");
}
