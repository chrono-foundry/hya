//! Which bundle serves a model protocol and its sign-in.

use std::collections::BTreeSet;

use hya_model::provider::{CORE_PROTOCOL, CORE_PROTOCOL_ALIASES};

use super::types::{ExecutionMode, MountNode, MountTopology, ScopeTier};
use crate::bundle::BUILTIN_MOUNT_PEER;

/// A model protocol that a bundle registers, with what follows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderClaim {
    pub protocol: String,
    pub aliases: Vec<String>,
    pub oauth: Option<String>,
}

/// The protocols that one bundle registers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderOffer {
    pub bundle: String,
    pub installed_at: i64,
    pub claims: Vec<ProviderClaim>,
}

/// The protocols in use with their bundles, each with the names it has, and
/// the mounts of every bundle that wants one of these names.
///
/// The protocol of hya itself comes first, then the bundles in the order of
/// their installation. A name stays with the first that takes it, whatever a
/// manifest declares: accounts are bound to it, and no later bundle may get at
/// their credentials. A protocol whose name is taken is left out as a whole.
pub fn elect_providers(
    mut offers: Vec<ProviderOffer>,
) -> (Vec<(String, ProviderClaim)>, Vec<MountNode>) {
    offers.sort_by(|a, b| (a.installed_at, &a.bundle).cmp(&(b.installed_at, &b.bundle)));
    let (mut taken, mut nodes) = (BTreeSet::new(), Vec::new());
    let mut take = |tier, id: &str, installed_at, point: String| {
        let (stack, mode) = (MountTopology::ExclusiveStack, ExecutionMode::Scoped);
        let node = MountNode::new(point.clone(), id, stack, mode, tier);
        nodes.push(MountNode {
            installed_at,
            ..node
        });
        taken.insert(point)
    };
    for name in std::iter::once(CORE_PROTOCOL).chain(CORE_PROTOCOL_ALIASES) {
        let point = format!("hya.provider/{name}");
        take(ScopeTier::Builtin, BUILTIN_MOUNT_PEER, 0, point);
    }
    let mut elected = Vec::new();
    for offer in offers {
        let mut take = |kind: &str, name: &str| {
            take(
                ScopeTier::Global,
                &offer.bundle,
                offer.installed_at,
                format!("{kind}/{name}"),
            )
        };
        for mut claim in offer.claims {
            if take("hya.provider", &claim.protocol) {
                claim.aliases.retain(|alias| take("hya.provider", alias));
                claim.oauth = claim.oauth.filter(|kind| take("hya.oauth", kind));
                elected.push((offer.bundle.clone(), claim));
            }
        }
    }
    (elected, nodes)
}
