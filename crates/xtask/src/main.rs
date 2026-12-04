//! Repository automation for a workspace checkout. Run
//! `cargo run -p xtask -- --help` to list the available tasks.

#[cfg(feature = "codegen")]
mod abi_v3;
#[cfg(test)]
mod boundary;
#[cfg(feature = "codegen")]
mod gen_api;
#[cfg(feature = "codegen")]
mod gen_native;
#[cfg(feature = "codegen")]
mod gen_plugin;
#[cfg(feature = "codegen")]
mod gen_relay;
#[cfg(feature = "codegen")]
mod gen_schemas;
#[cfg(feature = "perf")]
mod load_driver;
mod matrix_check;
mod package_abi_v3_kit;
mod package_abi_v3_sdk;
mod package_bundle;
#[cfg(feature = "perf")]
mod perf_gate;
mod profiles;
mod release_staging;
#[cfg(test)]
mod repo_rules;
#[cfg(test)]
mod rings;

use std::path::PathBuf;
use std::process::Command;

type Task = fn(Vec<String>) -> anyhow::Result<()>;

/// A task this build runs, or the cargo feature that builds it.
enum Entry {
    Run(Task),
    #[cfg_attr(all(feature = "codegen", feature = "perf"), expect(dead_code))]
    Needs(&'static str),
}

macro_rules! gated {
    ($feature:literal, $task:path) => {{
        #[cfg(feature = $feature)]
        let entry = Entry::Run($task);
        #[cfg(not(feature = $feature))]
        let entry = Entry::Needs($feature);
        entry
    }};
}

const TASKS: &[(&str, Entry)] = &[
    ("load-driver", gated!("perf", load_driver::run)),
    ("perf-gate", gated!("perf", perf_gate::run)),
    ("matrix-check", Entry::Run(matrix_check::run)),
    ("package-abi-v3-sdk", Entry::Run(package_abi_v3_sdk::run)),
    ("package-abi-v3-kit", Entry::Run(package_abi_v3_kit::run)),
    ("package-bundle", Entry::Run(package_bundle::run)),
    ("generate-profiles", Entry::Run(profiles::run)),
    (
        "package-native-tool-library",
        Entry::Run(package_bundle::run_native_library),
    ),
    ("stage-release", Entry::Run(release_staging::run)),
    (
        "stage-bun-programs",
        Entry::Run(release_staging::run_bun_programs),
    ),
    ("gen-api", gated!("codegen", gen_api::run)),
    ("gen-native", gated!("codegen", gen_native::run)),
    ("check-native", gated!("codegen", gen_native::run_check)),
    ("check-abi-v3", gated!("codegen", abi_v3::run)),
    ("gen-relay", gated!("codegen", gen_relay::run)),
    ("gen-schemas", gated!("codegen", gen_schemas::run)),
    ("gen-plugin", gated!("codegen", gen_plugin::run)),
];

/// The workspace root of this checkout.
fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let task = args.next();
    let Some((name, entry)) = TASKS
        .iter()
        .find(|(name, _)| Some(*name) == task.as_deref())
    else {
        eprintln!("Usage: cargo run -p xtask -- <task> [args...]\n\nTasks:");
        for (name, _) in TASKS {
            eprintln!("  {name}");
        }
        return;
    };
    let result = match entry {
        Entry::Run(run) => run(args.collect()),
        Entry::Needs(feature) => rerun_with(feature, name, args),
    };
    if let Err(error) = result {
        eprintln!("xtask: {error:#}");
        std::process::exit(1);
    }
}

/// Run `task` through an xtask built with `feature`, in this build's profile.
fn rerun_with(feature: &str, task: &str, args: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let mut cargo = Command::new("cargo");
    cargo
        .args(["run", "--quiet", "--manifest-path"])
        .arg(root().join("Cargo.toml"))
        .args(["-p", "xtask", "--features", feature]);
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    let status = cargo.arg("--").arg(task).args(args).status()?;
    std::process::exit(status.code().unwrap_or(1));
}
