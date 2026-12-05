//! Validate `crates/hya-e2e/matrix.toml` against Track P tests.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const MATRIX_REL: &str = "crates/hya-e2e/matrix.toml";
const TRACK_P_DIR: &str = "crates/hya-e2e/tests/it";

#[derive(Deserialize)]
struct Matrix {
    #[serde(default)]
    scenario: Vec<Scenario>,
    #[serde(default)]
    retired: Vec<Retired>,
}
#[derive(Deserialize)]
struct Scenario {
    id: String,
    title: String,
    track: String,
    path: String,
}
#[derive(Deserialize)]
struct Retired {
    id: String,
    reason: String,
}

pub fn run(_args: Vec<String>) -> Result<()> {
    let root = crate::root();
    let raw = std::fs::read_to_string(root.join(MATRIX_REL))
        .with_context(|| format!("read {MATRIX_REL}"))?;
    let m: Matrix = toml::from_str(&raw).with_context(|| format!("parse {MATRIX_REL}"))?;
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    let mut used: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();

    for id in m
        .scenario
        .iter()
        .map(|s| s.id.as_str())
        .chain(m.retired.iter().map(|r| r.id.as_str()))
    {
        if !seen.insert(id) {
            problems.push(format!("duplicate id `{id}`"));
        }
        if !well_formed_id(id) {
            problems.push(format!(
                "malformed id `{id}` (expected `T<major>.<minor>` or `I.<name>`)"
            ));
        }
        if let Some((maj, min)) = id
            .strip_prefix('T')
            .and_then(|r| r.split_once('.'))
            .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
        {
            used.entry(maj).or_default().insert(min);
        }
    }
    for r in &m.retired {
        if r.reason.trim().is_empty() {
            problems.push(format!("retired id `{}` has an empty reason", r.id));
        }
    }
    for (maj, mins) in &used {
        if let Some(&max) = mins.iter().next_back() {
            let gaps: Vec<_> = (1..=max)
                .filter(|n| !mins.contains(n))
                .map(|n| format!("T{maj}.{n}"))
                .collect();
            if !gaps.is_empty() {
                problems.push(format!(
                    "undeclared numbering gap(s) in the T{maj} series: {}",
                    gaps.join(", ")
                ));
            }
        }
    }

    let mut reg: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for s in &m.scenario {
        if !root.join(&s.path).exists() {
            problems.push(format!(
                "`{}` ({}) points at missing path `{}`",
                s.id, s.title, s.path
            ));
        }
        if s.track == "P" {
            reg.entry(s.path.clone()).or_default().push(&s.id);
        }
    }
    for (path, ids) in &reg {
        let full = root.join(path);
        if full.exists() {
            match count_tests(&full) {
                Ok(0) => problems.push(format!(
                    "`{path}` is registered by {ids:?} but contains no test function"
                )),
                Ok(_) => {}
                Err(e) => problems.push(format!("`{path}`: {e}")),
            }
        }
    }
    match std::fs::read_dir(root.join(TRACK_P_DIR)) {
        Err(_) => problems.push(format!("cannot read {TRACK_P_DIR}")),
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&root) else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                if reg.contains_key(&rel) {
                    continue;
                }
                match count_tests(&path) {
                    Ok(0) => {}
                    Ok(n) => problems.push(format!(
                        "`{rel}` holds {n} test function(s) but no matrix entry references it"
                    )),
                    Err(e) => problems.push(format!("`{rel}`: {e}")),
                }
            }
        }
    }

    if problems.is_empty() {
        println!(
            "matrix-check: ok — {} scenario(s), {} retired id(s)",
            m.scenario.len(),
            m.retired.len()
        );
        return Ok(());
    }
    for p in &problems {
        eprintln!("matrix-check: {p}");
    }
    bail!("{} problem(s) in {MATRIX_REL}", problems.len())
}

fn well_formed_id(id: &str) -> bool {
    if let Some(rest) = id.strip_prefix("I.") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    id.strip_prefix('T')
        .and_then(|r| r.split_once('.'))
        .is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.chars().all(|c| c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_digit())
        })
}

fn count_tests(path: &Path) -> Result<usize> {
    let src = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let (mut count, mut attr) = (0, false);
    for line in src.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with("#[") {
            if line.contains("test") {
                attr = true;
            }
            continue;
        }
        if attr && (line.starts_with("fn ") || line.starts_with("async fn ")) {
            count += 1;
        }
        attr = false;
    }
    Ok(count)
}
