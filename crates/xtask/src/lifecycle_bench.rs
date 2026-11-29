//! Task lifecycle measurements and their baseline gate.
//!
//! The sample drove the core resident supervisor, which CHR-43 moved into
//! `hya/multi-agent`; until it is ported to the bundle (CHR-43 packet E),
//! `lifecycle-bench` refuses to run instead of measuring nothing.
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Row {
    scenario: String,
    n: usize,
    phase: String,
    #[serde(default)]
    wall_ms: f64,
    counts: BTreeMap<String, u64>,
}
fn sample(n: usize) -> anyhow::Result<Vec<Row>> {
    bail!("lifecycle-bench (N={n}) has no sample: it is being ported to hya/multi-agent")
}

pub fn run(args: Vec<String>) -> anyhow::Result<()> {
    let mut json_output = false;
    let mut baseline = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json_output = true,
            "--check" => baseline = Some(args.next().context("--check requires path")?),
            _ => bail!("usage: lifecycle-bench [--json] [--check baseline.json]"),
        }
    }
    let mut rows = vec![];
    for n in [1, 16, 64] {
        rows.extend(sample(n)?);
    }
    if let Some(path) = baseline {
        let expected: Vec<Row> = serde_json::from_slice(&std::fs::read(path)?)?;
        anyhow::ensure!(expected.len() == rows.len(), "baseline row count differs");
        let (mut actual_rows, mut expected_rows) = (rows.clone(), expected);
        merge_spawn_statements(&mut actual_rows);
        merge_spawn_statements(&mut expected_rows);
        for (a, b) in actual_rows.iter().zip(expected_rows.iter()) {
            check_row(a, b)?;
        }
    }
    if json_output {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        println!(
            "scenario N phase wall_ms statements transactions events bytes projection_clones projection_clone_bytes mail_clone_bytes"
        );
        for r in rows {
            println!(
                "{} {} {} {:.3} {} {} {} {} {} {} {}",
                r.scenario,
                r.n,
                r.phase,
                r.wall_ms,
                r.counts["statements"],
                r.counts["transactions"],
                r.counts["events"],
                r.counts["bytes"],
                r.counts["projection_clones"],
                r.counts["projection_clone_bytes"],
                r.counts["mail_clone_bytes"]
            );
        }
    }
    Ok(())
}

/// A spawned member's first wake starts before `spawn_batch` returns, so its reads fall on either
/// side of the spawn/work boundary. Only the sum is stable: it is checked on the work row.
fn merge_spawn_statements(rows: &mut [Row]) {
    for i in 1..rows.len() {
        if rows[i - 1].phase == "spawn" && rows[i].phase == "work" {
            let spawn = rows[i - 1]
                .counts
                .insert("statements".into(), 0)
                .unwrap_or(0);
            *rows[i].counts.entry("statements".into()).or_default() += spawn;
        }
    }
}

fn check_row(actual: &Row, expected: &Row) -> anyhow::Result<()> {
    anyhow::ensure!(
        (actual.n, &actual.scenario, &actual.phase)
            == (expected.n, &expected.scenario, &expected.phase),
        "baseline row identity differs"
    );
    for (metric, expected_value) in &expected.counts {
        let value = actual
            .counts
            .get(metric)
            .with_context(|| format!("missing metric {metric}"))?;
        let tolerance = match metric.as_str() {
            "statements" => 2 + actual.n as u64 / 16,
            "bytes" => 3 * (actual.n as u64 + 1),
            _ => 0,
        };
        anyhow::ensure!(
            value.abs_diff(*expected_value) <= tolerance,
            "count regression: {} N={} {} {}={} baseline={} tolerance={}",
            actual.scenario,
            actual.n,
            actual.phase,
            metric,
            value,
            *expected_value,
            tolerance
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_gates_counts_with_documented_noise_but_ignores_time() -> anyhow::Result<()> {
        let expected = Row {
            scenario: "A".into(),
            n: 1,
            phase: "work".into(),
            wall_ms: 1.0,
            counts: BTreeMap::from([
                ("bytes".into(), 100),
                ("events".into(), 2),
                ("statements".into(), 10),
                ("transactions".into(), 1),
            ]),
        };
        let mut actual: Row = serde_json::from_value(serde_json::to_value(&expected)?)?;
        actual.wall_ms = 999999.0;
        actual.counts.insert("statements".into(), 12);
        actual.counts.insert("bytes".into(), 106);
        actual.counts.insert("projection_clones".into(), 10);
        check_row(&actual, &expected)?;
        for (metric, value) in [
            ("bytes", 107),
            ("statements", 13),
            ("events", 3),
            ("transactions", 2),
        ] {
            let mut changed: Row = serde_json::from_value(serde_json::to_value(&expected)?)?;
            changed.counts.insert(metric.into(), value);
            assert!(
                check_row(&changed, &expected).is_err(),
                "{metric} regression must fail"
            );
        }
        Ok(())
    }

    #[test]
    fn statement_tolerance_scales_with_fanout() -> anyhow::Result<()> {
        for (n, tolerance) in [(1, 2), (16, 3), (64, 6)] {
            let expected = Row {
                scenario: "B".into(),
                n,
                phase: "work".into(),
                wall_ms: 0.0,
                counts: BTreeMap::from([("statements".into(), 100)]),
            };
            let mut actual: Row = serde_json::from_value(serde_json::to_value(&expected)?)?;
            actual.counts.insert("statements".into(), 100 + tolerance);
            check_row(&actual, &expected)?;
            actual.counts.insert("statements".into(), 101 + tolerance);
            assert!(
                check_row(&actual, &expected).is_err(),
                "N={n} must reject SQL beyond {tolerance}"
            );
        }
        Ok(())
    }
}
