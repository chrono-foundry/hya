//! Channel templates: the `channels/<id>.yaml` assets a bundle ships, one
//! template per file, and their validation.

use std::collections::BTreeSet;

use hya_bundle::Bundle;
use serde::{Deserialize, Serialize};

/// Runtime channel topology represented by a declarative template.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelTemplateKind {
    /// One leader and its direct reports on the existing group broadcast pipe.
    Unit,
    /// The existing vertical direct-message pair between parent and child.
    ParentDm,
}

/// Participant topology role used by a channel template.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelParticipantRole {
    /// Leader of the unit that owns a group channel.
    UnitLeader,
    /// Direct reports in the unit that owns a group channel.
    DirectReports,
    /// Parent endpoint of a vertical DM.
    Parent,
    /// Child endpoint of a vertical DM.
    Child,
}

/// A local Agent definition or topology role selected by a channel template.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelParticipant {
    /// One Agent declared in the same Bundle.
    Agent {
        /// Manifest-local Agent id.
        agent: String,
    },
    /// A runtime topology role.
    Role {
        /// Role resolved when a concrete channel is created.
        role: ChannelParticipantRole,
    },
}

/// Capability ceiling declared by a channel template.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelCapability {
    /// Send ordinary mail through the channel.
    Send,
    /// Submit a terminal child report through the parent-child DM.
    Report,
    /// Surface unread channel mail as an in-turn steer.
    Steer,
    /// Deliver follow-up work after a member turn.
    FollowUp,
    /// Wake or deliver mail to resident members.
    ResidentMail,
}

/// Runtime hierarchy fence for a channel template.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelScope {
    /// A leader and its direct reports.
    Unit,
    /// One parent-child edge.
    Vertical,
}

/// Durable lifetime supported by the current event-sourced mailbox.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelRetention {
    /// Retain events for the lifetime of the team session, including archive/revival.
    TeamSession,
}

/// Policy template used to mint runtime channels later.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelTemplate {
    /// Stable bundle-local template id (the asset's file stem); never a
    /// runtime channel id.
    pub id: String,
    /// Supported runtime topology.
    pub kind: ChannelTemplateKind,
    /// Local Agent or topology-role selectors.
    pub participants: Vec<ChannelParticipant>,
    /// Restrictive capability ceiling. Empty denies every optional capability.
    #[serde(default)]
    pub capabilities: Vec<ChannelCapability>,
    /// Hierarchy boundary enforced by the runtime.
    pub scope: ChannelScope,
    /// Event retention contract.
    pub retention: ChannelRetention,
}

/// This bundle's own templates (`channels/<id>.yaml`, path and source).
const OWN_TEMPLATES: [(&str, &str); 2] = [
    (
        "channels/parent-dm-default.yaml",
        include_str!("../../../channels/parent-dm-default.yaml"),
    ),
    (
        "channels/unit-default.yaml",
        include_str!("../../../channels/unit-default.yaml"),
    ),
];

/// Parse and validate this bundle's own templates, which grant the trusted
/// default capabilities.
///
/// # Errors
/// A malformed or invalid template, naming its path.
pub fn own_templates() -> Result<Vec<ChannelTemplate>, String> {
    templates(
        crate::service::AGENT_CHANNELS_BUNDLE_ID,
        OWN_TEMPLATES,
        &BTreeSet::new(),
    )
}

/// Parse and validate the `channels/*.yaml` assets of `bundle`.
///
/// # Errors
/// A malformed or invalid template, naming the bundle and the path.
pub fn bundle_templates(bundle: &Bundle) -> Result<Vec<ChannelTemplate>, String> {
    let agents = bundle
        .agents()
        .iter()
        .map(|agent| agent.id.as_str())
        .collect();
    templates(
        &bundle.identity().id,
        bundle
            .extensions()
            .iter()
            .filter(|asset| is_template_path(&asset.source_path))
            .map(|asset| (asset.source_path.as_str(), asset.content.as_str())),
        &agents,
    )
}

fn is_template_path(path: &str) -> bool {
    path.strip_prefix("channels/")
        .and_then(|name| name.strip_suffix(".yaml"))
        .is_some_and(|stem| !stem.contains('/'))
}

/// Parse every `(path, source)` of `bundle_id` into one canonical template
/// list: sorted by id, at most one template per kind, each valid against
/// `local_agents`.
fn templates<'a>(
    bundle_id: &str,
    sources: impl IntoIterator<Item = (&'a str, &'a str)>,
    local_agents: &BTreeSet<&str>,
) -> Result<Vec<ChannelTemplate>, String> {
    let mut templates = Vec::new();
    for (path, source) in sources {
        let mut template: ChannelTemplate = serde_norway::from_str(source)
            .map_err(|error| format!("{bundle_id} `{path}`: {error}"))?;
        if path != format!("channels/{}.yaml", template.id) {
            return Err(format!(
                "{bundle_id} `{path}`: the template id `{}` must be the file name",
                template.id
            ));
        }
        template.participants.sort();
        template.capabilities.sort();
        templates.push(template);
    }
    templates.sort_by(|left, right| left.id.cmp(&right.id));
    let mut kinds = BTreeSet::new();
    for template in &templates {
        if !kinds.insert(template.kind) {
            return Err(format!(
                "{bundle_id}: more than one {:?} channel template",
                template.kind
            ));
        }
        if !is_valid(template, local_agents) {
            return Err(format!(
                "{bundle_id} `channels/{}.yaml`: invalid, duplicate, or unsupported channel template policy",
                template.id
            ));
        }
    }
    Ok(templates)
}

/// Whether a template with sorted participants and capabilities is valid:
/// a local id, distinct nonempty participants (local agents, or the roles of
/// its kind), distinct capabilities, and the scope of its kind.
fn is_valid(template: &ChannelTemplate, local_agents: &BTreeSet<&str>) -> bool {
    is_valid_local_id(&template.id)
        && !template.participants.is_empty()
        && is_strictly_ordered(&template.participants)
        && is_strictly_ordered(&template.capabilities)
        && template
            .participants
            .iter()
            .all(|participant| match participant {
                ChannelParticipant::Agent { agent } => local_agents.contains(agent.as_str()),
                ChannelParticipant::Role { role } => match template.kind {
                    ChannelTemplateKind::Unit => matches!(
                        role,
                        ChannelParticipantRole::UnitLeader | ChannelParticipantRole::DirectReports
                    ),
                    ChannelTemplateKind::ParentDm => matches!(
                        role,
                        ChannelParticipantRole::Parent | ChannelParticipantRole::Child
                    ),
                },
            })
        && matches!(
            (template.kind, template.scope),
            (ChannelTemplateKind::Unit, ChannelScope::Unit)
                | (ChannelTemplateKind::ParentDm, ChannelScope::Vertical)
        )
}

/// Whether `value` is a nonempty local id of ASCII lowercase letters, digits,
/// hyphens, and underscores.
fn is_valid_local_id(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

fn is_strictly_ordered<T: Ord>(values: &[T]) -> bool {
    values.windows(2).all(|pair| pair[0] < pair[1])
}
