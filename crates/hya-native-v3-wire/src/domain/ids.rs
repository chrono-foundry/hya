//! Newtype ids. A mis-passed id is a compile error, not a runtime bug.

use rand_core::{OsRng, RngCore, TryRngCore};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! uuid_id {
    ($name:ident, $prefix:literal, $doc:expr) => {
        #[doc = $doc]
        #[derive(
            Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(
            /// Underlying UUID.
            pub Uuid,
        );
        impl $name {
            /// Mint a fresh UUIDv7 id.
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }
            /// Wrap an existing UUID.
            #[must_use]
            pub fn from_uuid(u: Uuid) -> Self {
                Self(u)
            }
            /// Underlying UUID.
            #[must_use]
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }
        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}_{}", $prefix, self.0.simple())
            }
        }
        impl std::str::FromStr for $name {
            type Err = uuid::Error;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s.strip_prefix(concat!($prefix, "_")).unwrap_or(s)).map(Self)
            }
        }
    };
}

/// Primary hya session id: `hysec_` followed by 20 ASCII alphanumeric characters.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SessionId([u8; HYSEC_SUFFIX_LEN]);

/// Display/storage prefix for new session ids.
pub const HYSEC_PREFIX: &str = "hysec_";
/// Length of the random suffix after [`HYSEC_PREFIX`].
pub const HYSEC_SUFFIX_LEN: usize = 20;
const HYSEC_CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

impl SessionId {
    /// Mint a fresh `hysec_` session id backed by OS-provided randomness.
    #[must_use]
    pub fn new() -> Self {
        let (mut out, mut filled, mut entropy, mut idx) =
            ([0u8; HYSEC_SUFFIX_LEN], 0, [0u8; 32], 32);
        while filled < HYSEC_SUFFIX_LEN {
            if idx >= entropy.len() {
                OsRng.unwrap_err().fill_bytes(&mut entropy);
                idx = 0;
            }
            let b = entropy[idx];
            idx += 1;
            if b < 248 {
                out[filled] = HYSEC_CHARSET[(b as usize) % HYSEC_CHARSET.len()];
                filled += 1;
            }
        }
        Self(out)
    }

    /// Durable storage key: ASCII display bytes including `hysec_`.
    #[must_use]
    pub fn storage_key(&self) -> Vec<u8> {
        let mut key = Vec::with_capacity(HYSEC_PREFIX.len() + HYSEC_SUFFIX_LEN);
        key.extend_from_slice(HYSEC_PREFIX.as_bytes());
        key.extend_from_slice(&self.0);
        key
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}
impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(HYSEC_PREFIX)?;
        for &b in &self.0 {
            write!(f, "{}", char::from(b))?;
        }
        Ok(())
    }
}
impl std::str::FromStr for SessionId {
    type Err = SessionIdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some(suffix) = s.strip_prefix(HYSEC_PREFIX) else {
            return Err(SessionIdParseError(
                "session id must start with hysec_".into(),
            ));
        };
        if suffix.len() != HYSEC_SUFFIX_LEN {
            return Err(SessionIdParseError(format!(
                "hysec_ session id suffix must be exactly {HYSEC_SUFFIX_LEN} chars, got {}",
                suffix.len()
            )));
        }
        if !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(SessionIdParseError(
                "hysec_ session id suffix must be ASCII alphanumeric".into(),
            ));
        }
        let mut buf = [0u8; HYSEC_SUFFIX_LEN];
        buf.copy_from_slice(suffix.as_bytes());
        Ok(Self(buf))
    }
}
impl Serialize for SessionId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Error returned when parsing a [`SessionId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SessionIdParseError(
    /// Parse failure reason.
    pub String,
);

uuid_id!(MessageId, "msg", "Transcript message id (`msg_` + UUIDv7).");
uuid_id!(PartId, "part", "Content part id (`part_` + UUIDv7).");
uuid_id!(
    ToolCallId,
    "tc",
    "Tool-call correlation id (`tc_` + UUIDv7)."
);
uuid_id!(MemberId, "mbr", "Subagent member id (`mbr_` + UUIDv7).");
uuid_id!(ProjectId, "prj", "Project identity (`prj_` + UUIDv7).");
uuid_id!(
    PermissionRequestId,
    "perm",
    "Pending permission request id (`perm_` + UUIDv7)."
);
uuid_id!(
    QuestionRequestId,
    "q",
    "Pending user-question request id (`q_` + UUIDv7)."
);

/// Monotonic identity of one immutable runtime configuration snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigGeneration(u64);
impl ConfigGeneration {
    /// First generation value (`1`).
    pub const INITIAL: Self = Self(1);
    /// Generation from raw counter.
    #[must_use]
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }
    /// Raw generation counter.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
    /// Next generation, or `None` on overflow.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }
}

/// Monotonic incarnation number for one persisted actor identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActorEpoch(u64);
impl ActorEpoch {
    /// First epoch (`1`).
    pub const INITIAL: Self = Self(1);
    /// Raw epoch counter.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
    /// Next epoch, or `None` on overflow.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }
    /// Rehydrate an epoch from storage.
    #[must_use]
    pub const fn from_storage(value: u64) -> Self {
        Self(value)
    }
}

/// Per-process diagnostic identity for runtime ownership and recovery fences.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OwnerRunId(Uuid);
impl OwnerRunId {
    /// Mint a random per-process owner identity.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
    /// Rehydrate from durable claim storage.
    #[must_use]
    pub const fn from_storage(value: Uuid) -> Self {
        Self(value)
    }
    /// Underlying UUID.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}
impl Default for OwnerRunId {
    fn default() -> Self {
        Self::new()
    }
}

/// `bundle_claim` namespace of session fences.
pub const SESSION_FENCE_CLAIMS: &str = "hya/session-fence";

pub_struct! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    ActorClaim { actor_id: SessionId, epoch: ActorEpoch, owner_run_id: OwnerRunId };
}

/// Durable operation identity derived from a persisted tool call (UUIDv5).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OperationId(Uuid);
const OPERATION_ID_NAMESPACE: Uuid = Uuid::from_u128(0x8b2f_3e1c_ec18_5a5f_8d8d_95f3_d6e3_c1b7);
impl OperationId {
    /// Derive the single durable operation id for a tool call.
    #[must_use]
    pub fn from_tool_call(source: ToolCallId) -> Self {
        Self(Uuid::new_v5(
            &OPERATION_ID_NAMESPACE,
            source.as_uuid().as_bytes(),
        ))
    }
    /// Underlying UUID.
    #[must_use]
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}
impl std::fmt::Display for OperationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "op_{}", self.0.simple())
    }
}

/// Globally monotonic `event_log` sequence number (`0` = live-only sentinel).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventSeq(
    /// Raw sequence number.
    pub u64,
);
