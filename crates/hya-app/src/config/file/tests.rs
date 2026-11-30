#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::config::{parse, resolve};
use crate::test_env::{EnvGuard, StableEnvGuard};
use hya_bundle::{BuiltinBundleProfile, BuiltinBundleSelection};
use hya_tool::Invocation;

#[test]
fn permission_catalog_scopes_and_v1_rejection() {
    let _env = StableEnvGuard::new();
    let file = parse_config(
        "schema_version = 3\n\n[permission]\nmodel = \"default\"\nrules = [{ target = \"tool\", selector = \"^(read|grep)$\", permission = \"allow\" }, { target = \"mcp\", selector = \"^mcp__github__\", permission = \"ask\" }, { target = \"command\", selector = \"^git (status|diff)\", permission = \"deny\" }]\n\n[catalog_scopes]\nmax = 4\nidle_ttl_secs = 90\n",
    )
    .unwrap();
    let policy = resolve_permission(&file).unwrap();
    assert_eq!(
        policy.evaluate(&Invocation::tool("read", Mode::Ask)).mode,
        Mode::Allow
    );
    assert_eq!(
        policy.evaluate(&Invocation::mcp("mcp__github__issue")).mode,
        Mode::Ask
    );
    assert_eq!(
        policy
            .evaluate(&Invocation::command("bash", "git status"))
            .mode,
        Mode::Deny
    );
    assert!(resolve_permission(&parse_config("schema_version = 3\n").unwrap()).is_ok());
    assert!(
        resolve_permission(
            &parse_config(
                "schema_version = 3\n\n[permission]\nrules = [{ target = \"tool\", selector = \"(\", permission = \"allow\" }]\n"
            )
            .unwrap()
        )
        .is_err()
    );
    assert!(parse_config("schema_version = 3\n\n[permission]\nmodel = \"unknown\"\n").is_err());
    assert!(
        parse_config(
            "schema_version = 3\n\n[permission]\nrules = [{ target = \"unknown\", selector = \"x\", permission = \"allow\" }]\n"
        )
        .is_err()
    );

    let cache = resolve_catalog_scope_cache(file.catalog_scopes.as_ref());
    assert_eq!(
        (cache.max_scopes, cache.idle_ttl),
        (4, std::time::Duration::from_secs(90))
    );
    assert_eq!(
        resolve_catalog_scope_cache(None),
        hya_engine::CatalogScopeCacheConfig::default()
    );

    for bad_cfg in ["default_model = 'hya/offline'\n", "schema_version = 2\n"] {
        let err = parse_config(bad_cfg).expect_err("legacy schema must be rejected");
        assert!(err.to_string().contains("hya-migration"), "{err:#}");
    }
    for bad_cfg in [
        "schema_version = 3\nlsp = false\n",
        "schema_version = 3\n[tools.websearch]\nenabled = false\n",
        "schema_version = 3\n[bundles.bultin]\nprofile = 'bare'\n",
        "schema_version = 3\n[bundles.'acme/..']\n",
    ] {
        assert!(parse_config(bad_cfg).is_err(), "{bad_cfg}");
    }
}

#[test]
fn per_bundle_configs_and_builtin_profile_resolve_cleanly_with_env_overrides() {
    let mut env = EnvGuard::new();
    let dir =
        std::env::temp_dir().join(format!("hya-cfg-v2-bundle-{}", hya_proto::SessionId::new()));
    let cfg_path = dir.join("hya/config.toml");
    std::fs::create_dir_all(dir.join("hya")).unwrap();
    std::fs::write(
        &cfg_path,
        "schema_version = 3\n\n[context]\ntoken_accounting = \"estimate\"\n\n[bundles.builtin]\nprofile = \"bare\"\nenable = [\"hya/coding-extras\", \"hya/network\", \"hya/compaction\", \"hya/goal-loop\", \"hya/multi-agent\"]\ndisable = [\"hya/agent-channels\"]\n",
    )
    .unwrap();

    let write_bundle_cfg = |id: &str, body: &str| {
        let loc = crate::bundle_config::bundle_config_location(
            &cfg_path,
            id,
            crate::bundle_config::BundleConfigScope::User,
        )
        .unwrap();
        std::fs::create_dir_all(loc.dir()).unwrap();
        std::fs::write(loc.file(), body).unwrap();
    };
    write_bundle_cfg("hya/coding-extras", "lsp = false\n");
    write_bundle_cfg("hya/compaction", "[compaction]\nkeep_recent = 12\n");
    write_bundle_cfg(
        "hya/network",
        "[webfetch]\nenabled = false\n\n[websearch]\nprovider = \"parallel\"\nendpoint = \"https://search.example/mcp\"\nkey = \"secret\"\nenabled = false\n",
    );

    let file = parse_config(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(file.bundles.builtin.profile, BuiltinBundleProfile::Bare);
    assert!(file.bundles.builtin.is_enabled("hya/coding-extras"));
    assert!(file.bundles.builtin.is_enabled("hya/network"));
    assert!(!file.bundles.builtin.is_enabled("hya/agent-channels"));

    let settings = EngineSettings {
        file,
        config_file: Some(cfg_path.clone()),
    };
    let net_json = settings.bundle_config_json("hya/network");
    assert_eq!(net_json["webfetch"]["enabled"], false);
    assert_eq!(net_json["websearch"]["provider"], "parallel");
    assert_eq!(
        net_json["websearch"]["endpoint"],
        "https://search.example/mcp"
    );
    assert_eq!(net_json["websearch"]["enabled"], false);

    assert_eq!(settings.token_accounting(), TokenAccountingMode::Estimate);
    assert_eq!(resolve_token_accounting(None), TokenAccountingMode::Auto);

    env.set("HYA_TOKEN_ACCOUNTING", "provider");
    assert_eq!(settings.token_accounting(), TokenAccountingMode::Provider);
    env.set("HYA_TOKEN_ACCOUNTING", "banana");
    assert_eq!(settings.token_accounting(), TokenAccountingMode::Estimate);

    assert!(
        parse_config("schema_version = 3\n\n[context]\ntoken_accounting = \"banana\"\n").is_err()
    );

    // Bare without hya/network disables the network bundle cleanly.
    let bare_settings = EngineSettings {
        file: FileConfig {
            bundles: BundlesConfig {
                builtin: BuiltinBundleSelection::bare(),
                ..BundlesConfig::default()
            },
            ..FileConfig::default()
        },
        config_file: Some(cfg_path.clone()),
    };
    assert!(!bare_settings.builtin_bundles().is_enabled("hya/network"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tools_categories_and_plugins_sections_parse_and_validate() {
    let _env = StableEnvGuard::new();
    for (text, expected) in [
        ("normal", CodeMode::Normal),
        ("with_tools", CodeMode::WithTools),
        ("only", CodeMode::Only),
    ] {
        let f = parse_config(&format!(
            "schema_version = 3\n\n[tools.code]\nmode = \"{text}\"\n"
        ))
        .unwrap();
        assert_eq!(f.tools.unwrap().code.mode, expected);
    }
    assert!(parse_config("schema_version = 3\n\n[tools.code]\nmode = \"always\"\n").is_err());
    assert!(
        EngineSettings {
            file: parse_config("schema_version = 3\n").unwrap(),
            config_file: None,
        }
        .builtin_bundles()
        .is_enabled("hya/network")
    );

    let f = parse_config(
        "schema_version = 3\n\n[categories]\ndeep = [\"primary/opus\", \"backup/sonnet\"]\nempty = []\n\n[plugins.memory]\ncommand = [\"python3\", \"memory.py\"]\ntimeout_ms = 500\n\n[plugins.memory.env]\nTOKEN = \"literal\"\n\n[plugins.off]\nenabled = false\ncommand = [\"nope\"]\n\n[plugins.ext]\nkind = \"bun\"\n\n[plugins.cc]\nkind = \"claude\"\nplugin_dir = \"/plugins/cc-demo\"\n",
    )
    .unwrap();

    let cats = resolve_categories(&f).unwrap();
    assert_eq!(cats.resolve("deep").unwrap().model.as_str(), "primary/opus");
    assert!(cats.resolve("empty").is_none());

    assert_eq!(f.plugins.len(), 4);
    assert_eq!(f.plugins["off"].enabled, Some(false));
    assert_eq!(
        f.plugins["ext"].kind,
        hya_plugin::messages::PluginKindWire::Bun
    );
    assert_eq!(
        f.plugins["cc"].plugin_dir,
        Some(std::path::PathBuf::from("/plugins/cc-demo"))
    );
}

#[tokio::test]
async fn mcp_validation_disabled_secret_skip_and_remote_retention() {
    let mut env = EnvGuard::new();
    let file = parse_config(
        "schema_version = 3\n\n[mcp.echo]\ncommand = [\"python3\", \"echo.py\"]\ntimeout_ms = 250\n\n[mcp.echo.env]\nTOKEN = \"literal\"\n\n[mcp.remote]\nurl = \"https://example.com/mcp\"\ntransport = \"sse\"\nenabled = false\n",
    )
    .unwrap();
    let mcp = resolve_mcp(&file).unwrap();
    assert_eq!(mcp.len(), 2);
    assert_eq!(mcp["remote"].enabled, Some(false));
    assert!(
        resolve_mcp(
            &parse_config("schema_version = 3\n\n[mcp.bad__key]\ncommand = [\"echo\"]\n").unwrap()
        )
        .is_err()
    );
    assert!(
        resolve_mcp(
            &parse_config("schema_version = 3\n\n[mcp.\"has.dot\"]\ncommand = [\"echo\"]\n")
                .unwrap()
        )
        .is_err()
    );
    assert!(
        resolve_mcp(
            &parse_config("schema_version = 3\n\n[mcp.good-key_1]\ncommand = [\"echo\"]\n")
                .unwrap()
        )
        .is_ok()
    );

    let root =
        std::env::temp_dir().join(format!("hya-disabled-mcp-{}", hya_proto::SessionId::new()));
    std::fs::create_dir_all(root.join("hya")).unwrap();
    std::fs::write(
        root.join("hya/config.toml"),
        "schema_version = 3\n\n[mcp.disabled]\ncommand = [\"missing\"]\nenabled = false\n\n[mcp.disabled.env]\nTOKEN = \"{env:HYA_DEFINITELY_UNSET_TEST}\"\n",
    )
    .unwrap();
    env.set("HYA_HOME", "");
    env.set("XDG_CONFIG_HOME", root.to_str().unwrap());
    let kinds = std::sync::Arc::new(hya_provider::ProviderKinds::core());
    let loaded = resolve(parse().unwrap().unwrap(), &kinds).await.unwrap();
    assert_eq!(loaded.mcp["disabled"].enabled, Some(false));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ensure_config_file_at_creates_parent_dir_and_is_idempotent() {
    let _env = StableEnvGuard::new();
    let dir = std::env::temp_dir().join(format!("hya-config-first-run-{}", std::process::id()));
    let path = dir.join("nested/hya/config.toml");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ensure_config_file_at(&path).unwrap());
    assert!(parse_config(&std::fs::read_to_string(&path).unwrap()).is_ok());
    assert!(!ensure_config_file_at(&path).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_read_and_creation_use_the_same_root() -> anyhow::Result<()> {
    let mut env = EnvGuard::new();
    let root =
        std::env::temp_dir().join(format!("hya-config-root-{}", hya_proto::SessionId::new()));
    let home = root.join("home");
    let home_config = home.join(".config/hya/config.toml");
    ensure_config_file_at(&home_config)?;
    env.set("HOME", &home);
    env.set("HYA_HOME", "");
    env.set("XDG_CONFIG_HOME", "");
    assert_eq!(config_path().as_deref(), Some(home_config.as_path()));

    let xdg = root.join("xdg");
    let xdg_config = xdg.join("hya/config.toml");
    env.set("XDG_CONFIG_HOME", &xdg);
    assert_eq!(config_path(), None);
    assert_eq!(active_config_path(), xdg_config);
    ensure_config_file_at(&xdg_config)?;
    assert_eq!(config_path().as_deref(), Some(xdg_config.as_path()));

    let isolated = root.join("isolated");
    let isolated_config = isolated.join("config/config.toml");
    env.set("HYA_HOME", &isolated);
    assert_eq!(config_path(), None);
    assert_eq!(expected_config_path(), isolated_config);
    assert_eq!(
        ensure_config_file()?.map(|created| created.path),
        Some(isolated_config.clone())
    );
    assert_eq!(config_path(), Some(isolated_config));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn roles_expand_ordered_aliases_and_override_categories() -> anyhow::Result<()> {
    let settings = EngineSettings {
        file: parse_config(
            r#"
schema_version = 3
[categories]
fast = ["old/route"]
legacy = ["c/m3"]
[roles]
fast = "a/m1#high"
deep = ["@fast", "b/m2", "@legacy"]
[agents.build]
model = "@deep"
"#,
        )?,
        config_file: None,
    };
    let registry = settings.categories()?;
    let role = registry.resolve("deep").expect("configured role");
    assert_eq!(
        role.fallback_chain
            .iter()
            .map(hya_proto::ModelRef::as_str)
            .collect::<Vec<_>>(),
        ["a/m1#high", "b/m2", "c/m3"],
    );
    let (models, _) = settings.agents(&registry, |model| model.as_str() == "b/m2")?;
    assert_eq!(models.builtin["build"].as_str(), "b/m2");

    for entries in [
        "a = '@b'\nb = '@a'",
        "a = '@missing'",
        "a = '@b'\nb = '@c'\nc = '@d'\nd = '@e'\ne = '@f'\nf = '@g'\ng = '@h'\nh = '@i'\ni = 'p/m'",
    ] {
        assert!(parse_config(&format!("schema_version = 3\n[roles]\n{entries}")).is_err());
    }
    Ok(())
}

#[test]
fn legacy_config_blocks_default_bootstrap_but_explicit_path_takes_precedence() -> anyhow::Result<()>
{
    let mut env = EnvGuard::new();
    let root = std::env::temp_dir().join(format!("hya-legacy-{}", hya_proto::SessionId::new()));
    env.set("HYA_HOME", &root);
    env.remove("HYA_CONFIG");
    let base = root.join("config");
    std::fs::create_dir_all(&base)?;
    let legacy = base.join("config.yaml");
    std::fs::write(&legacy, "schema_version: 2\n")?;
    let err = ensure_config_file().expect_err("legacy config should block creation");
    let message = format!("{err:#}");
    assert!(message.contains(&legacy.display().to_string()));
    assert!(message.contains("hya-migration run"));
    assert!(parse().is_err());
    assert!(!base.join("config.toml").exists());

    let custom = root.join("override.toml");
    env.set("HYA_CONFIG", &custom);
    assert_eq!(
        ensure_config_file()?.map(|created| created.path),
        Some(custom)
    );
    assert!(parse()?.is_some());
    std::fs::remove_dir_all(root)?;
    Ok(())
}
