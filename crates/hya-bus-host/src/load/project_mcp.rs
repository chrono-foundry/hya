//! MCP servers that a Project configures in `<root>/.hya/config.toml`. They serve
//! the sessions of that Project only.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use tokio::time::Instant;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use super::runtime_reconcile::{ResolveMcpSecrets, normalize_mcp, prepare_mcp};
use crate::plugin::child_io::io_tasks;
use crate::plugin::mcp::McpServerConfig;
use crate::{RuntimeSource, RuntimeSourceId};

/// A server that the Project adds, changes or turns off.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ProjectMcpServer {
    pub config: McpServerConfig,
    /// Where the process of a stdio server starts: the root that configures it.
    pub dir: Option<PathBuf>,
}

/// A start that runs until the server connects or fails, however many turns
/// wait for it or give up. It stops with the last reference to it.
type Starting = Shared<BoxFuture<'static, Result<RuntimeSource, String>>>;

enum State {
    Stopped,
    Starting { since: Instant, done: Starting },
    Running(Box<RuntimeSource>),
    Failed(String),
}

/// The servers of one Project, by name.
#[derive(Default)]
pub struct ProjectMcp {
    servers: BTreeMap<String, (ProjectMcpServer, State)>,
    unpublished: bool,
}

impl ProjectMcp {
    /// Use `servers`. One that is new or changed starts with the next [`start`],
    /// and one that is gone stops with its last user.
    ///
    /// [`start`]: Self::start
    pub fn configure(&mut self, servers: BTreeMap<String, ProjectMcpServer>) {
        let before = self.servers.len();
        self.servers.retain(|name, _| servers.contains_key(name));
        self.unpublished |= self.servers.len() != before;
        for (name, server) in servers {
            if self.servers.get(&name).is_none_or(|(s, _)| *s != server) {
                self.servers.insert(name, (server, State::Stopped));
                self.unpublished = true;
            }
        }
    }

    /// Start the servers that do not run, except those that failed. The result
    /// is every start in progress, for [`wait`].
    pub fn start(
        &mut self,
        resolve_secrets: ResolveMcpSecrets,
        tasks: Option<&TaskTracker>,
    ) -> Vec<(Instant, Starting)> {
        let mut starting = Vec::new();
        for (name, (server, state)) in &mut self.servers {
            let stopped = match state {
                State::Stopped => true,
                State::Running(source) => source.has_stopped(),
                State::Starting { .. } | State::Failed(_) => false,
            };
            if stopped && server.config.enabled != Some(false) {
                let (id, server) = (RuntimeSourceId::mcp(name), server.clone());
                let start = async move {
                    let config = resolve_secrets(normalize_mcp(server.config))?;
                    let started = prepare_mcp(id, config, server.dir).await;
                    started.map_err(|(_, error)| error)
                };
                let start = tokio::spawn(io_tasks::scope(tasks.cloned(), start));
                let start = AbortOnDropHandle::new(start);
                let done = async move { start.await.unwrap_or_else(|e| Err(e.to_string())) };
                *state = State::Starting {
                    since: Instant::now(),
                    done: done.boxed().shared(),
                };
            }
            if let State::Starting { since, done } = state {
                starting.push((*since, done.clone()));
            }
        }
        starting
    }

    /// Take over the starts that ended. Returns whether the servers differ from
    /// what was last [`published`](Self::published).
    pub fn settle(&mut self) -> bool {
        for (_, state) in self.servers.values_mut() {
            if let State::Starting { done, .. } = state
                && let Some(result) = done.clone().now_or_never()
            {
                *state = result.map_or_else(State::Failed, |s| State::Running(Box::new(s)));
                self.unpublished = true;
            }
        }
        self.unpublished
    }

    pub fn published(&mut self) {
        self.unpublished = false;
    }

    /// Let the next [`start`](Self::start) try the servers that failed again.
    pub fn retry_failed(&mut self) {
        for (_, state) in self.servers.values_mut() {
            if matches!(state, State::Failed(_)) {
                *state = State::Stopped;
            }
        }
    }

    #[must_use]
    pub fn sources(&self) -> Vec<RuntimeSource> {
        let states = self.servers.values().map(|(_, state)| state);
        let running = states.filter_map(|state| match state {
            State::Running(source) => Some((**source).clone()),
            _ => None,
        });
        running.collect()
    }

    /// Why servers did not start.
    #[must_use]
    pub fn errors(&self) -> Vec<String> {
        let failed = self.servers.iter().filter_map(|(name, (_, state))| {
            let State::Failed(error) = state else {
                return None;
            };
            Some(format!("project MCP server `{name}`: {error}"))
        });
        failed.collect()
    }

    /// The servers of the user that these stand in for.
    #[must_use]
    pub fn replaced(&self) -> BTreeSet<RuntimeSourceId> {
        self.servers.keys().map(RuntimeSourceId::mcp).collect()
    }
}

/// Wait until the `starting` servers connected or failed, for each no longer
/// than `limit` after it started.
pub async fn wait(starting: Vec<(Instant, Starting)>, limit: Option<Duration>) {
    let waits = starting.into_iter().map(|(since, done)| async move {
        match limit {
            Some(limit) => drop(tokio::time::timeout_at(since + limit, done).await),
            None => drop(done.await),
        }
    });
    futures::future::join_all(waits).await;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn silent(timeout_ms: u64) -> BTreeMap<String, ProjectMcpServer> {
        let config = McpServerConfig {
            command: vec!["sleep".into(), "60".into()],
            timeout_ms: Some(timeout_ms),
            ..McpServerConfig::default()
        };
        BTreeMap::from([("slow".into(), ProjectMcpServer { config, dir: None })])
    }

    #[tokio::test]
    async fn a_start_outlives_those_who_wait_and_a_failure_is_not_repeated() {
        let mut mcp = ProjectMcp::default();
        mcp.configure(silent(300));
        assert!(mcp.settle() && mcp.sources().is_empty());
        mcp.published();

        let first = mcp.start(Ok, None);
        let since = first[0].0;
        wait(first, Some(Duration::from_millis(20))).await;
        assert!(!mcp.settle(), "the server has more time than one turn");
        let second = mcp.start(Ok, None);
        assert_eq!(second[0].0, since, "the same start goes on");
        wait(second, None).await;
        assert!(mcp.settle());
        assert!(mcp.errors()[0].contains("`slow`"), "{:?}", mcp.errors());

        assert!(mcp.start(Ok, None).is_empty());
        mcp.retry_failed();
        assert_eq!(mcp.start(Ok, None).len(), 1);
    }
}
