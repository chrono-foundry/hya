//! Host-release lifecycle data for Native ABI v3 dispatch assignments.

use std::collections::BTreeMap;

use serde::Deserialize;

/// The canonical v3 lifecycle and reservation ledger.
pub const LEDGER: &str = include_str!("lifecycle.json");

/// All live and retired dispatch assignments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    /// Field numbers reserved forever, by fully qualified message name.
    pub reserved_fields: BTreeMap<String, Vec<i32>>,
    /// Interface entries, including permanent tombstones.
    pub interfaces: Vec<Interface>,
}

/// An interface and its scoped method assignments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interface {
    /// Fully qualified protobuf service name.
    pub name: String,
    /// Permanent wire ID.
    pub id: u32,
    /// Current interface revision.
    pub revision: u32,
    /// First host minor release carrying the assignment.
    pub introduced_in: String,
    /// Host minor release that announced deprecation.
    pub deprecated_in: Option<String>,
    /// Last host minor release that must carry the assignment.
    pub remove_after: Option<String>,
    /// Whether the assignment has been removed from the live contract.
    #[serde(default)]
    pub retired: bool,
    /// Live and retired method entries.
    pub methods: Vec<Method>,
}

/// A method assignment within an interface.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Method {
    /// Protobuf method name within the service.
    pub name: String,
    /// Permanent method ID within the interface.
    pub id: u32,
    /// Interface revision that introduced the method.
    pub revision: u32,
    /// First host minor release carrying the assignment.
    pub introduced_in: String,
    /// Host minor release that announced deprecation.
    pub deprecated_in: Option<String>,
    /// Last host minor release that must carry the assignment.
    pub remove_after: Option<String>,
    /// Whether the assignment has been removed from the live contract.
    #[serde(default)]
    pub retired: bool,
}

impl Interface {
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

impl Method {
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

/// Borrowed host-release timeline for a dispatch assignment.
pub struct Lifecycle<'a> {
    /// First host minor release carrying the assignment.
    pub introduced_in: &'a str,
    /// Host minor release that announced deprecation.
    pub deprecated_in: Option<&'a str>,
    /// Last host minor release that must carry the assignment.
    pub remove_after: Option<&'a str>,
    /// Whether the assignment has been removed from the live contract.
    pub retired: bool,
}

impl Lifecycle<'_> {
    /// Compute the display status against the running host's minor release.
    pub fn status(&self, host_minor: u64) -> &'static str {
        if self.retired {
            return "retired";
        }
        match self.remove_after.and_then(release_minor) {
            Some(minor) if host_minor > minor => "removable",
            Some(_) => "deprecated",
            None => "active",
        }
    }
}

/// Parse a canonical host minor release written as `0.<minor>.0`.
pub fn release_minor(release: &str) -> Option<u64> {
    let digits = release.strip_prefix("0.")?.strip_suffix(".0")?;
    let minor: u64 = digits.parse().ok()?;
    (digits == minor.to_string()).then_some(minor)
}
