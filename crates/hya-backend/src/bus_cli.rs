//! `hya bus` CLI subcommands (`tree`, `inspect`, `conflicts`, `priority`): a
//! client of the daemon that owns `--db`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use hya_api::sdk::{Sdk, SdkError};
use hya_api::v2 as pb;

use crate::app::config::active_config_path;
use crate::cli_args::BusCommand;
use crate::cli_io::{print_json, write_stdout_ok};

const TOOL_POINT: &str = "hya.tool/";
const ORDER_INVALID: &str = "tool_priority_invalid";

fn resolve_dir(directory: Option<PathBuf>) -> Result<PathBuf> {
    let raw = match directory {
        Some(p) => p,
        None => std::env::current_dir().context("resolve current directory")?,
    };
    Ok(std::fs::canonicalize(&raw).unwrap_or(raw))
}

async fn connect(db: &str, dir: &Path) -> Result<Sdk> {
    let found = crate::discovery::running(db).await.with_context(|| {
        format!("no hya server is running on {db}; start one with `hya server start` or `hya`")
    })?;
    Sdk::for_local_daemon(found.url, dir.to_string_lossy()).context("connect to running hya daemon")
}

/// Tell what the daemon could not read of the files that order tool providers.
fn warn_unused_orders(diagnostics: &[pb::BusDiagnostic]) {
    for d in diagnostics.iter().filter(|d| d.code == ORDER_INVALID) {
        eprintln!(
            "hya: the running daemon does not use this file: {}",
            d.message
        );
    }
}

// --- Human-readable formatting ---

fn topology_label(v: i32) -> &'static str {
    match pb::BusMountTopology::try_from(v).ok() {
        Some(pb::BusMountTopology::ExclusiveStack) => "exclusive",
        Some(pb::BusMountTopology::OrderedPipeline) => "pipeline",
        Some(pb::BusMountTopology::FanOut) => "fan_out",
        _ => "unknown",
    }
}

fn mode_label(v: i32) -> &'static str {
    match pb::BusExecutionMode::try_from(v).ok() {
        Some(pb::BusExecutionMode::Pure) => "pure",
        Some(pb::BusExecutionMode::Scoped) => "scoped",
        _ => "unknown",
    }
}

fn status_label(v: i32) -> &'static str {
    match pb::BusMountStatus::try_from(v).ok() {
        Some(pb::BusMountStatus::Active) => "active",
        Some(pb::BusMountStatus::Fallback) => "fallback",
        Some(pb::BusMountStatus::Conflict) => "CONFLICT",
        Some(pb::BusMountStatus::Empty) => "empty",
        _ => "unknown",
    }
}

fn tier_label(v: i32) -> &'static str {
    match pb::BusScopeTier::try_from(v).ok() {
        Some(pb::BusScopeTier::Builtin) => "builtin",
        Some(pb::BusScopeTier::Global) => "global",
        Some(pb::BusScopeTier::Profile) => "profile",
        Some(pb::BusScopeTier::Project) => "project",
        Some(pb::BusScopeTier::Session) => "session",
        _ => "unspecified",
    }
}

fn primary_mode_label(entry: &pb::BusMountEntry) -> &'static str {
    entry
        .candidates
        .iter()
        .find(|c| c.active)
        .or_else(|| entry.candidates.first())
        .map_or("scoped", |c| mode_label(c.mode))
}

/// The providers of an exclusive mount in order, without tied ones. One that
/// cannot be called is marked.
fn provider_order(entry: &pb::BusMountEntry) -> Vec<String> {
    let running = |id: &str| entry.candidates.iter().find(|c| c.provider_id == id);
    let ids: Vec<&String> = if entry.provider_order.is_empty() {
        entry.candidates.iter().map(|c| &c.provider_id).collect()
    } else {
        entry.provider_order.iter().collect()
    };
    let ranked = ids
        .into_iter()
        .filter(|id| !entry.conflicting_providers.contains(id));
    ranked
        .map(|id| match running(id) {
            Some(c) if c.unavailable => format!("{id} (unavailable)"),
            Some(_) => id.clone(),
            None => format!("{id} (not loaded)"),
        })
        .collect()
}

fn set_by_label(entry: &pb::BusMountEntry) -> Option<&'static str> {
    match pb::BusOrderSetBy::try_from(entry.set_by).ok() {
        Some(pb::BusOrderSetBy::Auto) => Some("auto"),
        Some(pb::BusOrderSetBy::User) => Some("user"),
        Some(pb::BusOrderSetBy::Project) => Some("project"),
        _ => None,
    }
}

fn owner_label(entry: &pb::BusMountEntry) -> &str {
    if entry.active_owner.is_empty() {
        "(none)"
    } else {
        &entry.active_owner
    }
}

pub(crate) fn format_mount_tree(resp: &pb::ListMountsResponse) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "hya-bus mounts ({} entries, {} conflict(s), gen {})",
        resp.mounts.len(),
        resp.conflict_count,
        resp.generation
    );
    if resp.mounts.is_empty() {
        let _ = writeln!(out, "  (no mounts matched)");
        return out;
    }
    let mut grouped: BTreeMap<&str, Vec<&pb::BusMountEntry>> = BTreeMap::new();
    for entry in &resp.mounts {
        grouped
            .entry(if entry.domain.is_empty() {
                "other"
            } else {
                &entry.domain
            })
            .or_default()
            .push(entry);
    }
    for (domain, mut entries) in grouped {
        entries.sort_by(|a, b| a.point.cmp(&b.point));
        let _ = writeln!(out, "\n{domain} ({})", entries.len());
        for entry in entries {
            let status = status_label(entry.status);
            let topo = topology_label(entry.topology);
            let mode = primary_mode_label(entry);
            let detail = match pb::BusMountTopology::try_from(entry.topology).ok() {
                Some(pb::BusMountTopology::ExclusiveStack) => {
                    let mut parts = vec![format!("owner={}", owner_label(entry))];
                    let order = provider_order(entry);
                    if order.len() > 1 {
                        parts.push(format!("order=[{}]", order.join(" -> ")));
                        parts.extend(set_by_label(entry).map(|by| format!("set_by={by}")));
                    }
                    if !entry.conflicting_providers.is_empty() {
                        parts.push(format!(
                            "conflict=[{}]",
                            entry.conflicting_providers.join(", ")
                        ));
                    }
                    parts.join("  ")
                }
                Some(pb::BusMountTopology::OrderedPipeline) => {
                    format!("pipeline=[{}]", entry.pipeline_order.join(" -> "))
                }
                Some(pb::BusMountTopology::FanOut) => {
                    let subs: Vec<&str> = entry
                        .candidates
                        .iter()
                        .filter(|c| c.active)
                        .map(|c| c.provider_id.as_str())
                        .collect();
                    format!("subscribers=[{}]", subs.join(", "))
                }
                _ => String::new(),
            };
            let _ = writeln!(
                out,
                "  {:<36} [{:<8}] {:<9} {:<6} {detail}",
                entry.point, status, topo, mode
            );
        }
    }
    out
}

pub(crate) fn format_mount_inspect(resp: &pb::InspectMountResponse) -> String {
    let mut out = String::new();
    let Some(entry) = &resp.mount else {
        let _ = writeln!(out, "(mount not found)");
        return out;
    };
    let _ = writeln!(out, "Mount:    {}", entry.point);
    let _ = writeln!(out, "Domain:   {} ({})", entry.domain, entry.kind);
    let _ = writeln!(
        out,
        "Topology: {}  Mode: {}  Status: {}",
        topology_label(entry.topology),
        primary_mode_label(entry),
        status_label(entry.status)
    );
    if !entry.active_owner.is_empty() {
        let active_tier = entry
            .candidates
            .iter()
            .find(|c| c.provider_id == entry.active_owner)
            .map_or("unspecified", |c| tier_label(c.tier));
        let _ = writeln!(out, "Active:   {} [{active_tier}]", entry.active_owner);
    }
    let order = provider_order(entry);
    if entry.topology == pb::BusMountTopology::ExclusiveStack as i32 && order.len() > 1 {
        let _ = writeln!(out, "Order:    {}", order.join(" -> "));
        if let Some(by) = set_by_label(entry) {
            let _ = writeln!(out, "Set by:   {by}");
        }
    }
    if !entry.pipeline_order.is_empty() {
        let _ = writeln!(out, "Order:    {}", entry.pipeline_order.join(" -> "));
    }
    if !entry.conflict_reason.is_empty() {
        let _ = writeln!(out, "Conflict: {}", entry.conflict_reason);
    }
    if !entry.candidates.is_empty() {
        let _ = writeln!(out, "\nCandidates:");
        for c in &entry.candidates {
            let role = if c.active {
                "active"
            } else if c.shadowed {
                "shadowed"
            } else if c.isolated {
                "isolated"
            } else {
                "candidate"
            };
            let mut tags = vec![
                role,
                tier_label(c.tier),
                mode_label(c.mode),
                c.runtime_kind.as_str(),
            ];
            if c.unavailable {
                tags.push("unavailable");
            }
            if c.supports_stream {
                tags.push("stream");
            }
            if c.lazy {
                tags.push("lazy");
            }
            let _ = writeln!(out, "  - {:<28} [{}]", c.provider_id, tags.join(", "));
        }
    }
    if !resp.conflicts.is_empty() {
        let _ = writeln!(out, "\nConflicts:");
        for c in &resp.conflicts {
            let _ = writeln!(out, "  ! [{}] {}", status_label(c.status), c.reason);
        }
    }
    if !resp.diagnostics.is_empty() {
        let _ = writeln!(out, "\nDiagnostics:");
        for d in &resp.diagnostics {
            let _ = writeln!(out, "  ! [{}] {}", d.code, d.message);
        }
    }
    out
}

fn format_priority(entry: &pb::BusMountEntry) -> String {
    let mut out = String::new();
    let tool = entry.point.trim_start_matches(TOOL_POINT);
    let by = set_by_label(entry).unwrap_or("auto");
    let _ = writeln!(out, "{tool}  set_by={by}  active={}", owner_label(entry));
    for (i, id) in provider_order(entry).iter().enumerate() {
        let active = if *id == entry.active_owner {
            " (active)"
        } else {
            ""
        };
        let _ = writeln!(out, "  {}. {id}{active}", i + 1);
    }
    out
}

pub(crate) fn format_conflicts(resp: &pb::ListConflictsResponse) -> String {
    let mut out = String::new();
    if resp.conflicts.is_empty() {
        let _ = writeln!(out, "No mount conflicts.");
    } else {
        let _ = writeln!(out, "Conflicts ({}):", resp.conflicts.len());
        for c in &resp.conflicts {
            let _ = writeln!(
                out,
                "  [{}] {} ({}, tier={})",
                status_label(c.status),
                c.point,
                topology_label(c.topology),
                tier_label(c.tier)
            );
            let _ = writeln!(out, "    candidates: {}", c.candidates.join(", "));
            if !c.fallback_owner.is_empty() {
                let _ = writeln!(out, "    fallback:   {}", c.fallback_owner);
            }
            if !c.reason.is_empty() {
                let _ = writeln!(out, "    reason:     {}", c.reason);
            }
        }
    }
    if !resp.shared_tools.is_empty() {
        let _ = writeln!(
            out,
            "\nTools with several providers, no conflict ({}):",
            resp.shared_tools.len()
        );
        for entry in &resp.shared_tools {
            let _ = writeln!(out, "  {}  active={}", entry.point, owner_label(entry));
            let order = provider_order(entry).join(" -> ");
            let by = set_by_label(entry).unwrap_or("auto");
            let _ = writeln!(out, "    order: {order}  (set by {by})");
        }
    }
    if !resp.diagnostics.is_empty() {
        let _ = writeln!(out, "\nDiagnostics ({}):", resp.diagnostics.len());
        for d in &resp.diagnostics {
            let _ = writeln!(out, "  - [{}] {}: {}", d.code, d.point, d.message);
        }
    }
    out
}

// --- The order of a tool's providers ---

/// Apply the change in `request`, if it has one, and return the order that is
/// in use in `dir`.
async fn cmd_priority(
    request: pb::SetToolPriorityRequest,
    dir: &Path,
    db: &str,
) -> Result<pb::BusMountEntry> {
    let sdk = connect(db, dir).await?;
    let settings = sdk.get_settings().await.context("read daemon settings")?;
    let used = PathBuf::from(settings.config.unwrap_or_default().path);
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mine = active_config_path();
    // Without the file itself, compare the directories.
    let place = |path: &Path| path.parent().map(real);
    ensure!(
        real(&used) == real(&mine)
            || (used.file_name() == mine.file_name() && place(&used) == place(&mine)),
        "the running daemon uses {}, not {}; pass --config or --db to choose the same one",
        used.display(),
        mine.display()
    );
    let tool = request.tool.as_str();
    let changed = if request.auto || !request.providers.is_empty() {
        let reply = sdk.set_tool_priority(&request).await;
        reply
            .with_context(|| format!("change the order of {tool}"))?
            .mount
    } else {
        None
    };
    let shown = sdk
        .inspect_bus_mount(&format!("{TOOL_POINT}{tool}"), None)
        .await;
    match shown {
        Ok(shown) => {
            warn_unused_orders(&shown.diagnostics);
            shown.mount.context("the daemon sent no mount")
        }
        // Nothing that runs provides a tool that was just returned to hya.
        Err(SdkError::Api { code, .. }) if code == "not_found" => {
            if changed.is_none() {
                // Its order may be in a file that the daemon could not read.
                let table = sdk.list_bus_mounts(None, Some("tool"), false).await;
                warn_unused_orders(&table.context("show the order in use")?.diagnostics);
            }
            changed.with_context(|| format!("unknown tool {tool:?}"))
        }
        Err(e) if changed.is_some() => Err(e).context("the order is saved, but showing it failed"),
        Err(e) => Err(e).context("show the order in use"),
    }
}

// --- Command entry point ---

pub(crate) async fn cmd_bus(cmd: BusCommand, db: &str) -> Result<()> {
    match cmd {
        BusCommand::Tree {
            session,
            directory,
            kind,
            conflicts,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let resp = connect(db, &dir)
                .await?
                .list_bus_mounts(session.as_deref(), kind.as_deref(), conflicts)
                .await
                .context("list bus mounts from daemon")?;
            warn_unused_orders(&resp.diagnostics);
            if json {
                return print_json(&resp);
            }
            write_stdout_ok(format_mount_tree(&resp).as_bytes(), "write bus mount tree")
        }
        BusCommand::Inspect {
            point,
            session,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let resp = connect(db, &dir)
                .await?
                .inspect_bus_mount(&point, session.as_deref())
                .await
                .with_context(|| format!("inspect bus mount `{point}`"))?;
            if json {
                return print_json(&resp);
            }
            write_stdout_ok(
                format_mount_inspect(&resp).as_bytes(),
                "write bus mount inspection",
            )
        }
        BusCommand::Priority {
            tool,
            providers,
            auto,
            project,
            directory,
            json,
        } => {
            let tool = tool.trim_start_matches(TOOL_POINT).to_owned();
            let dir = resolve_dir(directory)?;
            let changes = auto || !providers.is_empty();
            let request = pb::SetToolPriorityRequest {
                tool,
                providers,
                auto,
                project,
                directory: if project {
                    dir.to_string_lossy().into_owned()
                } else {
                    String::new()
                },
            };
            let entry = cmd_priority(request, &dir, db).await?;
            if changes && !project && entry.set_by() == pb::BusOrderSetBy::Project {
                eprintln!(
                    "hya: your order is saved, but this project has its own, which decides here; change it with --project"
                );
            }
            if json {
                return print_json(&entry);
            }
            write_stdout_ok(format_priority(&entry).as_bytes(), "write tool priority")
        }
        BusCommand::Conflicts {
            session,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let resp = connect(db, &dir)
                .await?
                .list_bus_conflicts(session.as_deref())
                .await
                .context("list bus conflicts from daemon")?;
            if json {
                return print_json(&resp);
            }
            write_stdout_ok(format_conflicts(&resp).as_bytes(), "write bus conflicts")
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::cli_args::Cli;
    use clap::Parser as _;

    #[test]
    fn parses_all_bus_subcommands() {
        let parses = |cmd: &str| Cli::try_parse_from(cmd.split_whitespace()).is_ok();
        for cmd in [
            "hya bus tree",
            "hya bus tree --kind tool --conflicts --json",
            "hya bus inspect hya.tool/read --json",
            "hya bus conflicts",
            "hya bus priority grep acme/a --project --directory /p",
            "hya bus priority grep --directory /p",
        ] {
            assert!(parses(cmd), "failed to parse `{cmd}`");
        }
        assert!(!parses("hya bus routes"));
    }

    #[test]
    fn a_shared_tool_shows_its_order_apart_from_conflicts() {
        let candidate = |id: &str, tier: pb::BusScopeTier| pb::BusMountCandidate {
            provider_id: id.into(),
            runtime_kind: "static".into(),
            tier: tier as i32,
            mode: pb::BusExecutionMode::Scoped as i32,
            ..Default::default()
        };
        let mut candidates = vec![
            candidate("acme/read", pb::BusScopeTier::Project),
            candidate("zeta/read", pb::BusScopeTier::Global),
            candidate("builtin", pb::BusScopeTier::Builtin),
        ];
        candidates[0].unavailable = true;
        candidates[1].active = true;
        let read = pb::BusMountEntry {
            point: "hya.tool/read".into(),
            topology: pb::BusMountTopology::ExclusiveStack as i32,
            active_owner: "zeta/read".into(),
            candidates,
            ..Default::default()
        };
        let tied = ["acme/a", "acme/b"].map(str::to_owned).to_vec();
        let files = pb::BusMountEntry {
            point: "hya.api/files".into(),
            topology: pb::BusMountTopology::ExclusiveStack as i32,
            conflicting_providers: tied.clone(),
            ..Default::default()
        };
        let order = "acme/read (unavailable) -> zeta/read -> builtin";

        let text = format_conflicts(&pb::ListConflictsResponse {
            shared_tools: vec![read.clone()],
            conflicts: vec![pb::BusMountConflict {
                point: "hya.api/files".into(),
                candidates: tied,
                ..Default::default()
            }],
            ..Default::default()
        });
        let (tied, shared) = text.split_once("Tools with several providers").unwrap();
        assert!(tied.contains("candidates: acme/a, acme/b"), "{text}");
        assert!(!tied.contains("hya.tool/"), "{text}");
        assert!(shared.contains("hya.tool/read  active=zeta/read"), "{text}");
        assert!(shared.contains(order), "{text}");

        let tree = format_mount_tree(&pb::ListMountsResponse {
            mounts: vec![read.clone(), files],
            conflict_count: 1,
            ..Default::default()
        });
        assert!(
            tree.contains(&format!("owner=zeta/read  order=[{order}]")),
            "{tree}"
        );
        assert!(
            tree.contains("owner=(none)  conflict=[acme/a, acme/b]"),
            "{tree}"
        );

        let inspect = format_mount_inspect(&pb::InspectMountResponse {
            mount: Some(read),
            diagnostics: vec![pb::BusDiagnostic {
                point: "hya.tool/read".into(),
                code: "source_isolated".into(),
                message: "source `acme/bad` isolated: protected tool `read` cannot be masked"
                    .into(),
                providers: vec!["acme/bad".into()],
            }],
            ..Default::default()
        });
        assert!(inspect.contains(&format!("Order:    {order}")), "{inspect}");
        assert!(
            inspect.contains("[candidate, project, scoped, static, unavailable]"),
            "{inspect}"
        );
        assert!(
            inspect.contains("[source_isolated] source `acme/bad` isolated"),
            "{inspect}"
        );
    }
}
