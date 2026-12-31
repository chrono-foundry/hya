use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use crate::core_kernel::CoreError;
use crate::storage::UsageReader;
use futures::future::BoxFuture;
pub use hya_bus_host::{bundle_apis::*, usage::*};
use hya_domain::domain::{SessionId, SessionUsage};

pub(crate) const MAX_USAGE_REPORT_SESSIONS: usize = 512;

#[derive(Clone)]
pub struct StoreSessionReads(Arc<dyn UsageReader>);

impl StoreSessionReads {
    pub fn new(store: impl UsageReader + 'static) -> Self {
        Self(Arc::new(store))
    }
}

impl HostSessionReads for StoreSessionReads {
    fn session_usage<'a>(
        &'a self,
        s: SessionId,
        sc: UsageScope,
    ) -> BoxFuture<'a, Result<SessionUsageReport, CoreError>> {
        Box::pin(async move { session_usage_report(self.0.as_ref(), s, sc).await })
    }
}

pub async fn session_usage_report(
    store: &dyn UsageReader,
    session: SessionId,
    scope: UsageScope,
) -> Result<SessionUsageReport, CoreError> {
    if !store.session_exists(session).await? {
        return Err(CoreError::Invalid(format!("unknown session {session}")));
    }
    let mut root = session;
    if scope == UsageScope::Root {
        let mut seen = BTreeSet::from([session]);
        for _ in 0..MAX_USAGE_REPORT_SESSIONS {
            match store.read_projection_core(root).await?.session.parent {
                Some(p) if seen.insert(p) => root = p,
                _ => break,
            }
        }
    }
    let mut children: HashMap<SessionId, Vec<SessionId>> = HashMap::new();
    if scope != UsageScope::Session {
        for (s, p) in store.list_descendant_sessions(root).await? {
            children.entry(p).or_default().push(s);
        }
    }
    let mut q = VecDeque::from([root]);
    let mut seen = BTreeSet::from([root]);
    let (mut sessions, mut merged, mut truncated) = (Vec::new(), SessionUsage::default(), false);
    while let Some(cur) = q.pop_front() {
        if sessions.len() >= MAX_USAGE_REPORT_SESSIONS {
            truncated = true;
            break;
        }
        let proj = store.read_projection_core(cur).await?;
        let st = &proj.session;
        for &c in children.get(&cur).into_iter().flatten() {
            if seen.insert(c) {
                q.push_back(c);
            }
        }
        merged.merge(&st.usage);
        sessions.push(SessionUsageRow {
            session: cur,
            parent: st.parent,
            agent: st.agent.clone(),
            usage: (&st.usage).into(),
        });
    }
    Ok(SessionUsageReport {
        session,
        scope,
        root,
        sessions,
        total: (&merged).into(),
        truncated,
    })
}
