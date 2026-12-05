//! Offline bundle tooling (the `bundle_tooling` group of the ring map in
//! `crates/xtask/boundary.toml`): source preparation (`crate::bundle::prepare`),
//! writing public `.hyabundle` packages, staging untrusted packages for
//! inspection, the install, remove, and enable administration behind the
//! server's bundle routes (including project-scope installs), and the
//! `hya bundle` command line.
//!
//! Runtime decoding and archive verification stay in R1 `hya-bundle`. No
//! runtime crate depends on this one: only the `hya` entry (`hya-backend`) and
//! repository tooling do.

pub(crate) mod admin;
pub(crate) mod cli;
mod package;
pub mod project_install;
pub(crate) mod registry;

pub use package::PublicPackageInspection;
pub use package::StagedPackage;
pub use package::cleanup_orphaned_staging;
pub use package::stage_package;
pub use package::write_public_package;
