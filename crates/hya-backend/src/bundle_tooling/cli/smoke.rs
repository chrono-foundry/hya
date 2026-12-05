//! `hya bundle verify --protocol-smoke`: the JSON-RPC 2.0 handshake of a
//! process bundle in an isolated copy.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::bundle::{Bundle, PreparedCatalog, PreparedProcessKind, SourceFile};
use anyhow::Context as _;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

/// Black-box JSON-RPC 2.0 protocol smoke check for process-backed bundles:
/// materializes the bundle in an isolated temporary directory, spawns its
/// configured process, sends `initialize`, verifies returned tools/hooks/apis
/// match the manifest declarations, sends `shutdown`, and confirms clean exit.
pub(super) async fn run_protocol_smoke(
    prepared: &PreparedCatalog,
    bundle: &Bundle,
    source_dir: Option<&Path>,
    packaged_files: Option<&[SourceFile]>,
) -> anyhow::Result<String> {
    let bundle_id = &bundle.identity().id;
    let Some(process) = prepared.bundle_process(bundle_id) else {
        return Ok("skipped (no process runtime)".to_string());
    };

    let temp = tempfile::tempdir().context("create temp directory for protocol smoke")?;
    let root = temp.path().join("bundle");
    let config_dir = temp.path().join("config");
    let config_file = config_dir.join("config.yml");
    fs::create_dir_all(&root).context("create smoke bundle root")?;
    fs::create_dir_all(&config_dir).context("create smoke config dir")?;
    fs::write(&config_file, b"").context("write smoke config file")?;

    materialize_for_smoke(&root, bundle, source_dir, packaged_files)?;

    let mut command = expand_smoke_argv(&process.command, &root, &config_file, &config_dir);
    match process.kind {
        PreparedProcessKind::Bun => {
            if command.first().is_some_and(|program| program == "bun")
                && let Some(bun) = crate::app::plugins::find_bun()
            {
                command[0] = bun.to_string_lossy().into_owned();
            }
        }
        PreparedProcessKind::Claude => {
            let bun = crate::app::plugins::find_bun()
                .context("protocol smoke for Claude bundle requires Bun")?;
            let mut runner = vec![
                bun.to_string_lossy().into_owned(),
                "run".to_string(),
                crate::app::plugins::claude_adapter_dir()
                    .join("src/main.ts")
                    .to_string_lossy()
                    .into_owned(),
                "--plugin-id".to_string(),
                bundle.namespace().to_string(),
            ];
            runner.append(&mut command);
            command = runner;
        }
        PreparedProcessKind::Rust => {}
    }

    let (program, args) = command
        .split_first()
        .context("protocol smoke: process command is empty")?;
    let mut env = BTreeMap::new();
    env.insert(
        "HYA_BUNDLE_ROOT".to_string(),
        root.to_string_lossy().into_owned(),
    );
    env.insert(
        "CLAUDE_PLUGIN_ROOT".to_string(),
        root.to_string_lossy().into_owned(),
    );
    env.insert(
        "HYA_BUNDLE_CONFIG_FILE".to_string(),
        config_file.to_string_lossy().into_owned(),
    );
    env.insert(
        "HYA_BUNDLE_CONFIG_DIR".to_string(),
        config_dir.to_string_lossy().into_owned(),
    );
    if let Ok(path) = std::env::var("PATH") {
        env.insert("PATH".to_string(), path);
    }
    if let Ok(home) = std::env::var("HOME") {
        env.insert("HOME".to_string(), home);
    }

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(&root)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("protocol smoke: spawn `{}`", command.join(" ")))?;

    let mut stdin = child
        .stdin
        .take()
        .context("protocol smoke: child stdin missing")?;
    let stdout = child
        .stdout
        .take()
        .context("protocol smoke: child stdout missing")?;
    let mut stderr = child
        .stderr
        .take()
        .context("protocol smoke: child stderr missing")?;

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        if buf.len() > 8192 {
            buf.drain(..buf.len() - 8192);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut reader = BufReader::new(stdout);
    let init_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocol_version": 1,
            "host": {
                "name": "hya",
                "version": crate::version::VERSION,
            }
        }
    });
    let mut init_line = serde_json::to_string(&init_request)?;
    init_line.push('\n');
    stdin
        .write_all(init_line.as_bytes())
        .await
        .context("protocol smoke: write initialize request")?;
    stdin
        .flush()
        .await
        .context("protocol smoke: flush initialize request")?;

    let mut reply_line = String::new();
    let read_result =
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply_line))
            .await
            .map_err(|_| {
                anyhow::anyhow!("protocol smoke: timed out waiting for initialize response")
            })?
            .context("protocol smoke: read initialize response")?;
    if read_result == 0 {
        let _ = child.start_kill();
        let _ = child.wait().await;
        let stderr_text = stderr_task.await.unwrap_or_default();
        anyhow::bail!(
            "protocol smoke: process exited before answering initialize\nstderr: {}",
            stderr_text.trim()
        );
    }

    let reply: serde_json::Value = serde_json::from_str(reply_line.trim()).with_context(|| {
        format!(
            "protocol smoke: initialize response is not valid JSON: {:?}",
            reply_line.trim()
        )
    })?;
    if reply.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0")
        || reply.get("id").and_then(serde_json::Value::as_u64) != Some(1)
    {
        anyhow::bail!("protocol smoke: invalid JSON-RPC 2.0 initialize envelope: {reply}");
    }
    if let Some(error) = reply.get("error") {
        anyhow::bail!("protocol smoke: initialize returned error: {error}");
    }
    let result = reply
        .get("result")
        .and_then(serde_json::Value::as_object)
        .context("protocol smoke: initialize response missing `result` object")?;
    if result
        .get("protocol_version")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        anyhow::bail!(
            "protocol smoke: expected protocol_version 1, got {:?}",
            result.get("protocol_version")
        );
    }
    let plugin_id = result
        .get("plugin")
        .and_then(|p| p.get("id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    anyhow::ensure!(
        !plugin_id.trim().is_empty(),
        "protocol smoke: initialize result missing non-empty `plugin.id`"
    );

    let mut actual_tools = BTreeSet::new();
    if let Some(tools) = result.get("tools").and_then(serde_json::Value::as_array) {
        for tool in tools {
            let name = tool
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
                .context("protocol smoke: tool entry missing non-empty `name`")?;
            let schema_type = tool
                .get("inputSchema")
                .and_then(|schema| schema.get("type"))
                .and_then(serde_json::Value::as_str);
            anyhow::ensure!(
                schema_type == Some("object"),
                "protocol smoke: tool `{name}` inputSchema.type must be `object`"
            );
            actual_tools.insert(name.to_string());
        }
    }
    let actual_hooks: BTreeSet<String> = result
        .get("hooks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|hook| hook.get("name").and_then(serde_json::Value::as_str))
        .map(String::from)
        .collect();
    let actual_apis: BTreeSet<String> = result
        .get("apis")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|api| api.get("name").and_then(serde_json::Value::as_str))
        .map(String::from)
        .collect();

    let declared_tools: BTreeSet<String> = bundle
        .tools()
        .iter()
        .map(|tool| tool.local_id.clone())
        .collect();
    let declared_hooks: BTreeSet<String> = bundle
        .hooks()
        .iter()
        .map(|hook| hook.local_id.clone())
        .collect();
    let declared_apis: BTreeSet<String> = prepared
        .bundle_apis(bundle_id)
        .iter()
        .map(|api| api.id.clone())
        .collect();

    anyhow::ensure!(
        declared_tools == actual_tools,
        "protocol smoke: tools mismatch (manifest={declared_tools:?}, runtime={actual_tools:?})"
    );
    anyhow::ensure!(
        declared_hooks == actual_hooks,
        "protocol smoke: hooks mismatch (manifest={declared_hooks:?}, runtime={actual_hooks:?})"
    );
    anyhow::ensure!(
        declared_apis == actual_apis,
        "protocol smoke: apis mismatch (manifest={declared_apis:?}, runtime={actual_apis:?})"
    );

    // Send graceful shutdown and verify clean exit.
    let shutdown_request = "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"shutdown\",\"params\":{}}\n";
    let _ = stdin.write_all(shutdown_request.as_bytes()).await;
    let _ = stdin.flush().await;
    let mut shutdown_line = String::new();
    let _ =
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut shutdown_line)).await;
    drop(stdin);

    let status = match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            anyhow::bail!("protocol smoke: wait for child exit failed: {error}");
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            anyhow::bail!("protocol smoke: process did not exit within 2s after shutdown");
        }
    };
    let stderr_text = stderr_task.await.unwrap_or_default();
    anyhow::ensure!(
        status.success(),
        "protocol smoke: process exited with non-zero status {status}\nstderr: {}",
        stderr_text.trim()
    );

    Ok(format!(
        "passed (tools={} hooks={} apis={})",
        declared_tools.len(),
        declared_hooks.len(),
        declared_apis.len()
    ))
}

fn materialize_for_smoke(
    root: &Path,
    bundle: &Bundle,
    source_dir: Option<&Path>,
    packaged_files: Option<&[SourceFile]>,
) -> anyhow::Result<()> {
    let executable_paths: BTreeSet<&str> = bundle
        .extensions()
        .iter()
        .filter(|res| res.binary_base64.is_some() && !res.stable_id.contains("/library/"))
        .map(|res| res.source_path.as_str())
        .collect();
    if let Some(files) = packaged_files {
        for file in files {
            let target = root.join(file.path());
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, file.bytes())?;
            if executable_paths.contains(file.path()) {
                fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
            }
        }
        return Ok(());
    }
    if let Some(dir) = source_dir {
        for name in ["bundle.yaml", "bundle.hya.md"] {
            let src = dir.join(name);
            if src.is_file() {
                fs::write(root.join(name), fs::read(&src)?)?;
            }
        }
    }
    for resource in bundle
        .tools()
        .iter()
        .chain(bundle.skills())
        .chain(bundle.commands())
        .chain(bundle.mcp())
        .chain(bundle.hooks())
        .chain(bundle.extensions())
    {
        let target = root.join(&resource.source_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = resource
            .source_bytes()
            .context("decode prepared resource bytes")?;
        fs::write(&target, bytes)?;
        if executable_paths.contains(resource.source_path.as_str()) {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn expand_smoke_argv(
    command: &[String],
    root: &Path,
    config_file: &Path,
    config_dir: &Path,
) -> Vec<String> {
    let root_str = root.to_string_lossy();
    let cfg_file_str = config_file.to_string_lossy();
    let cfg_dir_str = config_dir.to_string_lossy();
    command
        .iter()
        .map(|arg| {
            let expanded = arg
                .replace("${BUNDLE_ROOT}", &root_str)
                .replace("${CLAUDE_PLUGIN_ROOT}", &root_str)
                .replace("${BUNDLE_CONFIG_FILE}", &cfg_file_str)
                .replace("${BUNDLE_CONFIG_DIR}", &cfg_dir_str);
            let path = Path::new(&expanded);
            if path.is_relative() && root.join(path).is_file() {
                root.join(path).to_string_lossy().into_owned()
            } else {
                expanded
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
