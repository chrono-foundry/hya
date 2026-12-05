//! `hya session list|archive|unarchive|events`: list a database's sessions,
//! archive/unarchive root sessions, and export a session's event log as JSONL.

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;
use hya_native_v3_wire::domain::{SessionId, session_archive_event};

use crate::db_writer::{self, Writer};

/// `hya session` subcommands.
#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionCommand {
    /// List sessions stored in the database (active root sessions by default).
    List {
        /// Include child sessions and archived sessions.
        #[arg(long, conflicts_with = "archived")]
        all: bool,
        /// List only archived root sessions.
        #[arg(long)]
        archived: bool,
        /// Emit sessions as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Archive a root session: hide it from default session lists (a running turn still finishes).
    Archive {
        /// Session id (`hysec_...`, `ses_...`, or legacy raw UUID).
        id: String,
    },
    /// Unarchive a session so default lists show it again.
    Unarchive {
        /// Session id (`hysec_...`, `ses_...`, or legacy raw UUID).
        id: String,
    },
    /// Dump a session's durable event log from the database as JSONL.
    Events {
        /// Session id (`hysec_...`, `ses_...`, or legacy raw UUID).
        id: String,
    },
}

/// Which sessions `hya session list` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    /// Non-archived root sessions (the default).
    Active,
    /// Every session (`--all`).
    All,
    /// Only archived roots (`--archived`).
    Archived,
}

/// Run one `hya session` subcommand on the resolved database path `db`.
pub(crate) async fn run(db: String, command: SessionCommand) -> anyhow::Result<()> {
    match command {
        SessionCommand::List {
            all,
            archived,
            json,
        } => {
            let listing = if archived {
                Listing::Archived
            } else if all {
                Listing::All
            } else {
                Listing::Active
            };
            list(&db, listing, json).await
        }
        SessionCommand::Archive { id } => set_archived(&db, &id, true).await,
        SessionCommand::Unarchive { id } => set_archived(&db, &id, false).await,
        SessionCommand::Events { id } => events(&db, &id).await,
    }
}

struct SessionRow {
    id: String,
    events: u64,
    started_ms: i64,
    archived_ms: Option<i64>,
    parent: Option<String>,
}

async fn collect_rows(db: &str, listing: Listing) -> anyhow::Result<Vec<SessionRow>> {
    let store = crate::store::SessionStore::connect_read_only(db)
        .await
        .with_context(|| format!("open existing database read-only at {db}"))?;
    let mut sessions = store.list_sessions().await.context("list sessions")?;
    sessions.sort_by(|left, right| {
        right
            .started_millis
            .cmp(&left.started_millis)
            .then_with(|| left.session.cmp(&right.session))
    });
    let mut rows = Vec::new();
    for row in sessions {
        let projection = store
            .read_projection_shared(row.session)
            .await
            .with_context(|| format!("read session {}", row.session))?;
        let archived_at = projection.session.archived_at_millis();
        let keep = match listing {
            Listing::Active => projection.session.parent.is_none() && archived_at.is_none(),
            Listing::All => true,
            Listing::Archived => archived_at.is_some(),
        };
        if !keep {
            continue;
        }
        rows.push(SessionRow {
            id: row.session.to_string(),
            events: row.events,
            started_ms: row.started_millis,
            archived_ms: archived_at,
            parent: projection.session.parent.map(|p| p.to_string()),
        });
    }
    Ok(rows)
}

async fn list(db: &str, listing: Listing, json: bool) -> anyhow::Result<()> {
    if json {
        let rows = collect_rows(db, listing).await?;
        let items: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.id,
                    "events": row.events,
                    "started_ms": row.started_ms,
                    "archived_ms": row.archived_ms,
                    "parent": row.parent,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }
    print!("{}", render_list(db, listing).await?);
    Ok(())
}

async fn render_list(db: &str, listing: Listing) -> anyhow::Result<String> {
    use std::fmt::Write as _;
    let rows = collect_rows(db, listing).await?;
    let mut out = String::new();
    for row in &rows {
        let archived = row
            .archived_ms
            .map_or_else(String::new, |ms| format!("  archived_ms={ms}"));
        let _ = writeln!(
            out,
            "{}  events={}  started_ms={}{archived}",
            row.id, row.events, row.started_ms
        );
    }
    if rows.is_empty() {
        let what = match listing {
            Listing::Archived => "no archived sessions",
            Listing::Active | Listing::All => "no sessions",
        };
        let _ = writeln!(out, "{what} found in {db}");
    }
    Ok(out)
}

async fn events(db: &str, id: &str) -> anyhow::Result<()> {
    let session: SessionId = id.parse().context("parse session id")?;
    let store = crate::store::SessionStore::connect_read_only(db)
        .await
        .with_context(|| format!("open existing database read-only at {db}"))?;
    let envelopes = store.replay(session).await.context("replay session")?;
    let mut out = std::io::stdout().lock();
    for env in envelopes {
        let line = serde_json::to_string(&env).context("serialize envelope")?;
        if let Err(e) = writeln!(out, "{line}") {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(e).context("write envelope");
        }
    }
    Ok(())
}

async fn set_archived(db: &str, id: &str, archived: bool) -> anyhow::Result<()> {
    let session: SessionId = id
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid session id: {id}"))?;
    let verb = if archived { "archived" } else { "unarchived" };
    match db_writer::claim(db, "session").await? {
        Writer::Server(server) => {
            update_through_server(&server.url, session, archived).await?;
        }
        Writer::Direct(store) => {
            let mut signals = crate::stop_signals::StopSignals::install()?;
            let work = async {
                store.claim_runtime_owner(crate::store::OwnerRunId::new())?;
                let projection = store.read_projection_shared(session).await?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| {
                        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
                    });
                let event = session_archive_event(&projection, archived, now);
                drop(projection);
                match event {
                    Ok(Some(event)) => {
                        store
                            .append_event(session, &event)
                            .await
                            .context("append archive event")?;
                    }
                    Ok(None) => {}
                    Err(error) => anyhow::bail!("{error}: {session}"),
                }
                Ok::<(), anyhow::Error>(())
            };
            let (outcome, stop) = tokio::select! {
                outcome = work => (outcome, None),
                stop = signals.recv() => (Ok(()), Some(stop)),
            };
            signals.drain_store_on_exit(&store, stop.is_some()).await;
            crate::stop_signals::exit_if_stopped(stop);
            outcome?;
        }
    }
    println!("{verb} {session}");
    Ok(())
}

async fn update_through_server(
    url: &str,
    session: SessionId,
    archived: bool,
) -> anyhow::Result<()> {
    hya_api::sdk::Sdk::for_local_daemon(url.trim_end_matches('/'), "")?
        .update_session(hya_api::v2::UpdateSessionRequest {
            session: session.to_string(),
            archived: Some(archived),
            ..Default::default()
        })
        .await
        .map_err(|error| match error {
            hya_api::sdk::SdkError::Api { message, .. } => anyhow::anyhow!("{message}: {session}"),
            error => anyhow::Error::new(error).context(format!("reach the hya server at {url}")),
        })?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use crate::store::SessionStore;
    use hya_native_v3_wire::domain::{AgentName, Event, ModelRef};

    use super::*;

    fn listed_ids(rendered: &str) -> Vec<String> {
        rendered
            .lines()
            .filter(|line| line.starts_with("hysec_"))
            .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
            .collect()
    }

    async fn seed(store: &SessionStore, parent: Option<SessionId>) -> SessionId {
        let session = SessionId::new();
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent,
                    agent: AgentName::new("hya-main"),
                    model: ModelRef::new("fake"),
                    workdir: "/tmp".into(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                },
            )
            .await
            .unwrap();
        session
    }

    #[tokio::test]
    async fn render_list_filters_archived_children_and_orders_by_creation_then_id() {
        let dir = std::env::temp_dir().join(format!("hya-sessions-unit-{}", SessionId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sessions.db");
        let db_str = db.to_str().unwrap();

        let store = SessionStore::connect(db_str).await.unwrap();
        let empty = render_list(db_str, Listing::Active).await.unwrap();
        assert_eq!(empty, format!("no sessions found in {db_str}\n"));
        assert_eq!(
            render_list(db_str, Listing::Archived).await.unwrap(),
            format!("no archived sessions found in {db_str}\n")
        );

        let kept = seed(&store, None).await;
        let parked = seed(&store, None).await;
        let child = seed(&store, Some(parked)).await;
        let parked_proj = store.read_projection_shared(parked).await.unwrap();
        let archive_event = session_archive_event(&parked_proj, true, 1_700_000_000_000)
            .unwrap()
            .unwrap();
        drop(parked_proj);
        store.append_event(parked, &archive_event).await.unwrap();
        store
            .append_event(
                kept,
                &Event::SessionTitled {
                    session: kept,
                    title: "updated".into(),
                },
            )
            .await
            .unwrap();
        drop(store);

        assert_eq!(
            listed_ids(&render_list(db_str, Listing::Active).await.unwrap()),
            vec![kept.to_string()]
        );
        let archived = render_list(db_str, Listing::Archived).await.unwrap();
        assert_eq!(listed_ids(&archived), vec![parked.to_string()]);
        assert!(archived.contains("archived_ms=1700000000000"), "{archived}");
        let all = listed_ids(&render_list(db_str, Listing::All).await.unwrap());
        assert!(
            all.contains(&kept.to_string())
                && all.contains(&parked.to_string())
                && all.contains(&child.to_string()),
            "{all:?}"
        );

        let missing = dir.join("does-not-exist.db");
        assert!(
            render_list(missing.to_str().unwrap(), Listing::Active)
                .await
                .is_err()
        );
        assert!(!missing.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
