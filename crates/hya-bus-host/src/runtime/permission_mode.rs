use crate::tool::PermissionModel;

pub(crate) const BUILTIN_SOURCE: &str = "builtin";

pub use crate::tool::SessionPermissionMode;

macro_rules! mode_dto {
    ($(pub struct $n:ident { $(pub $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Clone, Debug, PartialEq, Eq)] pub struct $n { $(pub $f: $t),* })*
    };
}
mode_dto! {
    pub struct RuntimePermissionMode { pub id: String, pub title: String, pub description: String }
    pub struct PublishedPermissionMode { pub id: String, pub title: String, pub description: String, pub source: String }
}

pub fn builtin_permission_modes() -> Vec<PublishedPermissionMode> {
    PermissionModel::ALL
        .into_iter()
        .map(|m| {
            let (title, description) = match m {
                PermissionModel::Default => (
                    "Default",
                    "Allow workspace reads and ask for other actions.",
                ),
                PermissionModel::AcceptEdits => {
                    ("Accept edits", "Allow workspace reads, edits, and writes.")
                }
                PermissionModel::Plan => (
                    "Plan",
                    "Allow read-only analysis and require approval for mutations.",
                ),
                PermissionModel::DontAsk => ("Don't ask", "Reject actions that require prompting."),
                PermissionModel::Bypass => (
                    "Bypass",
                    "Skip permission prompts. Policy controls explicit denials.",
                ),
            };
            PublishedPermissionMode {
                id: m.as_str().into(),
                title: title.into(),
                description: description.into(),
                source: BUILTIN_SOURCE.into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_modes_are_the_five_builtins_or_bundle_modes() {
        let ids: Vec<_> = builtin_permission_modes()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            ["default", "accept_edits", "plan", "dont_ask", "bypass"]
        );
        for (label, m) in [
            ("manual", PermissionModel::Default),
            ("yolo", PermissionModel::Bypass),
            ("bypass", PermissionModel::Bypass),
            ("accept_edits", PermissionModel::AcceptEdits),
        ] {
            let parsed = SessionPermissionMode::parse(label);
            assert_eq!(parsed, Some(SessionPermissionMode::Builtin(m)), "{label}");
            assert_eq!(parsed.map(|p| p.as_wire()).as_deref(), Some(m.as_str()));
        }
        let b = SessionPermissionMode::parse("acme/approver/careful");
        assert_eq!(
            b,
            Some(SessionPermissionMode::Bundle {
                bundle: "acme/approver".into(),
                mode: "careful".into()
            })
        );
        assert_eq!(
            b.map(|m| m.as_wire()).as_deref(),
            Some("acme/approver/careful")
        );
        for bad in [
            "",
            "strict",
            "allow",
            "careful",
            "acme/",
            "acme/approver/",
            "/x/y",
        ] {
            assert_eq!(SessionPermissionMode::parse(bad), None, "{bad}");
        }
    }
}
