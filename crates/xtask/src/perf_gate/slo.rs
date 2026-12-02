//! Criteria shared by the target and overload acceptance runs.
use std::{fs, path::Path};

use anyhow::{Context as _, ensure};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    schema_version: u32,
    rss_budget_mib: f64,
    target: Vec<Sample>,
    overload: Vec<Sample>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    seconds: u64,
    streams: u64,
    tokens_per_sec_per_stream: u64,
    tool_calls_per_step: u64,
    using_official_default_bundles: bool,
    peak_rss_mib: f64,
    rss_stable_after_warmup: bool,
    healthy_acks_committed: bool,
    degraded_status_reported: bool,
    durable_replay_complete: bool,
    text_p99_ms: f64,
    live_frames_per_stream_max: u64,
    durable_part_and_tool_boundaries_complete: bool,
    cancel_p99_ms: f64,
    permission_reply_p99_ms: f64,
    mode_switch_p99_ms: f64,
    harness_overhead_fraction: f64,
    noop_batch_dispatch_to_last_ms: f64,
    prompts_per_group_step_max: u64,
    approval_groups_observed: u64,
    approval_calls_authorized: bool,
    offered_to_sustainable_capacity: f64,
    backpressure_observed: bool,
    unexpected_crashes: u64,
    lost_admitted_work: u64,
}

impl Sample {
    fn check(&self, rss_budget_mib: f64, overload: bool) -> anyhow::Result<[bool; 9]> {
        let measurements = [
            self.peak_rss_mib,
            self.text_p99_ms,
            self.cancel_p99_ms,
            self.permission_reply_p99_ms,
            self.mode_switch_p99_ms,
            self.harness_overhead_fraction,
            self.noop_batch_dispatch_to_last_ms,
            self.offered_to_sustainable_capacity,
        ];
        ensure!(
            measurements.iter().all(|v| v.is_finite() && *v >= 0.0)
                && self.peak_rss_mib > 0.0
                && self.seconds > 0
                && self.streams > 0
                && (overload || (self.seconds >= 1800 && self.streams == 1000))
                && self.tokens_per_sec_per_stream >= 5000
                && self.tool_calls_per_step == 2560
                && self.using_official_default_bundles,
            "invalid target or overload fixture"
        );
        Ok([
            self.peak_rss_mib <= rss_budget_mib && self.rss_stable_after_warmup,
            self.healthy_acks_committed
                && self.degraded_status_reported
                && self.durable_replay_complete,
            self.text_p99_ms <= 100.0,
            self.live_frames_per_stream_max <= 60 && self.durable_part_and_tool_boundaries_complete,
            [
                self.cancel_p99_ms,
                self.permission_reply_p99_ms,
                self.mode_switch_p99_ms,
            ]
            .into_iter()
            .all(|ms| ms <= 200.0),
            self.harness_overhead_fraction <= 0.10,
            self.noop_batch_dispatch_to_last_ms <= 1000.0,
            self.approval_groups_observed > 0
                && self.prompts_per_group_step_max <= 1
                && self.approval_calls_authorized,
            self.unexpected_crashes == 0
                && self.lost_admitted_work == 0
                && (!overload
                    || (self.offered_to_sustainable_capacity >= 3.0 && self.backpressure_observed)),
        ])
    }
}

pub(super) fn check(path: &Path) -> anyhow::Result<bool> {
    let evidence: Evidence = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        evidence.schema_version == 1
            && evidence.rss_budget_mib.is_finite()
            && evidence.rss_budget_mib > 0.0,
        "invalid SLO evidence schema or RSS budget"
    );
    let mut passed = true;
    for (name, samples, overload) in [
        ("target", evidence.target, false),
        ("overload", evidence.overload, true),
    ] {
        ensure!(samples.len() >= 3, "need at least three {name} SLO samples");
        let mut rows = [true; 9];
        for (index, sample) in samples.iter().enumerate() {
            for (row, result) in rows.iter_mut().zip(
                sample
                    .check(evidence.rss_budget_mib, overload)
                    .with_context(|| format!("{name} SLO run {}", index + 1))?,
            ) {
                *row &= result;
            }
        }
        println!("\n{name} SLOs ({} valid runs)", samples.len());
        println!("| SLO | Result |\n|---|---|");
        for (slo, ok) in [
            "Memory",
            "Durability",
            "Client-visible text latency",
            "Live delta update rate",
            "Interactive actions",
            "Harness overhead",
            "Tool fan-out",
            "Approval prompts",
            "Overload",
        ]
        .into_iter()
        .zip(rows)
        {
            println!("| {slo} | {} |", if ok { "PASS" } else { "FAIL" });
            passed &= ok;
        }
    }
    Ok(passed)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn checks_all_nine_criteria_and_requires_overload_backpressure() {
        let mut sample = Sample {
            seconds: 1800,
            streams: 1000,
            tokens_per_sec_per_stream: 5000,
            tool_calls_per_step: 2560,
            using_official_default_bundles: true,
            peak_rss_mib: 500.,
            rss_stable_after_warmup: true,
            healthy_acks_committed: true,
            degraded_status_reported: true,
            durable_replay_complete: true,
            text_p99_ms: 100.,
            live_frames_per_stream_max: 60,
            durable_part_and_tool_boundaries_complete: true,
            cancel_p99_ms: 200.,
            permission_reply_p99_ms: 200.,
            mode_switch_p99_ms: 200.,
            harness_overhead_fraction: 0.10,
            noop_batch_dispatch_to_last_ms: 1000.,
            prompts_per_group_step_max: 1,
            approval_groups_observed: 1,
            approval_calls_authorized: true,
            offered_to_sustainable_capacity: 3.,
            backpressure_observed: true,
            unexpected_crashes: 0,
            lost_admitted_work: 0,
        };
        assert_eq!(sample.check(500., true).unwrap(), [true; 9]);
        let mut zero_groups = sample;
        zero_groups.prompts_per_group_step_max = 0;
        zero_groups.approval_groups_observed = 0;
        assert!(!zero_groups.check(500., true).unwrap()[7]);
        let mut unauth = sample;
        unauth.approval_calls_authorized = false;
        assert!(!unauth.check(500., true).unwrap()[7]);
        sample.rss_stable_after_warmup = false;
        sample.durable_replay_complete = false;
        sample.text_p99_ms = 101.;
        sample.durable_part_and_tool_boundaries_complete = false;
        sample.mode_switch_p99_ms = 201.;
        sample.harness_overhead_fraction = 0.11;
        sample.noop_batch_dispatch_to_last_ms = 1001.;
        sample.prompts_per_group_step_max = 2;
        sample.backpressure_observed = false;
        assert_eq!(sample.check(500., true).unwrap(), [false; 9]);
        assert!(sample.check(500., false).unwrap()[8]);
        sample.seconds = 1799;
        assert!(sample.check(500., false).is_err());
    }
}
