//! What a session used, as bundles and plugins read it.
use std::collections::BTreeMap;

use crate::CoreError;
use futures::future::BoxFuture;
use hya_domain::domain::{
    AgentName, ModelRef, OutputSplit, SessionId, SessionUsage, UsagePurpose, UsageTotals,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageScope {
    Session,
    #[default]
    Tree,
    Root,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageTotalsReport {
    #[serde(flatten)]
    pub totals: UsageTotals,
    pub split: OutputSplit,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageReport {
    pub by_model: BTreeMap<ModelRef, UsageTotalsReport>,
    pub by_purpose: BTreeMap<UsagePurpose, UsageTotalsReport>,
    pub total: UsageTotalsReport,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionUsageRow {
    pub session: SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub usage: UsageReport,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionUsageReport {
    pub session: SessionId,
    pub scope: UsageScope,
    pub root: SessionId,
    pub sessions: Vec<SessionUsageRow>,
    pub total: UsageReport,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}
impl From<UsageTotals> for UsageTotalsReport {
    fn from(totals: UsageTotals) -> Self {
        Self {
            totals,
            split: totals.output_split(),
        }
    }
}

impl From<&SessionUsage> for UsageReport {
    fn from(u: &SessionUsage) -> Self {
        let by_model = u.by_model.iter().map(|(m, t)| (m.clone(), (*t).into()));
        let by_purpose = u.by_purpose.iter().map(|(p, t)| (*p, (*t).into()));
        Self {
            by_model: by_model.collect(),
            by_purpose: by_purpose.collect(),
            total: u.total().into(),
        }
    }
}

pub trait HostSessionReads: Send + Sync {
    fn session_usage<'a>(
        &'a self,
        session: SessionId,
        scope: UsageScope,
    ) -> BoxFuture<'a, Result<SessionUsageReport, CoreError>>;
}
