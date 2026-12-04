mod permission;
mod question;
mod saved_permission;

pub(crate) use permission::{PermissionReply, PermissionRequestView, PermissionRequests};
pub(crate) use question::{QuestionRequestView, QuestionRequests};

#[derive(Clone)]
pub(crate) enum PendingEvent {
    PermissionRequested(PermissionRequestView),
    QuestionRequested(QuestionRequestView),
    SessionGrantChanged(crate::engine::engine::SessionGrantChange),
    Resolved {
        session: Option<hya_native_v3_wire::domain::SessionId>,
        id: String,
    },
}

pub(crate) use saved_permission::is_group_rule;
