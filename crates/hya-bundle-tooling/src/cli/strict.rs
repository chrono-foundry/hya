//! `hya bundle verify --strict`: SemVer, publisher, descriptor, MCP
//! placeholder, content bound, and secret hygiene checks.

use std::fs;
use std::path::Path;

use anyhow::Context as _;
use hya_bundle::{Bundle, SourceFile};

/// Strict static checks: SemVer, non-empty publisher, structured v2 descriptors,
/// MCP placeholder whitelist, skill/command bounds, and secret hygiene scan.
pub(super) fn verify_strict_bundle(
    bundle: &Bundle,
    source_dir: Option<&Path>,
    packaged_files: &[SourceFile],
) -> anyhow::Result<()> {
    let identity = bundle.identity();
    anyhow::ensure!(
        !identity.publisher.trim().is_empty(),
        "strict check failed: identity.publisher must not be empty"
    );
    semver::Version::parse(&identity.version).with_context(|| {
        format!(
            "strict check failed: identity.version `{}` is not valid SemVer",
            identity.version
        )
    })?;

    // Check if the manifest declares schema_version: 2 so we can forbid empty `{}` placeholders.
    let manifest_text = if let Some(dir) = source_dir {
        let yaml = dir.join("bundle.yaml");
        if yaml.is_file() {
            fs::read_to_string(&yaml).ok()
        } else {
            None
        }
    } else {
        packaged_files
            .iter()
            .find(|f| f.path() == "bundle.yaml")
            .and_then(|f| std::str::from_utf8(f.bytes()).ok().map(String::from))
    };
    let is_schema_v2 = manifest_text.as_deref().is_some_and(|text| {
        text.lines().any(|line| {
            let trimmed = line.trim();
            trimmed == "schema_version: 2" || trimmed.starts_with("schema_version: 2 ")
        })
    });

    if is_schema_v2 {
        for tool in bundle.tools() {
            if is_empty_json_object(&tool.content) {
                anyhow::bail!(
                    "strict check failed: schema_version 2 tool descriptor `{}` must not be an empty `{{}}` placeholder",
                    tool.source_path
                );
            }
        }
        for hook in bundle.hooks() {
            if is_empty_json_object(&hook.content) {
                anyhow::bail!(
                    "strict check failed: schema_version 2 hook descriptor `{}` must not be an empty `{{}}` placeholder",
                    hook.source_path
                );
            }
        }
    }

    for skill in bundle.skills() {
        anyhow::ensure!(
            !skill.content.trim().is_empty(),
            "strict check failed: skill `{}` must not be empty",
            skill.source_path
        );
        anyhow::ensure!(
            skill.content.len() <= 256 * 1024,
            "strict check failed: skill `{}` exceeds 256 KiB",
            skill.source_path
        );
    }

    for command in bundle.commands() {
        anyhow::ensure!(
            !command.content.trim().is_empty(),
            "strict check failed: command `{}` must not be empty",
            command.source_path
        );
        anyhow::ensure!(
            command.content.len() <= 256 * 1024,
            "strict check failed: command `{}` exceeds 256 KiB",
            command.source_path
        );
    }

    for mcp in bundle.mcp() {
        validate_mcp_strict(&mcp.source_path, &mcp.content)?;
    }

    // Secret hygiene scan across all text files in the bundle.
    let mut scan_targets: Vec<(String, String)> = Vec::new();
    if let Some(text) = manifest_text {
        scan_targets.push(("bundle.yaml".to_string(), text));
    }
    if let Some(dir) = source_dir {
        for example in ["config.example.yml", "config.example.yaml"] {
            let path = dir.join(example);
            if path.is_file()
                && let Ok(text) = fs::read_to_string(&path)
            {
                scan_targets.push((example.to_string(), text));
            }
        }
    }
    for agent in bundle.agents() {
        if let Some(prompt) = &agent.prompt {
            let path = agent
                .prompt_source
                .clone()
                .unwrap_or_else(|| format!("agent:{}", agent.id));
            scan_targets.push((path, prompt.clone()));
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
        if resource.binary_base64.is_none() {
            scan_targets.push((resource.source_path.clone(), resource.content.clone()));
        }
    }
    for (path, text) in &scan_targets {
        if let Some(reason) = find_hardcoded_secret(text) {
            anyhow::bail!("strict check failed: potential secret in `{path}` ({reason})");
        }
    }
    Ok(())
}

fn is_empty_json_object(content: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|value| value.as_object().map(|map| map.is_empty()))
        .unwrap_or(false)
}

fn validate_mcp_strict(path: &str, content: &str) -> anyhow::Result<()> {
    let value: serde_json::Value =
        serde_json::from_str(content).with_context(|| format!("parse MCP `{path}`"))?;
    let Some(obj) = value.as_object() else {
        anyhow::bail!("strict check failed: MCP `{path}` must be a JSON object");
    };
    if let Some(command) = obj.get("command").and_then(serde_json::Value::as_array) {
        for arg in command.iter().filter_map(serde_json::Value::as_str) {
            validate_placeholders(path, arg)?;
        }
    }
    if let Some(url) = obj.get("url").and_then(serde_json::Value::as_str) {
        validate_placeholders(path, url)?;
    }
    if let Some(env) = obj.get("env").and_then(serde_json::Value::as_object) {
        for (key, val) in env {
            if let Some(text) = val.as_str() {
                validate_placeholders(path, text)?;
                if is_sensitive_key(key) && is_hardcoded_secret_value(text) {
                    anyhow::bail!(
                        "strict check failed: MCP `{path}` env `{key}` appears to contain a hardcoded secret; use `${{env:...}}`"
                    );
                }
            }
        }
    }
    if let Some(headers) = obj.get("headers").and_then(serde_json::Value::as_object) {
        for (key, val) in headers {
            if let Some(text) = val.as_str() {
                validate_placeholders(path, text)?;
                if is_sensitive_key(key) && is_hardcoded_secret_value(text) {
                    anyhow::bail!(
                        "strict check failed: MCP `{path}` header `{key}` appears to contain a hardcoded secret; use `${{env:...}}`"
                    );
                }
            }
        }
    }
    Ok(())
}

fn validate_placeholders(path: &str, text: &str) -> anyhow::Result<()> {
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            anyhow::bail!("strict check failed: unclosed placeholder in `{path}`: {text:?}");
        };
        let token = &after[..end];
        let allowed = matches!(
            token,
            "BUNDLE_ROOT" | "BUNDLE_CONFIG_FILE" | "BUNDLE_CONFIG_DIR" | "CLAUDE_PLUGIN_ROOT"
        ) || token.strip_prefix("env:").is_some_and(|var| {
            !var.is_empty()
                && var
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if !allowed {
            anyhow::bail!(
                "strict check failed: unsupported placeholder `${{{token}}}` in `{path}`"
            );
        }
        rest = &after[end + 1..];
    }
    Ok(())
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower == "authorization"
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("api-key")
        || lower.contains("password")
}

fn is_hardcoded_secret_value(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.contains("${") || trimmed.starts_with('$') {
        return false;
    }
    let token = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed)
        .trim();
    if token.len() < 12 {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    !(lower.starts_with('<')
        || lower.contains("example")
        || lower.contains("placeholder")
        || lower.contains("your_")
        || lower.contains("your-")
        || lower.contains("changeme")
        || lower.contains("replace"))
}

fn find_hardcoded_secret(text: &str) -> Option<&'static str> {
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return Some("PEM private key header");
    }
    for (prefix, min_tail, label) in [
        ("sk-ant-", 16_usize, "Anthropic API key"),
        ("sk-proj-", 16, "OpenAI project API key"),
        ("github_pat_", 20, "GitHub fine-grained token"),
        ("ghp_", 20, "GitHub personal access token"),
        ("gho_", 20, "GitHub OAuth token"),
        ("ghu_", 20, "GitHub user token"),
        ("ghs_", 20, "GitHub server token"),
        ("xoxb-", 16, "Slack bot token"),
        ("xoxp-", 16, "Slack user token"),
        ("AIza", 35, "Google API key"),
    ] {
        let mut search = text;
        while let Some(pos) = search.find(prefix) {
            let after = &search[pos + prefix.len()..];
            let tail_len = after
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                .count();
            if tail_len >= min_tail {
                let tail = &after[..tail_len];
                let lower = tail.to_ascii_lowercase();
                if !lower.contains("example") && !lower.contains("placeholder") {
                    return Some(label);
                }
            }
            search = &search[pos + prefix.len()..];
        }
    }
    // OpenAI legacy `sk-<20+ alnum>` keys (bounded by non-identifier char before `sk-`).
    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx + 3 < bytes.len() {
        if &bytes[idx..idx + 3] == b"sk-"
            && (idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_'))
        {
            let tail = &bytes[idx + 3..];
            let alnum_len = tail
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric())
                .count();
            if alnum_len >= 20 {
                let lower = std::str::from_utf8(&tail[..alnum_len])
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !lower.starts_with("test")
                    && !lower.contains("example")
                    && !lower.contains("placeholder")
                {
                    return Some("API secret key");
                }
            }
        }
        idx += 1;
    }
    // AWS Access Key ID: `AKIA` + 16 uppercase alphanumerics.
    let mut aws_idx = 0;
    while aws_idx + 20 <= bytes.len() {
        if &bytes[aws_idx..aws_idx + 4] == b"AKIA"
            && (aws_idx == 0 || !bytes[aws_idx - 1].is_ascii_alphanumeric())
            && bytes[aws_idx + 4..aws_idx + 20]
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            && (aws_idx + 20 == bytes.len() || !bytes[aws_idx + 20].is_ascii_alphanumeric())
        {
            return Some("AWS access key ID");
        }
        aws_idx += 1;
    }
    None
}

#[cfg(test)]
mod tests;
