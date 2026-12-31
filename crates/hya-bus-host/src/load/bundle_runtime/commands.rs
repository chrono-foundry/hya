//! Slash commands of bundles, and the file format they share with those on disk.

use std::collections::BTreeSet;

use serde::Deserialize;

use crate::BundleCommandTemplate;
use crate::bundle::Bundle;

/// The names that start with this belong to skills.
pub const SKILL_COMMAND_PREFIX: &str = "skill:";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleCommandsManifest {
    schema_version: u32,
    commands: Vec<BundleCommandEntry>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleCommandEntry {
    name: String,
    description: String,
    template: String,
    #[serde(default)]
    hints: Vec<String>,
    #[serde(default)]
    subtask: Option<bool>,
}
#[derive(Default, Deserialize)]
struct Frontmatter {
    description: Option<String>,
    #[serde(rename = "argument-hint")]
    argument_hint: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    subtask: Option<bool>,
}

/// The commands of a bundle, from its `commands` asset and `resources.commands`.
pub fn commands_from_bundle(b: &Bundle) -> Result<Vec<BundleCommandTemplate>, String> {
    let bid = &b.identity().id;
    let mut out = Vec::new();
    if let Some(asset) = b.extensions().iter().find(|a| a.local_id == "commands") {
        let m: BundleCommandsManifest = serde_norway::from_str(&asset.content)
            .map_err(|e| format!("{bid} commands asset: {e}"))?;
        if m.schema_version != 1 {
            return Err(format!(
                "{bid}: unsupported commands schema {}",
                m.schema_version
            ));
        }
        for c in m.commands {
            let template = b
                .extensions()
                .iter()
                .find(|a| a.local_id == c.template)
                .map(|a| a.content.clone())
                .ok_or_else(|| format!("{bid}: missing `{}` template asset", c.template))?;
            out.push(BundleCommandTemplate {
                name: c.name,
                description: Some(c.description),
                template,
                hints: c.hints,
                subtask: c.subtask,
                names_workdir: true,
                ..Default::default()
            });
        }
    }
    for r in b.commands() {
        let command = parse_command(&r.local_id, &r.content)
            .map_err(|e| format!("{bid}: `{}` {e}", r.source_path))?;
        out.push(BundleCommandTemplate {
            aliases: r.aliases.clone(),
            ..command
        });
    }
    let mut seen = BTreeSet::new();
    for name in out.iter().flat_map(BundleCommandTemplate::names) {
        if !seen.insert(name) {
            return Err(format!("{bid}: declares the command `{name}` twice"));
        }
    }
    Ok(out)
}

/// The command `name` in a Markdown file with optional frontmatter.
pub fn parse_command(name: &str, content: &str) -> Result<BundleCommandTemplate, &'static str> {
    if name.starts_with(SKILL_COMMAND_PREFIX) {
        return Err("is in the reserved skill namespace");
    }
    let (fm, template) = split_command(content).ok_or("has a frontmatter that does not parse")?;
    let description = fm.description.or_else(|| {
        let l = template.lines().map(str::trim).find(|l| !l.is_empty())?;
        Some(if l.chars().count() <= 100 {
            l.to_owned()
        } else {
            format!("{}…", l.chars().take(99).collect::<String>().trim_end())
        })
    });
    Ok(BundleCommandTemplate {
        name: name.to_owned(),
        description,
        argument_hint: fm.argument_hint.filter(|h| !h.trim().is_empty()),
        agent: fm.agent,
        model: fm.model,
        subtask: fm.subtask,
        hints: command_hints(&template),
        template,
        ..Default::default()
    })
}

fn split_command(content: &str) -> Option<(Frontmatter, String)> {
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"));
    let Some((fm, body)) = rest.and_then(|r| r.split_once("\n---")) else {
        return Some((Frontmatter::default(), content.trim().to_owned()));
    };
    let fm = fm.strip_suffix('\r').unwrap_or(fm);
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    let meta = if fm.trim().is_empty() {
        Frontmatter::default()
    } else {
        serde_norway::from_str(fm).ok()?
    };
    Some((meta, body.trim().to_owned()))
}

fn command_hints(tpl: &str) -> Vec<String> {
    let (mut hints, b, mut i) = (Vec::new(), tpl.as_bytes(), 0);
    while i < b.len() {
        if b[i] == b'$' {
            let s = i;
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i > s + 1 && !hints.iter().any(|x| x == &tpl[s..i]) {
                hints.push(tpl[s..i].to_owned());
                continue;
            }
        }
        i += 1;
    }
    hints.sort_unstable();
    if tpl.contains("$ARGUMENTS") {
        hints.push("$ARGUMENTS".into());
    }
    hints
}
