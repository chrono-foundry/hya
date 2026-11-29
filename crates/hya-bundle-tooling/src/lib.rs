//! Offline bundle tooling (the `bundle_tooling` group of the ring map in
//! `crates/xtask/boundary.toml`): writing public `.hyabundle` packages,
//! staging untrusted packages for inspection, the install, remove, and
//! enable administration behind the server's bundle routes (including
//! project-scope installs), and the `hya bundle` command line.
//!
//! Parsing, preparing, and reading packages stay runtime code in `hya-bundle`,
//! shared with this crate. No runtime crate depends on this one: only the
//! `hya` entry (`hya-backend`) and repository tooling do.

pub mod admin;
pub mod cli;
mod package;
pub mod project_install;

pub use package::{
    PublicPackageInspection, StagedPackage, cleanup_orphaned_staging, stage_package,
    write_public_package,
};
