//! Deterministic PR checks and whole-process release regression budgets.
mod decoder;
mod queue;
mod slo;
mod structural;
mod wire;

use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context as _, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

const BASELINE: &str = "crates/xtask/perf-gate-baseline.json";

#[derive(Debug, Parser)]
#[command(name = "perf-gate", group(clap::ArgGroup::new("mode").required(true).args(["structural", "release"])))]
struct Args {
    #[arg(long)]
    structural: bool,
    #[arg(long)]
    release: bool,
    /// Number of consecutive samples per release profile.
    #[arg(long, requires = "release", conflicts_with = "structural", default_value_t = 5, value_parser = clap::value_parser!(u32).range(5..))]
    reps: u32,
    /// Baseline key (for example ht-0 or ht-19.1).
    #[arg(long, default_value = "ht-0")]
    milestone: String,
    /// Run only this benchmark profile.
    #[arg(long, requires = "release", conflicts_with = "structural")]
    profile: Option<String>,
    /// Save the measured release baseline for the selected milestone and profiles.
    #[arg(long, requires = "release", conflicts_with_all = ["structural", "enforce_slos"])]
    record: bool,
    /// Fail if any target SLO is missed or lacks evidence.
    #[arg(long, requires = "release", conflicts_with = "structural", visible_aliases = ["check-slo", "strict-slo"])]
    enforce_slos: bool,
    /// JSON measurements from the target and 3x overload acceptance runs.
    #[arg(long, requires = "enforce_slos", conflicts_with_all = ["structural", "record"])]
    slo_evidence: Option<PathBuf>,
    /// Use a prebuilt optimized backend instead of building one from this checkout.
    #[arg(long, requires = "release", conflicts_with = "structural")]
    hya_bin: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    schema_version: u32,
    structural: BTreeMap<String, structural::Counters>,
    release: BTreeMap<String, BTreeMap<String, Recorded>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Recorded {
    reps: u32,
    metrics: BTreeMap<String, Spread>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spread {
    min: f64,
    median: f64,
    max: f64,
}

impl Spread {
    fn of(samples: &mut [f64]) -> anyhow::Result<Self> {
        ensure!(!samples.is_empty(), "empty metric sample set");
        ensure!(
            samples.iter().all(|x| x.is_finite() && *x >= 0.0),
            "invalid metric sample"
        );
        samples.sort_by(f64::total_cmp);
        let mid = samples.len() / 2;
        Ok(Self {
            min: samples[0],
            median: f64::midpoint(samples[(samples.len() - 1) / 2], samples[mid]),
            max: samples[samples.len() - 1],
        })
    }

    fn width(self) -> f64 {
        self.max - self.min
    }
}

struct Profile {
    name: &'static str,
    streams: usize,
    tools: u64,
    subscribers: &'static str,
}

const PROFILES: [Profile; 3] = [
    Profile {
        name: "text-8",
        streams: 8,
        tools: 0,
        subscribers: "per-session",
    },
    Profile {
        name: "tool-fanout",
        streams: 1,
        tools: 2560,
        subscribers: "per-session",
    },
    Profile {
        name: "global-128",
        streams: 128,
        tools: 0,
        subscribers: "global",
    },
];
const DEFAULT_PROFILES: [&str; 2] = ["text-8", "tool-fanout"];

#[derive(Deserialize)]
struct LoadReport {
    schema_version: u32,
    outcome: Outcome,
    peak_rss_mib: f64,
    observed_tool_results: u64,
    emitted_delta_frames: u64,
    delta_latency_ms: Latency,
    step_latency_ms: Latency,
    subscription_resyncs: u64,
}

#[derive(Deserialize)]
struct Outcome {
    status: String,
    completed_sessions: usize,
    failures: usize,
    first_error: Option<String>,
}

#[derive(Deserialize)]
struct Latency {
    samples: u64,
    p95: Option<f64>,
    p99: Option<f64>,
}

impl LoadReport {
    fn metrics(&self, profile: &Profile) -> anyhow::Result<BTreeMap<String, f64>> {
        ensure!(self.schema_version == 1, "unsupported load-driver schema");
        ensure!(
            self.outcome.status == "completed"
                && self.outcome.failures == 0
                && self.outcome.first_error.is_none()
                && self.outcome.completed_sessions == profile.streams,
            "invalid run: status={}, completed={}/{}, failures={}, first error={:?}",
            self.outcome.status,
            self.outcome.completed_sessions,
            profile.streams,
            self.outcome.failures,
            self.outcome.first_error
        );
        ensure!(
            self.emitted_delta_frames == profile.streams as u64 * 5000
                && self.step_latency_ms.samples == profile.streams as u64
                && self.delta_latency_ms.samples > 0
                && self.delta_latency_ms.samples <= self.emitted_delta_frames
                && self.peak_rss_mib > 0.0
                && self.observed_tool_results == profile.tools * profile.streams as u64,
            "invalid run: missing or inconsistent work, latency, RSS, or tool samples"
        );
        Ok(BTreeMap::from([
            (
                "delta_p95_ms".into(),
                self.delta_latency_ms.p95.context("missing delta p95")?,
            ),
            (
                "delta_p99_ms".into(),
                self.delta_latency_ms.p99.context("missing delta p99")?,
            ),
            (
                "step_p95_ms".into(),
                self.step_latency_ms.p95.context("missing step p95")?,
            ),
            (
                "step_p99_ms".into(),
                self.step_latency_ms.p99.context("missing step p99")?,
            ),
            ("peak_rss_mib".into(), self.peak_rss_mib),
            ("resyncs".into(), self.subscription_resyncs as f64),
            (
                "delivered_fraction".into(),
                self.delta_latency_ms.samples as f64 / self.emitted_delta_frames as f64,
            ),
        ]))
    }
}

pub fn run(raw: Vec<String>) -> anyhow::Result<()> {
    let args = match Args::try_parse_from(std::iter::once("perf-gate".into()).chain(raw.clone())) {
        Ok(args) => args,
        Err(error) if error.exit_code() == 0 => {
            error.print()?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        args.slo_evidence.is_none() || args.enforce_slos,
        "--slo-evidence requires --enforce-slos"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let baseline_path = root.join(BASELINE);
    let mut baseline: Baseline = serde_json::from_slice(&fs::read(&baseline_path)?)?;
    ensure!(
        baseline.schema_version == 1,
        "unsupported perf-gate baseline schema"
    );
    if args.structural {
        return structural::check(
            baseline
                .structural
                .get(&args.milestone)
                .with_context(|| format!("no structural baseline for {}", args.milestone))?,
        );
    }

    let names = args
        .profile
        .as_deref()
        .map_or_else(|| DEFAULT_PROFILES.to_vec(), |name| vec![name]);
    let profiles = names
        .into_iter()
        .map(|name| {
            PROFILES
                .iter()
                .find(|profile| profile.name == name)
                .with_context(|| format!("unknown release profile {name}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if !args.record {
        for profile in &profiles {
            ensure!(
                baseline
                    .release
                    .get(&args.milestone)
                    .is_some_and(|rows| rows.contains_key(profile.name)),
                "no baseline for {}/{}; use --record on a quiet benchmark host",
                args.milestone,
                profile.name
            );
        }
    }
    super::load_driver::preflight().context("invalid release environment")?;

    if cfg!(debug_assertions) {
        let status = Command::new("cargo")
            .current_dir(&root)
            .args([
                "run",
                "--locked",
                "--release",
                "-p",
                "xtask",
                "--",
                "perf-gate",
            ])
            .args(raw)
            .status()?;
        ensure!(status.success(), "release perf-gate exited {status}");
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    let backend = if let Some(path) = args.hya_bin {
        path.canonicalize()?
    } else {
        // The release xtask and backend produced by Cargo share the profile directory.
        let status = Command::new("cargo")
            .current_dir(&root)
            .args([
                "build",
                "--locked",
                "--release",
                "-p",
                "hya-backend",
                "--bin",
                "hya",
            ])
            .status()?;
        ensure!(status.success(), "release backend build exited {status}");
        exe.parent()
            .context("release executable directory")?
            .join("hya")
    };
    println!(
        "Release baseline {} ({} repetitions/profile; RLIMIT_NOFILE >= 4096)",
        args.milestone, args.reps
    );
    let mut passed = true;
    for profile in profiles {
        let observed = measure(&exe, &backend, profile, args.reps)?;
        let rows = baseline.release.entry(args.milestone.clone()).or_default();
        passed &= compare(
            profile.name,
            &observed,
            if args.record {
                None
            } else {
                rows.get(profile.name)
            },
        )?;
        if args.record {
            rows.insert(profile.name.into(), observed);
        }
    }
    if args.record {
        let mut file =
            NamedTempFile::new_in(baseline_path.parent().context("baseline directory")?)?;
        serde_json::to_writer_pretty(file.as_file_mut(), &baseline)?;
        writeln!(file)?;
        file.persist(&baseline_path)?;
        println!("Recorded {BASELINE}");
    }
    let target_passed = if let Some(path) = args.slo_evidence {
        slo::check(&path)?
    } else {
        println!("Target SLOs: pending target and 3x overload evidence");
        false
    };
    ensure!(passed, "release performance regression");
    ensure!(
        !args.enforce_slos || target_passed,
        "target SLO evidence is incomplete or a target SLO failed"
    );
    Ok(())
}

fn measure(exe: &Path, backend: &Path, profile: &Profile, reps: u32) -> anyhow::Result<Recorded> {
    let dir = tempfile::tempdir()?;
    let mut samples = BTreeMap::<String, Vec<f64>>::new();
    for rep in 1..=reps {
        let path = dir.path().join(format!("{rep}.json"));
        let status = Command::new(exe)
            .args([
                "load-driver",
                "--preset",
                "target",
                "--mode",
                "bare",
                "--timeout-secs",
                "90",
            ])
            .arg("--hya-bin")
            .arg(backend)
            .args(["--concurrent-streams", &profile.streams.to_string()])
            .args(["--tool-calls-per-step", &profile.tools.to_string()])
            .args(["--subscribers", profile.subscribers])
            .arg("--out")
            .arg(&path)
            .stdout(Stdio::null())
            .status()?;
        let report = fs::read(&path).with_context(|| {
            format!(
                "{} run {rep} produced no report (exit {status})",
                profile.name
            )
        })?;
        let report: LoadReport = serde_json::from_slice(&report)?;
        let metrics = report
            .metrics(profile)
            .with_context(|| format!("{} run {rep}", profile.name))?;
        ensure!(
            status.success(),
            "{} run {rep} exited {status}",
            profile.name
        );
        for (key, value) in metrics {
            samples.entry(key).or_default().push(value);
        }
    }
    let metrics = samples
        .into_iter()
        .map(|(key, mut values)| Ok((key, Spread::of(&mut values)?)))
        .collect::<anyhow::Result<_>>()?;
    Ok(Recorded { reps, metrics })
}

fn compare(
    profile: &str,
    observed: &Recorded,
    baseline: Option<&Recorded>,
) -> anyhow::Result<bool> {
    if let Some(baseline) = baseline {
        ensure!(
            baseline.reps >= 5 && baseline.metrics.keys().eq(observed.metrics.keys()),
            "missing or incompatible metrics in {profile} baseline"
        );
    }
    println!("\n{profile} ({} valid runs)", observed.reps);
    println!("| Metric | Median | Min–max | Baseline spread | Budget | Result |");
    println!("|---|---:|---:|---:|---:|---|");
    let mut passed = true;
    for (key, sample) in &observed.metrics {
        let result = if let Some(baseline) = baseline {
            let reference = baseline.metrics[key];
            ensure!(
                0.0 <= reference.min
                    && reference.min <= reference.median
                    && reference.median <= reference.max
                    && reference.max.is_finite(),
                "invalid {profile}/{key} baseline"
            );
            let (budget, ok) = match key.as_str() {
                "delivered_fraction" => (reference.min, sample.min >= reference.min),
                "resyncs" => (reference.max, sample.max <= reference.max),
                _ => {
                    let ceiling = reference.max + 2.0 * reference.width();
                    (ceiling, sample.median <= ceiling)
                }
            };
            passed &= ok;
            format!(
                "{:.4} | {budget:.4} | {}",
                reference.width(),
                if ok { "PASS" } else { "FAIL" }
            )
        } else {
            "— | — | RECORD".into()
        };
        println!(
            "| {key} | {:.4} | {:.4}–{:.4} | {result} |",
            sample.median, sample.min, sample.max
        );
    }
    let text = observed.metrics["delta_p99_ms"];
    let result = if text.max <= 100.0 {
        "within 100 ms"
    } else if text.min > 100.0 {
        "above 100 ms"
    } else {
        "straddles 100 ms"
    };
    println!("{profile} diagnostic: delivered text p99 {result}");
    Ok(passed)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn parses_exclusive_modes_and_release_options() {
        let args = Args::try_parse_from([
            "perf-gate",
            "--release",
            "--profile",
            "text-8",
            "--milestone",
            "ht-19.1",
            "--strict-slo",
        ])
        .unwrap();
        assert!(args.enforce_slos);
        assert_eq!(args.reps, 5);
        assert_eq!(args.profile.as_deref(), Some("text-8"));
        assert_eq!(args.milestone, "ht-19.1");
        assert!(Args::try_parse_from(["perf-gate", "--structural"]).is_ok());
        assert!(Args::try_parse_from(["perf-gate"]).is_err());
        assert!(Args::try_parse_from(["perf-gate", "--structural", "--release"]).is_err());
        assert!(Args::try_parse_from(["perf-gate", "--structural", "--record"]).is_err());
        assert!(Args::try_parse_from(["perf-gate", "--release", "--reps", "4"]).is_err());
    }

    #[test]
    fn spread_uses_the_middle_of_sorted_samples() {
        let spread = Spread::of(&mut [9., 2., 6., 3., 8.]).unwrap();
        assert_eq!(
            (spread.min, spread.median, spread.max, spread.width()),
            (2., 6., 9., 7.)
        );
        assert_eq!(Spread::of(&mut [6., 3.]).unwrap().median, 4.5);
        assert!(Spread::of(&mut []).is_err());
        assert!(Spread::of(&mut [f64::NAN]).is_err());
    }

    #[test]
    fn detects_incomplete_runs_and_keeps_delivery_loss_visible() {
        let mut report = LoadReport {
            schema_version: 1,
            outcome: Outcome {
                status: "completed".into(),
                completed_sessions: 8,
                failures: 0,
                first_error: None,
            },
            peak_rss_mib: 50.,
            observed_tool_results: 0,
            emitted_delta_frames: 40_000,
            delta_latency_ms: Latency {
                samples: 20_000,
                p95: Some(20.),
                p99: Some(23.),
            },
            step_latency_ms: Latency {
                samples: 8,
                p95: Some(1000.),
                p99: Some(1000.),
            },
            subscription_resyncs: 0,
        };
        let metrics = report.metrics(&PROFILES[0]).unwrap();
        assert_eq!(metrics["delivered_fraction"], 0.5);
        assert_eq!(metrics["resyncs"], 0.);
        report.outcome.failures = 1;
        assert!(report.metrics(&PROFILES[0]).is_err());
        report.outcome.failures = 0;
        report.delta_latency_ms.samples = 0;
        assert!(report.metrics(&PROFILES[0]).is_err());
    }
}
