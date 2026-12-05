//! Wire types for token accounting.

use serde::{Deserialize, Serialize};

str_enum! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)] #[serde(rename_all = "lowercase")]
    TokenAccountingMode { #[default] Auto => "auto", Provider => "provider", Estimate => "estimate" };
}
impl TokenAccountingMode {
    /// Parse a configuration or environment value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "provider" => Some(Self::Provider),
            "estimate" => Some(Self::Estimate),
            _ => None,
        }
    }
}

pub_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)] #[serde(rename_all = "lowercase")]
    TokenSource { Provider, Estimate };
}
