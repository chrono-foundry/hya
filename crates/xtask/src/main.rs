//! Repository automation (`cargo run -p xtask -- --help`).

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
mod matrix_check;
mod package_abi_v3_kit;
mod package_abi_v3_sdk;
mod package_bundle;
mod profiles;
#[cfg(feature = "codegen")]
mod protojson_gen;
mod release_staging;
#[cfg(test)]
mod repo_rules;
#[cfg(test)]
mod rings;

use std::path::PathBuf;
use std::process::Command;

type Task = fn(Vec<String>) -> anyhow::Result<()>;

enum Entry {
    Run(Task),
    #[cfg_attr(feature = "codegen", expect(dead_code))]
    Needs(&'static str),
}

macro_rules! gated {
    ($feature:literal, $task:path) => {{
        #[cfg(feature = $feature)]
        let e = Entry::Run($task);
        #[cfg(not(feature = $feature))]
        let e = Entry::Needs($feature);
        e
    }};
}

const TASKS: &[(&str, Entry)] = &[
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
    ("gen-plugin", gated!("codegen", gen_plugin::run)),
];

pub(crate) fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let task = args.next();
    let Some((name, entry)) = TASKS.iter().find(|(n, _)| Some(*n) == task.as_deref()) else {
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
