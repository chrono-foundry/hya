//! Declared effect classes and selectors for contributed tools.

use serde::{Deserialize, Serialize};

pub_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    EffectClass { ReadOnly, WorkspaceWrite, ProcessExec, NetworkExternal, SessionControl, Irreversible };
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    Exclusivity { Concurrent, Exclusive };
}

pub_struct! {
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    EffectSelector {
        effect_class: EffectClass,
        #[serde(default, skip_serializing_if = "Option::is_none")] exclusivity: Option<Exclusivity>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] read_set: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] write_set: Vec<String>,
    };
}
