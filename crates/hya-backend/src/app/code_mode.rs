//! Native Code Mode composition and on-demand classifier configuration.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use hya_code_mode::{
    CodeModeConfig, CodeModeTool, JudgeConfig, JudgeConfigResolver, JudgeSource,
    load_legacy_judge_yaml,
};
use hya_tool::Tool;
use secrecy::SecretString;

use crate::app::config::{CodeJudgeConfig, CodeMode, resolve_secret};

/// Directory storing Code Mode traces, saved scripts, and optional legacy config.
#[must_use]
pub(crate) fn config_dir(config_file: &Path) -> PathBuf {
    config_file.with_file_name("code-mode")
}

/// Build the native Code Mode tool using paths relative to the selected config.
#[must_use]
pub(crate) fn build_tool(
    config_file: &Path,
    judge: Option<CodeJudgeConfig>,
    agent_run: bool,
) -> Arc<CodeModeTool> {
    let directory = config_dir(config_file);
    let resolver = ConfigJudgeResolver::new(config_file, judge);
    Arc::new(CodeModeTool::new(CodeModeConfig {
        config_dir: directory,
        agent_run,
        judge: JudgeSource::Resolver(Arc::new(resolver)),
        ..CodeModeConfig::default()
    }))
}

/// Resolve the tool offered by `tools.code.mode`, if Code Mode is enabled.
#[must_use]
pub(crate) fn tool_for_mode(
    mode: CodeMode,
    config_file: &Path,
    judge: Option<CodeJudgeConfig>,
    agent_run: bool,
) -> Option<Arc<dyn Tool>> {
    match mode {
        CodeMode::Normal => None,
        CodeMode::WithTools | CodeMode::Only => Some(build_tool(config_file, judge, agent_run)),
    }
}

struct ConfigJudgeResolver {
    judge: Option<CodeJudgeConfig>,
    legacy_paths: [PathBuf; 2],
}

impl ConfigJudgeResolver {
    fn new(config_file: &Path, judge: Option<CodeJudgeConfig>) -> Self {
        Self {
            judge,
            legacy_paths: [
                config_dir(config_file).join("config.yml"),
                config_file
                    .with_file_name("bundles")
                    .join("hya%2Fcode-mode/config.yml"),
            ],
        }
    }
}

impl JudgeConfigResolver for ConfigJudgeResolver {
    fn resolve(&self) -> Result<Option<JudgeConfig>, String> {
        if let Some(judge) = &self.judge {
            resolve_toml_judge(judge)
                .map(Some)
                .map_err(|error| format!("{error:#}"))
        } else {
            load_legacy_judge_yaml(&self.legacy_paths).map(|loaded| loaded.map(|(_, judge)| judge))
        }
    }
}

fn resolve_toml_judge(judge: &CodeJudgeConfig) -> anyhow::Result<JudgeConfig> {
    let key = if let Some(path) = &judge.api_key_file {
        resolve_secret(&format!("{{file:{path}}}"))
            .context("resolve tools.code.judge.api_key_file")?
    } else {
        let raw = judge
            .api_key
            .as_deref()
            .context("missing tools.code.judge.api_key")?;
        resolve_secret(raw).context("resolve tools.code.judge.api_key")?
    };
    let key = key.trim();
    anyhow::ensure!(
        !key.is_empty(),
        "tools.code.judge resolved to a blank API key"
    );
    Ok(JudgeConfig {
        endpoint: judge
            .endpoint
            .as_deref()
            .unwrap_or(JudgeConfig::DEFAULT_ENDPOINT)
            .into(),
        model: judge
            .model
            .as_deref()
            .unwrap_or(JudgeConfig::DEFAULT_MODEL)
            .into(),
        api_key: SecretString::new(key.into()),
        timeout_ms: judge.timeout_ms.unwrap_or(JudgeConfig::DEFAULT_TIMEOUT_MS),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hya_native_v3_wire::domain::{SessionId, ToolName, ToolSchema};
    use hya_tool::{
        NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, NestedTools,
        PermissionModel, PermissionPlane, PermissionRules, ToolCtx, ToolError,
    };
    use secrecy::ExposeSecret as _;
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    use crate::app::config::EngineSettings;
    use crate::app::test_env::{EnvGuard, StableEnvGuard};

    struct MockNested {
        calls: Mutex<Vec<(String, Value)>>,
        agent_runs: Mutex<Vec<NestedAgentRunRequest>>,
    }

    impl MockNested {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                agent_runs: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn agent_runs(&self) -> Vec<NestedAgentRunRequest> {
            self.agent_runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait]
    impl NestedTools for MockNested {
        fn list(&self) -> Vec<ToolSchema> {
            vec![ToolSchema {
                name: ToolName::new("echo"),
                description: "Echo input back".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "value": { "type": "string" } },
                    "required": ["value"],
                }),
                output_schema: None,
            }]
        }

        async fn call(&self, name: &str, input: Value) -> Result<Value, ToolError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((name.to_string(), input.clone()));
            Ok(json!({ "echoed": input }))
        }

        async fn workspace_state(&self) -> Result<Option<String>, ToolError> {
            Ok(Some("rev-test".into()))
        }

        async fn run_agent(
            &self,
            request: NestedAgentRunRequest,
        ) -> Result<NestedAgentRunOutcome, ToolError> {
            self.agent_runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request);
            Ok(NestedAgentRunOutcome {
                handle: "hysec_child".into(),
                session: "hysec_child".into(),
                status: "done".into(),
                report: "worker finished".into(),
            })
        }
    }

    fn tool_ctx(nested: Arc<MockNested>, workdir: PathBuf) -> ToolCtx {
        let permission = PermissionPlane::new(PermissionRules::new(Vec::new()))
            .0
            .with_invocation_model(PermissionModel::Danger);
        let mut ctx = ToolCtx::new(workdir, permission, CancellationToken::new());
        ctx.nested = NestedToolPlane::new(nested);
        ctx.session = Some(SessionId::new());
        ctx
    }

    #[test]
    fn tool_for_mode_respects_normal_with_tools_and_only() -> anyhow::Result<()> {
        let cfg = Path::new("config.toml");
        assert!(tool_for_mode(CodeMode::Normal, cfg, None, true).is_none());
        for (mode, agent_run) in [(CodeMode::WithTools, false), (CodeMode::Only, true)] {
            let tool = tool_for_mode(mode, cfg, None, agent_run).context("code-mode tool")?;
            let schema = tool.schema();
            assert_eq!(schema.name.as_str(), hya_code_mode::TOOL_NAME);
            assert_eq!(schema.description.contains("agents.run"), agent_run);
        }
        Ok(())
    }

    #[test]
    fn toml_judge_takes_precedence_and_resolves_env_on_demand() -> anyhow::Result<()> {
        let mut env = EnvGuard::new();
        const KEY: &str = "HYA_TEST_CODE_JUDGE_KEY";
        env.remove(KEY);
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("config.toml");
        let legacy = config_dir(&config);
        std::fs::create_dir(&legacy)?;
        std::fs::write(legacy.join("config.yml"), "judge: {api_key: legacy-key}")?;
        std::fs::write(
            &config,
            format!("schema_version = 3\n[tools.code.judge]\napi_key = '{{env:{KEY}}}'\n"),
        )?;
        let settings = EngineSettings::load_at(&config)?;
        let resolver = ConfigJudgeResolver::new(
            &settings.resolved_config_file(),
            settings.code_judge().cloned(),
        );
        let Err(error) = resolver.resolve() else {
            anyhow::bail!("missing key should fail without using legacy YAML");
        };
        assert!(error.contains(KEY), "{error}");
        env.set(KEY, "toml-key");
        let judge = resolver
            .resolve()
            .map_err(anyhow::Error::msg)?
            .context("judge")?;
        assert_eq!(judge.api_key.expose_secret(), "toml-key");
        assert_eq!(judge.endpoint, "https://api.typesafe.ai/v1/systemone");
        assert_eq!(judge.model, "jev-1.14.0");
        assert_eq!(judge.timeout_ms, 20_000);
        Ok(())
    }

    #[test]
    fn toml_judge_reads_rotated_key_files() -> anyhow::Result<()> {
        let _env = StableEnvGuard::new();
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("config.toml");
        let key = directory.path().join("judge-key");
        for (field, value) in [
            ("api_key", format!("{{file:{}}}", key.display())),
            ("api_key_file", key.display().to_string()),
        ] {
            let value = toml::Value::String(value);
            std::fs::write(
                &config,
                format!(
                    "schema_version = 3\n[tools.code.judge]\n{field} = {value}\nendpoint = 'https://judge.example.test'\nmodel = 'custom'\ntimeout_ms = 25\n"
                ),
            )?;
            let settings = EngineSettings::load_at(&config)?;
            let resolver = ConfigJudgeResolver::new(&config, settings.code_judge().cloned());
            for expected in ["initial", "rotated"] {
                std::fs::write(&key, format!(" {expected}\n"))?;
                let judge = resolver
                    .resolve()
                    .map_err(anyhow::Error::msg)?
                    .context("judge")?;
                assert_eq!(judge.api_key.expose_secret(), expected);
                assert_eq!(judge.endpoint, "https://judge.example.test");
                assert_eq!(judge.model, "custom");
                assert_eq!(judge.timeout_ms, 25);
            }
            std::fs::write(&key, " \n")?;
            let Err(error) = resolver.resolve() else {
                anyhow::bail!("blank credential file should fail");
            };
            assert!(error.contains("blank API key"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn legacy_judge_paths_are_read_only_and_log_deprecation() -> anyhow::Result<()> {
        use std::io::Write;

        struct Log(Arc<Mutex<Vec<u8>>>);
        impl Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .write(bytes)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let directory = tempfile::tempdir()?;
        let config = directory.path().join("config.toml");
        let resolver = ConfigJudgeResolver::new(&config, None);
        assert!(resolver.resolve().map_err(anyhow::Error::msg)?.is_none());
        let primary = config_dir(&config).join("config.yml");
        let alternate_dir = directory.path().join("bundles/hya%2Fcode-mode");
        let alternate = alternate_dir.join("config.yml");
        std::fs::create_dir_all(&alternate_dir)?;
        std::fs::create_dir_all(config_dir(&config))?;
        let bundled_yaml = "judge: {api_key: bundle-key}";
        let primary_yaml = "judge: {api_key: primary-key}";
        std::fs::write(&alternate, bundled_yaml)?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::clone(&log);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Log(Arc::clone(&writer)))
            .finish();
        tracing::subscriber::with_default(subscriber, || -> anyhow::Result<()> {
            let judge = resolver
                .resolve()
                .map_err(anyhow::Error::msg)?
                .context("legacy judge")?;
            assert_eq!(judge.api_key.expose_secret(), "bundle-key");
            std::fs::write(&primary, primary_yaml)?;
            let judge = resolver
                .resolve()
                .map_err(anyhow::Error::msg)?
                .context("legacy judge")?;
            assert_eq!(judge.api_key.expose_secret(), "primary-key");
            Ok(())
        })?;
        let captured = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let warning = std::str::from_utf8(&captured)?;
        assert_eq!(warning.matches("config.yml is deprecated").count(), 2);
        assert!(warning.contains("[tools.code.judge]"), "{warning}");
        assert!(!warning.contains("bundle-key") && !warning.contains("primary-key"));
        assert_eq!(std::fs::read_to_string(primary)?, primary_yaml);
        assert_eq!(std::fs::read_to_string(alternate)?, bundled_yaml);
        assert!(!config.exists());
        Ok(())
    }

    #[tokio::test]
    async fn code_mode_runtime_executes_with_and_without_agent_run() -> anyhow::Result<()> {
        let _env = StableEnvGuard::new();
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let cfg = root.join("config.toml");
        let tool_bare = build_tool(&cfg, None, false);
        assert!(
            !tool_bare.schema().description.contains("agents.run"),
            "bare code-mode description must omit agents.run"
        );
        let nested_bare = Arc::new(MockNested::new());
        let ctx_bare = tool_ctx(Arc::clone(&nested_bare), root.to_owned());
        let ok_bare = tool_bare
            .execute(
                &ctx_bare,
                json!({
                    "script": "const r = await tools.echo({ value: 'bare' }); return { r, agent: typeof agent, agents: typeof agents };"
                }),
            )
            .await?;
        let out_bare = ok_bare
            .as_str()
            .context("bare script output must be text")?;
        assert!(out_bare.contains("\"value\":\"bare\""), "{out_bare}");
        assert!(out_bare.contains("\"agent\":\"undefined\""), "{out_bare}");
        assert!(out_bare.contains("\"agents\":\"undefined\""), "{out_bare}");

        let Err(blocked_bare) = tool_bare
            .execute(
                &ctx_bare,
                json!({
                    "script": "return await agent({ agent: 'hya-bare', prompt: 'blocked' });"
                }),
            )
            .await
        else {
            anyhow::bail!("blocked agent() should fail the pre-run check");
        };
        let blocked_out = blocked_bare.to_string();
        assert!(
            blocked_out.contains("child agent execution is not enabled"),
            "{blocked_out}"
        );
        assert!(
            nested_bare.agent_runs().is_empty(),
            "blocked agent() must not invoke agent.run"
        );
        assert_eq!(
            nested_bare.calls().len(),
            1,
            "blocked agent() must not invoke any additional nested tool"
        );
        let tool_full = build_tool(&cfg, None, true);
        assert!(
            tool_full.schema().description.contains("agents.run"),
            "full code-mode description must advertise agents.run"
        );
        let nested_full = Arc::new(MockNested::new());
        let ctx_full = tool_ctx(Arc::clone(&nested_full), root.to_owned());
        let ok_full = tool_full
            .execute(
                &ctx_full,
                json!({
                    "script": "const t = await tools.echo({ value: 'full' }); const a = await agent({ agent: 'hya-bare', prompt: 'go' }); return { t, status: a.status, report: a.report };"
                }),
            )
            .await?;
        let out_full = ok_full
            .as_str()
            .context("full script output must be text")?;
        assert!(out_full.contains("\"value\":\"full\""), "{out_full}");
        assert!(
            out_full.contains("\"report\":\"worker finished\""),
            "{out_full}"
        );
        let runs = nested_full.agent_runs();
        assert_eq!(runs.len(), 1, "enabled agent() must invoke agent.run");
        assert_eq!(runs[0].agent, "hya-bare");
        assert_eq!(runs[0].prompt, "go");
        assert!(
            nested_full.calls().iter().all(|(name, _)| name == "echo"),
            "agent() must not call bundle-private tools"
        );
        assert!(config_dir(&cfg).join("traces").is_dir());
        Ok(())
    }
}
