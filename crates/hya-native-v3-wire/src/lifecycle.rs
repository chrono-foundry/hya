//! Host-release lifecycle data for Native ABI v3 dispatch assignments.

use std::collections::BTreeMap;

use serde::Deserialize;

/// The canonical v3 lifecycle and reservation ledger.
pub const LEDGER: &str = include_str!("lifecycle.json");

pub_struct! {
    #[derive(Deserialize)] #[serde(deny_unknown_fields)]
    Ledger { reserved_fields: BTreeMap<String, Vec<i32>>, interfaces: Vec<Interface> };
}

macro_rules! ledger_entry {
    ($name:ident $(, $extra:ident : $ty:ty)*) => {
        pub_struct! {
            #[derive(Deserialize)] #[serde(deny_unknown_fields)]
            $name {
                name: String, id: u32, revision: u32, introduced_in: String,
                deprecated_in: Option<String>, remove_after: Option<String>,
                #[serde(default)] retired: bool, $($extra: $ty,)*
            };
        }
        impl $name {
            /// Borrow this assignment's host-release timeline.
            pub fn lifecycle(&self) -> Lifecycle<'_> {
                Lifecycle {
                    introduced_in: &self.introduced_in,
                    deprecated_in: self.deprecated_in.as_deref(),
                    remove_after: self.remove_after.as_deref(),
                    retired: self.retired,
                }
            }
        }
    };
}
ledger_entry!(Interface, methods: Vec<Method>);
ledger_entry!(Method);

/// Borrowed host-release timeline for a dispatch assignment.
pub struct Lifecycle<'a> {
    /// First host minor release carrying the assignment.
    pub introduced_in: &'a str,
    /// Host minor release that announced deprecation.
    pub deprecated_in: Option<&'a str>,
    /// Last host minor release that must carry the assignment.
    pub remove_after: Option<&'a str>,
    /// Whether removed from the live contract.
    pub retired: bool,
}

impl Lifecycle<'_> {
    /// Display status against the running host's minor release.
    pub fn status(&self, host_minor: u64) -> &'static str {
        if self.retired {
            "retired"
        } else if let Some(m) = self.remove_after.and_then(release_minor) {
            if host_minor > m {
                "removable"
            } else {
                "deprecated"
            }
        } else {
            "active"
        }
    }
}

/// Parse a canonical host minor release written as `0.<minor>.0`.
pub fn release_minor(release: &str) -> Option<u64> {
    let digits = release.strip_prefix("0.")?.strip_suffix(".0")?;
    let minor: u64 = digits.parse().ok()?;
    (digits == minor.to_string()).then_some(minor)
}
