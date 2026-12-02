//! Repository automation for a workspace checkout. Run
//! `cargo run -p xtask -- --help` to list the available tasks.

mod abi_lock;
mod boundary;
mod gen_api;
mod gen_native;
mod gen_plugin;
mod gen_relay;
mod gen_schemas;
mod lifecycle_bench;
mod load_driver;
mod matrix_check;
mod package_abi_sdk;
mod package_abi_v3_kit;
mod package_bundle;
mod perf_gate;
mod profiles;
mod release_rehearsal;
mod release_staging;
mod rings;
mod startup_bench;

type Task = fn(Vec<String>) -> anyhow::Result<()>;

const TASKS: &[(&str, Task)] = &[
    ("boundary-check", boundary::run),
    ("ring-report", boundary::ring_report),
    ("startup-bench", startup_bench::run),
    ("lifecycle-bench", lifecycle_bench::run),
    ("load-driver", load_driver::run),
    ("perf-gate", perf_gate::run),
    ("matrix-check", matrix_check::run),
    ("check-abi", abi_lock::run_check),
    ("update-abi-lock", abi_lock::run_update),
    ("package-abi-sdk", package_abi_sdk::run),
    ("package-abi-v3-sdk", package_abi_sdk::run_v3),
    ("package-abi-v3-kit", package_abi_v3_kit::run),
    ("package-bundle", package_bundle::run),
    ("generate-profiles", profiles::run),
    (
        "package-native-tool-library",
        package_bundle::run_native_library,
    ),
    ("stage-release", release_staging::run),
    ("stage-bun-programs", release_staging::run_bun_programs),
    ("release-rehearsal", release_rehearsal::run),
    ("gen-api", gen_api::run),
    ("gen-native", gen_native::run),
    ("check-native", gen_native::run_check),
    ("gen-relay", gen_relay::run),
    ("gen-schemas", gen_schemas::run),
    ("gen-plugin", gen_plugin::run),
];

fn main() {
    hya_bundle_tooling::install_source_preparer();
    let mut args = std::env::args().skip(1);
    let task = args.next();
    let Some((_, run)) = TASKS
        .iter()
        .find(|(name, _)| Some(*name) == task.as_deref())
    else {
        eprintln!("Usage: cargo run -p xtask -- <task> [args...]\n\nTasks:");
        for (name, _) in TASKS {
            eprintln!("  {name}");
        }
        return;
    };

    if let Err(error) = run(args.collect()) {
        eprintln!("xtask: {error:#}");
        std::process::exit(1);
    }
}
