use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
};

use futures::future::BoxFuture;
pub use hya_native_v3_wire::domain::hook_matcher::glob_match;
pub use hya_native_v3_wire::domain::tool_error::{Action, PermissionError, Resource};
use hya_native_v3_wire::domain::{MessageId, PermissionRequestId, SessionId, ToolCallId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use tokio::sync::{Mutex, mpsc, oneshot};

#[doc(hidden)]
pub mod batch;
mod policy;
pub use policy::{
    ParsedRule, PermissionPolicy, PermissionRuleError, PermissionRuleSpec, ProjectTrust,
    ProjectTrustStatus, format_rule_for_grant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Allow = 0,
    Ask = 1,
    Deny = 2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum PermissionModel {
    Allow = 0,
    #[default]
    Default = 1,
    Strict = 2,
    Danger = 3,
    #[serde(alias = "acceptEdits", alias = "auto_edits")]
    AcceptEdits = 4,
    Plan = 5,
    #[serde(alias = "dontAsk")]
    DontAsk = 6,
    #[serde(alias = "bypassPermissions", alias = "yolo")]
    Bypass = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionTarget {
    Tool,
    Mcp,
    Command,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExactSubject {
    pub target: PermissionTarget,
    pub value: String,
}
#[derive(Clone, Debug)]
pub struct Invocation {
    pub(crate) subjects: Vec<ExactSubject>,
    pub(crate) primary: ExactSubject,
    pub(crate) fallback: Mode,
    pub(crate) resource: Option<(Action, Resource)>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationDecision {
    pub mode: Mode,
    pub subject: ExactSubject,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct InvocationPolicy {
    pub(crate) model: PermissionModel,
}
#[derive(Clone, Debug)]
pub struct Rule {
    pub action: Action,
    pub resource_pattern: String,
    pub mode: Mode,
}
#[derive(Clone, Debug, Default)]
pub struct PermissionRules {
    pub rules: Vec<Rule>,
}
pub struct AskRequest {
    pub id: PermissionRequestId,
    pub session: Option<SessionId>,
    pub message_id: Option<MessageId>,
    pub call_id: Option<ToolCallId>,
    pub action: Action,
    pub resource: Resource,
    pub remember: RememberScope,
    pub reply: oneshot::Sender<Decision>,
}
#[derive(Clone)]
pub struct PermissionPlane {
    pub(crate) snapshot: Arc<PermissionRules>,
    pub(crate) persistent: Arc<Mutex<PermissionRules>>,
    pub(crate) invocation_policy: Option<Arc<InvocationPolicy>>,
    pub(crate) policy: Option<Arc<RwLock<Arc<PolicyBackend>>>>,
    policy_model: Option<PermissionModel>,
    pub(crate) permission_workdir: Option<PathBuf>,
    pub(crate) approved_resource: Option<(Arc<PolicyBackend>, Action, Resource)>,
    pub(crate) invoked_operation: Option<Action>,
    pub(crate) native_grants: Arc<Mutex<HashSet<ExactSubject>>>,
    pub(crate) scoped: Arc<Mutex<HashMap<GrantScope, PermissionRules>>>,
    grant_scope: Option<GrantScope>,
    pub(crate) asks: mpsc::UnboundedSender<AskRequest>,
    pub(crate) session: Option<SessionId>,
    pub(crate) message_id: Option<MessageId>,
    pub(crate) call_id: Option<ToolCallId>,
    pub(crate) call_grant: bool,
    own_call: bool,
    pub(crate) interceptor: Option<Arc<dyn PermissionInterceptor>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Reject { feedback: Option<String> },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RememberScope {
    LegacyAction,
    Exact(ExactSubject),
    Scoped {
        pattern: String,
        scope: Option<GrantScope>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GrantScope {
    Project(String),
    Session(SessionId),
}
pub(crate) enum PolicyBackend {
    Static(Arc<PermissionPolicy>),
    Snapshot(Arc<batch::CompiledPermissionSnapshot>),
    Live {
        current: batch::PolicyView,
        generation: u64,
        resources: SmallVec<[(Action, Resource); 2]>,
        legacy_call_grant: bool,
    },
}

impl PermissionModel {
    pub fn from_label(l: &str) -> Option<Self> {
        Some(match l {
            "default" => Self::Default,
            "accept_edits" | "acceptEdits" | "auto_edits" => Self::AcceptEdits,
            "plan" => Self::Plan,
            "dont_ask" | "dontAsk" => Self::DontAsk,
            "bypass" | "bypassPermissions" | "yolo" => Self::Bypass,
            "allow" => Self::Allow,
            "strict" => Self::Strict,
            "danger" => Self::Danger,
            _ => return None,
        })
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "accept_edits",
            Self::Plan => "plan",
            Self::DontAsk => "dont_ask",
            Self::Bypass => "bypass",
            Self::Allow => "allow",
            Self::Strict => "strict",
            Self::Danger => "danger",
        }
    }
    pub(crate) fn resolve_ask(self) -> Mode {
        match self {
            Self::Bypass | Self::Danger => Mode::Allow,
            Self::DontAsk => Mode::Deny,
            _ => Mode::Ask,
        }
    }
    pub(crate) fn fallback(self, read_only: bool, file_edit: bool) -> Mode {
        if self == Self::Allow
            || (self != Self::Strict && (read_only || (self == Self::AcceptEdits && file_edit)))
        {
            Mode::Allow
        } else {
            self.resolve_ask()
        }
    }
}

impl ExactSubject {
    pub fn new(target: PermissionTarget, value: impl Into<String>) -> Self {
        Self {
            target,
            value: value.into(),
        }
    }
    pub(crate) fn permission(&self) -> (Action, Resource) {
        match self.target {
            PermissionTarget::Tool => (Action::Tool, Resource::Tool(self.value.clone())),
            PermissionTarget::Mcp => (Action::Mcp, Resource::Command(self.value.clone())),
            PermissionTarget::Command => (Action::Bash, Resource::Command(self.value.clone())),
        }
    }
}

impl Invocation {
    pub fn tool(name: impl Into<String>, fallback: Mode) -> Self {
        let primary = ExactSubject::new(PermissionTarget::Tool, name);
        Self {
            subjects: vec![primary.clone()],
            primary,
            fallback,
            resource: None,
        }
    }
    pub fn mcp(name: impl Into<String>) -> Self {
        let primary = ExactSubject::new(PermissionTarget::Mcp, name);
        Self {
            subjects: vec![primary.clone()],
            primary,
            fallback: Mode::Ask,
            resource: None,
        }
    }
    pub fn command(tool: impl Into<String>, cmd: impl Into<String>) -> Self {
        let primary = ExactSubject::new(PermissionTarget::Command, cmd);
        Self {
            subjects: vec![
                ExactSubject::new(PermissionTarget::Tool, tool),
                primary.clone(),
            ],
            primary,
            fallback: Mode::Ask,
            resource: None,
        }
    }
    pub fn with_resource(mut self, a: Action, r: Resource) -> Self {
        self.resource = Some((a, r));
        self
    }
    pub(crate) fn permission(&self) -> (Action, Resource) {
        self.resource
            .clone()
            .unwrap_or_else(|| self.primary.permission())
    }
    pub(crate) fn operation(&self) -> Option<Action> {
        if let Some((a, _)) = &self.resource {
            return Some(a.clone());
        }
        if self.primary.target != PermissionTarget::Tool {
            return Some(self.primary.permission().0);
        }
        Some(match self.primary.value.as_str() {
            "bash" => Action::Bash,
            "read" => Action::Read,
            "grep" => Action::Grep,
            "edit" => Action::Edit,
            "write" => Action::custom("write"),
            "skill" => Action::Skill,
            "webfetch" => Action::WebFetch,
            "websearch" => Action::WebSearch,
            _ => return None,
        })
    }
}

impl InvocationPolicy {
    getters! { pub fn model -> PermissionModel: |s| s.model; }
    withers! { with_model(m: PermissionModel) => model; }
    pub fn evaluate(&self, inv: &Invocation) -> InvocationDecision {
        let mode = match self.model {
            PermissionModel::Allow | PermissionModel::Danger => Mode::Allow,
            PermissionModel::Strict => Mode::Ask,
            PermissionModel::Default => inv.fallback,
            m => m.fallback(
                inv.fallback == Mode::Allow,
                inv.operation()
                    .is_some_and(|a| a == Action::Edit || a.as_str() == "write"),
            ),
        };
        InvocationDecision {
            mode,
            subject: inv.primary.clone(),
        }
    }
}

impl Rule {
    pub fn new(action: Action, resource_pattern: impl Into<String>, mode: Mode) -> Self {
        Self {
            action,
            resource_pattern: resource_pattern.into(),
            mode,
        }
    }
}

impl PermissionRules {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }
    pub fn evaluate(&self, a: Action, r: &Resource) -> Mode {
        let t = r.pattern();
        self.rules
            .iter()
            .filter(|x| x.action == a && glob_match(&x.resource_pattern, &t))
            .fold(Mode::Ask, |_, x| x.mode)
    }
    pub(crate) fn grants(&self, a: Action, r: &Resource) -> bool {
        self.matching_grant(&a, r).is_some()
    }
    pub(crate) fn matching_grant(&self, a: &Action, r: &Resource) -> Option<&Rule> {
        let t = r.pattern();
        self.rules.iter().find(|x| {
            &x.action == a
                && x.mode == Mode::Allow
                && if *a == Action::ExternalDirectory {
                    external_directory_grant_matches(&x.resource_pattern, &t)
                } else {
                    glob_match(&x.resource_pattern, &t)
                }
        })
    }
    pub fn derive_child(&self, extra: Vec<Rule>) -> PermissionRules {
        let mut rules = self.rules.clone();
        rules.extend(extra);
        PermissionRules { rules }
    }
}

pub fn external_directory_grant_matches(p: &str, t: &str) -> bool {
    p == "*" || grant_directory(p) == grant_directory(t)
}
pub(crate) fn grant_directory(p: &str) -> &str {
    match p.strip_suffix("/*") {
        Some("") => "/",
        Some(d) => d,
        None => p,
    }
}

impl RememberScope {
    pub fn pattern(&self) -> &str {
        match self {
            Self::LegacyAction => "*",
            Self::Exact(s) => &s.value,
            Self::Scoped { pattern, .. } => pattern,
        }
    }
}

pub trait PermissionInterceptor: Send + Sync {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        None
    }
    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>>;
}

impl PolicyBackend {
    fn default_mode(&self) -> PermissionModel {
        match self {
            Self::Static(p) => p.default_mode(),
            Self::Snapshot(s) => s.mode,
            Self::Live { current, .. } => current().1.invocation_model().unwrap_or_default(),
        }
    }
    fn invocation_decision(
        &self,
        m: PermissionModel,
        inv: &Invocation,
        wd: Option<&Path>,
    ) -> InvocationDecision {
        match self {
            Self::Static(p) => p.invocation_decision(m, inv, wd),
            Self::Snapshot(s) => s.invocation_decision(inv, wd),
            Self::Live { current, .. } => current().1.evaluate_invocation(inv),
        }
    }
    fn resource_rule(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        wd: Option<&Path>,
    ) -> Option<Mode> {
        match self {
            Self::Static(p) => p.resource_rule(m, a, r, wd),
            Self::Snapshot(s) => Some(s.resource_decision(a, r, wd)),
            Self::Live {
                current,
                generation,
                resources,
                legacy_call_grant,
            } => batch::live_resource_rule(
                current,
                *generation,
                resources,
                *legacy_call_grant,
                a,
                r,
                wd,
            ),
        }
    }
    fn resource_fallback(&self, m: PermissionModel, a: &Action, r: &Resource) -> Mode {
        match self {
            Self::Static(p) => p.resource_fallback(m, a, r),
            Self::Snapshot(_) => m.fallback(
                matches!(a, Action::Read | Action::Grep | Action::Glob),
                *a == Action::Edit || a.as_str() == "write",
            ),
            Self::Live { current, .. } => {
                let (_, pl) = current();
                pl.current_policy().map_or(Mode::Ask, |b| {
                    b.resource_fallback(pl.active_model(&b), a, r)
                })
            }
        }
    }
    fn combined_resource(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        inv: Option<&Invocation>,
        wd: Option<&Path>,
    ) -> Mode {
        match self {
            Self::Static(p) => p.combined_resource(m, a, r, inv, wd),
            Self::Snapshot(s) => s.combined_resource(a, r, inv, wd),
            Self::Live { current, .. } => batch::live_combined_resource(current, a, r, inv, wd),
        }
    }
    fn semantic_spec_json(&self) -> Option<Vec<u8>> {
        match self {
            Self::Static(p) => serde_json::to_vec(&p.spec).ok(),
            Self::Snapshot(s) => serde_json::to_vec(&s.policy.spec).ok(),
            Self::Live { current, .. } => current().1.current_policy()?.semantic_spec_json(),
        }
    }
    fn additional_directories(&self) -> &[PathBuf] {
        match self {
            Self::Static(p) => &p.additional_directories,
            Self::Snapshot(s) => &s.external_dirs,
            Self::Live { .. } => &[],
        }
    }
}

struct ChainInterceptor(
    Arc<dyn PermissionInterceptor>,
    Arc<dyn PermissionInterceptor>,
);
impl PermissionInterceptor for ChainInterceptor {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut b = b"hya.permission.interceptor-chain/v1".to_vec();
        append_bytes(&mut b, &self.0.semantic_identity_v1()?)?;
        append_bytes(&mut b, &self.1.semantic_identity_v1()?)?;
        Some(Sha256::digest(b).into())
    }
    fn intercept<'a>(
        &'a self,
        s: Option<SessionId>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            match self.0.intercept(s, a.clone(), r).await {
                Some(d) => Some(d),
                None => self.1.intercept(s, a, r).await,
            }
        })
    }
}

impl PermissionPlane {
    pub fn new(rules: PermissionRules) -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        Self::new_inner(rules, None)
    }
    pub fn new_with_policy(
        rules: PermissionRules,
        policy: InvocationPolicy,
    ) -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        Self::new_inner(rules, Some(policy))
    }
    fn new_inner(
        rules: PermissionRules,
        ip: Option<InvocationPolicy>,
    ) -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        let (asks, rx) = mpsc::unbounded_channel();
        let plane = Self {
            snapshot: Arc::new(rules),
            persistent: Arc::default(),
            invocation_policy: ip.map(Arc::new),
            policy: None,
            policy_model: None,
            permission_workdir: None,
            approved_resource: None,
            invoked_operation: None,
            native_grants: Arc::default(),
            scoped: Arc::default(),
            grant_scope: None,
            asks,
            session: None,
            message_id: None,
            call_id: None,
            call_grant: false,
            own_call: false,
            interceptor: None,
        };
        (plane, rx)
    }
    clone_setters! {
        pub(crate) fn with_backend(b: Arc<PolicyBackend>) { policy = Some(Arc::new(RwLock::new(b))); policy_model = None; approved_resource = None; invoked_operation = None; call_grant = false; }
        pub fn with_permission_workdir(wd: PathBuf) { permission_workdir = Some(wd); }
        pub fn for_session(s: SessionId) { session = Some(s); }
        pub fn with_grant_scope(s: GrantScope) { grant_scope = Some(s); }
        pub fn approving_own_call() { own_call = true; }
        pub fn for_tool_call(m: MessageId, c: ToolCallId) { message_id = Some(m); call_id = Some(c); }
        pub(crate) fn authorized() { call_grant = true; }
    }
    getters! {
        pub fn has_policy -> bool: |s| s.policy.is_some();
        pub(crate) fn current_policy -> Option<Arc<PolicyBackend>>: |s| s.policy.as_ref().map(|x| x.read().unwrap_or_else(PoisonError::into_inner).clone());
        pub fn invocation_model -> Option<PermissionModel>: |s| s.current_policy().map(|p| s.active_model(&p)).or_else(|| s.invocation_policy.as_ref().map(|p| p.model));
        pub fn grant_scope -> Option<GrantScope>: |s| s.grant_scope.clone().or_else(|| s.session.map(GrantScope::Session));
    }
    pub fn with_policy(&self, policy: PermissionPolicy) -> Self {
        self.with_backend(Arc::new(PolicyBackend::Static(Arc::new(policy))))
    }
    pub fn replace_policy(&self, policy: PermissionPolicy) {
        let Some(slot) = &self.policy else {
            panic!("install a permission policy before replacing it");
        };
        *slot.write().unwrap_or_else(PoisonError::into_inner) =
            Arc::new(PolicyBackend::Static(Arc::new(policy)));
    }
    pub(crate) fn active_model(&self, b: &PolicyBackend) -> PermissionModel {
        self.policy_model.unwrap_or_else(|| b.default_mode())
    }
    pub fn evaluate_invocation(&self, inv: &Invocation) -> InvocationDecision {
        if let Some(p) = self.current_policy() {
            p.invocation_decision(
                self.active_model(&p),
                inv,
                self.permission_workdir.as_deref(),
            )
        } else if let Some(p) = &self.invocation_policy {
            p.evaluate(inv)
        } else {
            InvocationDecision {
                mode: Mode::Allow,
                subject: inv.primary.clone(),
            }
        }
    }
    pub fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut b = b"hya.permission.semantic-identity/v1".to_vec();
        append_count(&mut b, self.snapshot.rules.len())?;
        for r in &self.snapshot.rules {
            append_action(&mut b, &r.action)?;
            append_bytes(&mut b, r.resource_pattern.as_bytes())?;
            b.push(r.mode as u8);
        }
        match self.invocation_policy.as_deref() {
            None => b.push(0),
            Some(p) => {
                b.extend([1, p.model as u8]);
                append_count(&mut b, 0)?;
            }
        }
        if let Some(p) = self.current_policy() {
            append_bytes(&mut b, b"hya.permission.project-policy/v1")?;
            append_bytes(&mut b, &p.semantic_spec_json()?)?;
            b.push(self.active_model(&p) as u8);
            let dirs = p.additional_directories();
            append_count(&mut b, dirs.len())?;
            for d in dirs {
                append_bytes(&mut b, d.as_os_str().as_encoded_bytes())?;
            }
            append_bytes(
                &mut b,
                self.permission_workdir
                    .as_deref()
                    .map_or(b"", |d| d.as_os_str().as_encoded_bytes()),
            )?;
        }
        match self.interceptor.as_deref() {
            None => b.push(0),
            Some(i) => {
                b.push(1);
                append_bytes(&mut b, &i.semantic_identity_v1()?)?;
            }
        }
        Some(Sha256::digest(b).into())
    }
    pub fn with_interceptor(mut self, i: Arc<dyn PermissionInterceptor>) -> Self {
        self.interceptor = Some(i);
        self
    }
    pub fn prepend_interceptor(mut self, first: Arc<dyn PermissionInterceptor>) -> Self {
        self.interceptor = Some(self.interceptor.take().map_or(first.clone(), |next| {
            Arc::new(ChainInterceptor(first, next))
        }));
        self
    }
    pub fn append_interceptor(mut self, next: Arc<dyn PermissionInterceptor>) -> Self {
        self.interceptor = Some(self.interceptor.take().map_or(next.clone(), |first| {
            Arc::new(ChainInterceptor(first, next))
        }));
        self
    }
    pub fn with_invocation_model(&self, model: PermissionModel) -> Self {
        let mut p = self.clone();
        if self.policy.is_some() {
            p.policy_model = Some(model);
        } else if p.invocation_model() != Some(model) {
            p.invocation_policy = Some(Arc::new(
                self.invocation_policy
                    .as_deref()
                    .cloned()
                    .unwrap_or_default()
                    .with_model(model),
            ));
        }
        p
    }
    pub async fn grant_scoped(&self, scope: GrantScope, action: Action, pattern: &str) {
        push_allow(
            &mut self.scoped.lock().await.entry(scope).or_default().rules,
            action,
            pattern,
        );
    }
    pub async fn revoke_scoped(&self, scope: &GrantScope, action: Action, pattern: &str) {
        let mut sc = self.scoped.lock().await;
        if let Some(r) = sc.get_mut(scope) {
            remove_allow(&mut r.rules, &action, pattern);
            if r.rules.is_empty() {
                sc.remove(scope);
            }
        }
    }
    pub(crate) fn approves_own(&self, a: &Action) -> bool {
        self.own_call && matches!(a, Action::Bash | Action::Tool)
    }
    pub fn with_snapshot_rules(&self, extra: Vec<Rule>) -> Self {
        let mut p = self.clone();
        if !extra.is_empty() {
            p.snapshot = Arc::new(self.snapshot.derive_child(extra));
        }
        p
    }
    pub async fn authorize(&self, inv: &Invocation) -> Result<Self, PermissionError> {
        if let Some(policy) = self.current_policy() {
            let (m, (a, r)) = (self.active_model(&policy), inv.permission());
            let d = policy.invocation_decision(m, inv, self.permission_workdir.as_deref());
            self.enforce_policy_decision(m, d.mode, a.clone(), r.clone())
                .await?;
            let mut p = self.authorized();
            p.invoked_operation = inv.operation();
            p.approved_resource = Some((policy, a, r));
            return Ok(p);
        }
        let Some(policy) = &self.invocation_policy else {
            return Ok(self.clone());
        };
        let d = policy.evaluate(inv);
        let (a, r) = d.subject.permission();
        match d.mode {
            Mode::Allow => Ok(self.authorized()),
            Mode::Deny => Err(denied(a, r, None)),
            Mode::Ask => {
                if !self.native_grants.lock().await.contains(&d.subject) && !self.approves_own(&a) {
                    self.intercept_or_ask(a, r, RememberScope::Exact(d.subject))
                        .await?;
                }
                Ok(self.authorized())
            }
        }
    }
    pub async fn grant_saved(&self, a: Action, pat: &str) {
        match saved_subject(&a, pat) {
            Some(s) => {
                self.native_grants.lock().await.insert(s);
            }
            None => push_allow(&mut self.persistent.lock().await.rules, a, pat),
        }
    }
    pub async fn revoke_saved(&self, a: Action, pat: &str) {
        match saved_subject(&a, pat) {
            Some(s) => {
                self.native_grants.lock().await.remove(&s);
            }
            None => remove_allow(&mut self.persistent.lock().await.rules, &a, pat),
        }
    }
    pub(crate) async fn enforce_policy_decision(
        &self,
        m: PermissionModel,
        mode: Mode,
        a: Action,
        r: Resource,
    ) -> Result<(), PermissionError> {
        match mode {
            Mode::Allow => Ok(()),
            Mode::Deny => Err(denied(a, r, None)),
            Mode::Ask if self.approves_own(&a) && m != PermissionModel::DontAsk => Ok(()),
            Mode::Ask => {
                let rem = RememberScope::Scoped {
                    pattern: r.pattern(),
                    scope: self.grant_scope(),
                };
                self.intercept_or_ask(a, r, rem).await
            }
        }
    }
    async fn intercept_or_ask(
        &self,
        a: Action,
        r: Resource,
        rem: RememberScope,
    ) -> Result<(), PermissionError> {
        if let Some(i) = &self.interceptor
            && let Some(d) = i.intercept(self.session, a.clone(), &r).await
        {
            return self.apply_decision(a, r, rem, d).await;
        }
        let (reply, rx) = oneshot::channel();
        let req = AskRequest {
            id: PermissionRequestId::new(),
            session: self.session,
            message_id: self.message_id,
            call_id: self.call_id,
            action: a.clone(),
            resource: r.clone(),
            remember: rem.clone(),
            reply,
        };
        self.asks
            .send(req)
            .map_err(|_| PermissionError::Unavailable)?;
        let d = rx.await.map_err(|_| PermissionError::Unavailable)?;
        self.apply_decision(a, r, rem, d).await
    }
    pub(crate) fn resource_mode_with_policy(
        &self,
        policy: &Arc<PolicyBackend>,
        a: &Action,
        r: &Resource,
        check_own: bool,
    ) -> Mode {
        let (m, wd) = (
            self.active_model(policy),
            self.permission_workdir.as_deref(),
        );
        let app = self.approved_resource.as_ref().is_some_and(|(ap, aa, ar)| {
            Arc::ptr_eq(ap, policy) && aa == a && same_resource(ar, r, wd)
        });
        let own = check_own && self.approves_own(a) && m != PermissionModel::DontAsk;
        match policy.resource_rule(m, a, r, wd) {
            Some(Mode::Ask) if app || own => Mode::Allow,
            Some(mode) => mode,
            None if app || self.snapshot.grants(a.clone(), r) || own => Mode::Allow,
            None => policy.resource_fallback(m, a, r),
        }
    }
    fn resource_action(&self, a: Action) -> Action {
        if a == Action::Edit
            && self
                .invoked_operation
                .as_ref()
                .is_some_and(|x| x.as_str() == "write")
        {
            Action::custom("write")
        } else {
            a
        }
    }
    pub(crate) fn eval_legacy(&self, a: &Action, r: &Resource, allow_extra: bool) -> Mode {
        let m = self.invocation_policy.as_ref().map(|p| p.model);
        if m == Some(PermissionModel::Danger) {
            return Mode::Allow;
        }
        match self.snapshot.evaluate(a.clone(), r) {
            Mode::Ask if m == Some(PermissionModel::Allow) || allow_extra => Mode::Allow,
            mode => mode,
        }
    }
    async fn resource_mode(&self, a: &Action, r: &Resource) -> Mode {
        if let Some(p) = self.current_policy() {
            return self.resource_mode_with_policy(&p, a, r, true);
        }
        let m = self.eval_legacy(
            a,
            r,
            (self.call_grant && *a != Action::ExternalDirectory) || self.approves_own(a),
        );
        if m != Mode::Ask {
            return m;
        }
        if self.persistent.lock().await.grants(a.clone(), r)
            || match self.grant_scope() {
                Some(s) => self
                    .scoped
                    .lock()
                    .await
                    .get(&s)
                    .is_some_and(|x| x.grants(a.clone(), r)),
                None => false,
            }
        {
            Mode::Allow
        } else {
            Mode::Ask
        }
    }
    pub async fn is_resource_allowed(&self, a: Action, r: &Resource) -> bool {
        self.resource_mode(&self.resource_action(a), r).await == Mode::Allow
    }
    pub async fn assert(&self, a: Action, r: Resource) -> Result<(), PermissionError> {
        let (pol, a) = (self.current_policy(), self.resource_action(a));
        let mode = self.resource_mode(&a, &r).await;
        if let Some(p) = pol {
            return self
                .enforce_policy_decision(self.active_model(&p), mode, a, r)
                .await;
        }
        match mode {
            Mode::Allow => Ok(()),
            Mode::Deny => Err(denied(a, r, None)),
            Mode::Ask => {
                let rem = if a == Action::ExternalDirectory {
                    RememberScope::Scoped {
                        pattern: r.pattern(),
                        scope: self.grant_scope(),
                    }
                } else {
                    RememberScope::LegacyAction
                };
                self.intercept_or_ask(a, r, rem).await
            }
        }
    }
    pub async fn check_non_interactive(
        &self,
        a: Action,
        r: &Resource,
        inv: Option<&Invocation>,
    ) -> Result<(), PermissionError> {
        if let Some(p) = self.current_policy() {
            let mode = p.combined_resource(
                self.active_model(&p),
                &a,
                r,
                inv,
                self.permission_workdir.as_deref(),
            );
            return if mode == Mode::Allow {
                Ok(())
            } else {
                Err(denied(a, r.clone(), None))
            };
        }
        match self.eval_legacy(&a, r, false) {
            Mode::Allow => return Ok(()),
            Mode::Deny => return Err(denied(a, r.clone(), None)),
            Mode::Ask => {}
        }
        let need = || {
            Err(denied(
                a.clone(),
                r.clone(),
                Some("permission requires interactive approval or an explicit allow rule".into()),
            ))
        };
        if let Some(p) = &self.invocation_policy
            && let Some(inv) = inv
        {
            let d = p.evaluate(inv);
            return match d.mode {
                Mode::Allow => Ok(()),
                Mode::Deny => Err(denied(a, r.clone(), None)),
                Mode::Ask
                    if self.native_grants.lock().await.contains(&d.subject)
                        || self.persistent.lock().await.grants(a.clone(), r) =>
                {
                    Ok(())
                }
                Mode::Ask => need(),
            };
        }
        if self.persistent.lock().await.grants(a.clone(), r) {
            Ok(())
        } else {
            need()
        }
    }
    pub(crate) async fn apply_decision(
        &self,
        a: Action,
        r: Resource,
        rem: RememberScope,
        d: Decision,
    ) -> Result<(), PermissionError> {
        match d {
            Decision::AllowOnce => Ok(()),
            Decision::AllowAlways if self.policy.is_some() => Ok(()),
            Decision::AllowAlways => {
                match rem {
                    RememberScope::LegacyAction => self
                        .persistent
                        .lock()
                        .await
                        .rules
                        .push(Rule::new(a, "*", Mode::Allow)),
                    RememberScope::Exact(s) => {
                        self.native_grants.lock().await.insert(s);
                    }
                    RememberScope::Scoped {
                        pattern,
                        scope: Some(sc),
                    } => self.grant_scoped(sc, a, &pattern).await,
                    RememberScope::Scoped {
                        pattern,
                        scope: None,
                    } => push_allow(&mut self.persistent.lock().await.rules, a, &pattern),
                }
                Ok(())
            }
            Decision::Reject { feedback } => Err(denied(a, r, feedback)),
        }
    }
}

pub(crate) fn same_resource(a: &Resource, b: &Resource, wd: Option<&Path>) -> bool {
    a == b
        || matches!((a, b, wd), (Resource::Path(x), Resource::Path(y), Some(w)) if crate::tool::path::resolve_file(w, x) == crate::tool::path::resolve_file(w, y))
}
pub(crate) fn denied(
    action: Action,
    resource: Resource,
    feedback: Option<String>,
) -> PermissionError {
    PermissionError::Denied {
        action,
        resource,
        feedback,
    }
}
fn push_allow(rules: &mut Vec<Rule>, a: Action, pat: &str) {
    if !rules
        .iter()
        .any(|r| r.action == a && r.resource_pattern == pat && r.mode == Mode::Allow)
    {
        rules.push(Rule::new(a, pat, Mode::Allow));
    }
}
fn remove_allow(rules: &mut Vec<Rule>, a: &Action, pat: &str) {
    rules.retain(|r| !(r.action == *a && r.resource_pattern == pat && r.mode == Mode::Allow));
}
pub(crate) fn saved_subject(a: &Action, pat: &str) -> Option<ExactSubject> {
    if pat == "*" {
        return None;
    }
    let t = match a {
        Action::Tool => PermissionTarget::Tool,
        Action::Mcp => PermissionTarget::Mcp,
        Action::Bash => PermissionTarget::Command,
        _ => return None,
    };
    Some(ExactSubject::new(t, pat))
}
fn append_count(b: &mut Vec<u8>, n: usize) -> Option<()> {
    b.extend_from_slice(&u64::try_from(n).ok()?.to_be_bytes());
    Some(())
}
fn append_bytes(b: &mut Vec<u8>, v: &[u8]) -> Option<()> {
    append_count(b, v.len())?;
    b.extend_from_slice(v);
    Some(())
}
fn append_action(b: &mut Vec<u8>, a: &Action) -> Option<()> {
    b.push(match a {
        Action::Tool => 0,
        Action::Read => 1,
        Action::Edit => 2,
        Action::Glob => 3,
        Action::Grep => 4,
        Action::Bash => 5,
        Action::Task => 6,
        Action::Mcp => 7,
        Action::WebFetch => 8,
        Action::WebSearch => 9,
        Action::TodoWrite => 10,
        Action::Skill => 11,
        Action::ExternalDirectory => 13,
        Action::Custom(n) => {
            b.push(14);
            return append_bytes(b, n.as_bytes());
        }
    });
    Some(())
}
