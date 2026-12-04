//! Core rings (ADR-0040): R0 context kernel ← R1 injection host ← R2 serving
//! surface. The crate-to-ring map in `crates/xtask/boundary.toml` drives the
//! dependency-direction rule of the boundary guard.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, bail};
use serde::Deserialize;

/// Where each core directory sits. Entries are directories relative to the
/// workspace root (`crates/<name>`, `packages/<name>`, `proto`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rings {
    r0: Vec<String>,
    r1: Vec<String>,
    r2: Vec<String>,
    /// The `hya` executable and the `hya-migration` mode linked into it:
    /// composes R2 with bundle tooling and the client library; only entry
    /// crates may depend on entry crates.
    entry: Vec<String>,
    clients: Vec<String>,
    bundle_sdk: Vec<String>,
    /// Bundle authoring/installation tooling (not core).
    bundle_tooling: Vec<String>,
    /// Repository tooling and test harnesses (not core).
    repo_tooling: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Ring(u8),
    Entry,
    Client,
    BundleSdk,
    NativeWire,
    BundleTooling,
    RepoTooling,
}

impl Place {
    /// Whether code in `self` may depend on code in `dep`.
    fn may_depend_on(self, dep: Place) -> bool {
        match (self, dep) {
            (Place::BundleSdk, Place::NativeWire) => true,
            (Place::BundleSdk | Place::NativeWire, _) => false,
            (Place::RepoTooling, _) => true,
            (_, Place::BundleSdk) => false,
            (_, Place::NativeWire) => true,
            (Place::Ring(own), Place::Ring(other)) => other <= own,
            (Place::Ring(_), _) => false,
            (Place::Entry, _) => true,
            (Place::Client, Place::Ring(_) | Place::Client) => true,
            (Place::Client, _) => false,
            (Place::BundleTooling, Place::Ring(_) | Place::BundleTooling) => true,
            (Place::BundleTooling, _) => false,
        }
    }
}

impl Rings {
    fn places(&self) -> BTreeMap<&str, Place> {
        let groups = [
            (&self.r0, Place::Ring(0)),
            (&self.r1, Place::Ring(1)),
            (&self.r2, Place::Ring(2)),
            (&self.entry, Place::Entry),
            (&self.clients, Place::Client),
            (&self.bundle_sdk, Place::BundleSdk),
            (&self.bundle_tooling, Place::BundleTooling),
            (&self.repo_tooling, Place::RepoTooling),
        ];
        groups
            .into_iter()
            .flat_map(|(dirs, place)| {
                dirs.iter().map(move |dir| {
                    let place = if dir == "crates/hya-native-v3-wire" {
                        Place::NativeWire
                    } else {
                        place
                    };
                    (dir.as_str(), place)
                })
            })
            .collect()
    }
}

/// Ring-direction violations: directory → workspace crates/packages it may not
/// depend on (top-level and `[target.*]` Cargo `dependencies`/`build-dependencies`,
/// plus `packages/*/package.json` workspace dependencies). Every directory under
/// `crates/` and `packages/` must be mapped once, and every mapped directory
/// must exist on disk.
pub fn violations(
    root: &Path,
    rings: &Rings,
) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let places = rings.places();
    let mapped: usize = [
        &rings.r0,
        &rings.r1,
        &rings.r2,
        &rings.entry,
        &rings.clients,
        &rings.bundle_sdk,
        &rings.bundle_tooling,
        &rings.repo_tooling,
    ]
    .iter()
    .map(|dirs| dirs.len())
    .sum();
    if mapped != places.len() {
        bail!("a directory is mapped to more than one ring in [rings]");
    }
    let missing: Vec<&str> = places
        .keys()
        .copied()
        .filter(|dir| !root.join(dir).is_dir())
        .collect();
    if !missing.is_empty() {
        bail!("mapped [rings] directories do not exist on disk: {missing:?}");
    }
    let mut dirs = Vec::new();
    for parent in ["crates", "packages"] {
        let parent_dir = root.join(parent);
        if !parent_dir.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&parent_dir).with_context(|| format!("read {parent}/"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(format!("{parent}/{}", entry.file_name().to_string_lossy()));
            }
        }
    }
    let unmapped: Vec<_> = dirs
        .iter()
        .filter(|d| !places.contains_key(d.as_str()))
        .collect();
    if !unmapped.is_empty() {
        bail!("not in any [rings] group: {unmapped:?}");
    }

    // 1. Cargo crates under `crates/` (top-level and `[target.*]` tables).
    let mut by_crate_name = BTreeMap::new();
    let mut manifests = Vec::new();
    for dir in dirs.iter().filter(|d| d.starts_with("crates/")) {
        let manifest = root.join(dir).join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let value: toml::Value = toml::from_str(&std::fs::read_to_string(&manifest)?)
            .with_context(|| format!("parse {}", manifest.display()))?;
        if let Some(name) = value
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            by_crate_name.insert(name.to_owned(), places[dir.as_str()]);
        }
        manifests.push((dir.clone(), value));
    }
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (dir, value) in manifests {
        let own = places[dir.as_str()];
        let mut bad = BTreeSet::new();
        let mut tables = Vec::new();
        for key in ["dependencies", "build-dependencies", "dev-dependencies"] {
            if key == "dev-dependencies" && own != Place::BundleSdk {
                continue;
            }
            tables.extend(value.get(key).and_then(toml::Value::as_table));
        }
        if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
            for target in targets.values() {
                for key in ["dependencies", "build-dependencies", "dev-dependencies"] {
                    if key == "dev-dependencies" && own != Place::BundleSdk {
                        continue;
                    }
                    tables.extend(target.get(key).and_then(toml::Value::as_table));
                }
            }
        }
        for table in tables {
            for (key, spec) in table {
                let name = spec
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(key);
                if let Some(&dep) = by_crate_name.get(name)
                    && !own.may_depend_on(dep)
                {
                    bad.insert(name.to_owned());
                }
            }
        }
        if !bad.is_empty() {
            found.insert(dir, bad);
        }
    }

    // 2. Workspace JS/TS packages under `packages/*/package.json`.
    let mut by_pkg_name = BTreeMap::new();
    let mut pkg_manifests = Vec::new();
    for dir in dirs.iter().filter(|d| d.starts_with("packages/")) {
        let manifest = root.join(dir).join("package.json");
        if !manifest.is_file() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&manifest)?)
            .with_context(|| format!("parse {}", manifest.display()))?;
        if let Some(name) = value.get("name").and_then(serde_json::Value::as_str) {
            by_pkg_name.insert(name.to_owned(), places[dir.as_str()]);
        }
        pkg_manifests.push((dir.clone(), value));
    }
    for (dir, value) in pkg_manifests {
        let own = places[dir.as_str()];
        let mut bad = BTreeSet::new();
        for section in ["dependencies", "optionalDependencies", "peerDependencies"] {
            if let Some(deps) = value.get(section).and_then(serde_json::Value::as_object) {
                for (dep_name, dep_spec) in deps {
                    let target_place = by_pkg_name.get(dep_name).copied().or_else(|| {
                        dep_spec
                            .as_str()
                            .and_then(|spec| resolve_file_dep_place(root, &dir, spec, &places))
                    });
                    if let Some(dep_place) = target_place
                        && !own.may_depend_on(dep_place)
                    {
                        bad.insert(dep_name.clone());
                    }
                }
            }
        }
        if !bad.is_empty() {
            found.entry(dir).or_default().extend(bad);
        }
    }

    Ok(found)
}

fn resolve_file_dep_place(
    root: &Path,
    from_dir: &str,
    spec: &str,
    places: &BTreeMap<&str, Place>,
) -> Option<Place> {
    let rel = spec.strip_prefix("file:")?;
    let resolved = root.join(from_dir).join(rel);
    let canonical = std::fs::canonicalize(&resolved).ok()?;
    let canonical_root = std::fs::canonicalize(root).ok()?;
    let rel_from_root = canonical
        .strip_prefix(&canonical_root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    places.get(rel_from_root.as_str()).copied()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn sdk_only_depends_on_the_zero_host_dependency_wire_crate() {
        assert!(Place::BundleSdk.may_depend_on(Place::NativeWire));
        for place in [
            Place::Ring(0),
            Place::Ring(1),
            Place::Ring(2),
            Place::Entry,
            Place::Client,
            Place::BundleSdk,
            Place::BundleTooling,
            Place::RepoTooling,
        ] {
            assert!(!Place::BundleSdk.may_depend_on(place));
            assert!(!Place::NativeWire.may_depend_on(place));
        }
        assert!(!Place::NativeWire.may_depend_on(Place::NativeWire));
    }

    #[test]
    fn inner_ring_must_not_depend_outward() {
        assert!(Place::Ring(1).may_depend_on(Place::Ring(0)));
        assert!(!Place::Ring(0).may_depend_on(Place::Ring(1)));
        assert!(!Place::Ring(2).may_depend_on(Place::Client));
        assert!(!Place::Ring(1).may_depend_on(Place::BundleTooling));
        assert!(Place::Entry.may_depend_on(Place::BundleTooling));
        assert!(!Place::Ring(2).may_depend_on(Place::Entry));
        assert!(Place::Entry.may_depend_on(Place::Entry));
    }

    #[test]
    fn rejects_missing_mapped_directories() {
        let dir = tempfile::tempdir().unwrap();
        let rings = Rings {
            r0: vec!["crates/does-not-exist".to_owned()],
            ..Rings::default()
        };
        let err = violations(dir.path(), &rings).unwrap_err().to_string();
        assert!(
            err.contains("do not exist on disk"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn catches_illegal_target_cargo_and_package_json_edges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "crates/inner/Cargo.toml",
            r#"[package]
name = "inner"
[target.'cfg(unix)'.dependencies]
outer = { path = "../outer" }
"#,
        );
        write("crates/outer/Cargo.toml", "[package]\nname = \"outer\"\n");
        write(
            "packages/core-js/package.json",
            r#"{ "name": "@demo/core-js", "dependencies": { "@demo/client-ui": "workspace:*" } }"#,
        );
        write(
            "packages/client-ui/package.json",
            r#"{ "name": "@demo/client-ui" }"#,
        );

        let rings = Rings {
            r0: vec!["crates/inner".to_owned()],
            r1: vec!["crates/outer".to_owned(), "packages/core-js".to_owned()],
            clients: vec!["packages/client-ui".to_owned()],
            ..Rings::default()
        };
        let found = violations(root, &rings).expect("scan violations");
        assert_eq!(
            found.get("crates/inner"),
            Some(&BTreeSet::from(["outer".to_owned()]))
        );
        assert_eq!(
            found.get("packages/core-js"),
            Some(&BTreeSet::from(["@demo/client-ui".to_owned()]))
        );
    }
}
