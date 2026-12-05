//! Deterministic public `.hyabundle` packaging through `hya bundle pack`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct NativePolicy {
    tools: Vec<NativeTool>,
}
#[derive(Deserialize)]
struct NativeTool {
    name: String,
}
#[derive(Deserialize)]
struct ToolHeader {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tools: Vec<NativeTool>,
}

pub fn run(args: Vec<String>) -> Result<()> {
    let [src, out] = args.as_slice() else {
        bail!("usage: cargo run -p xtask -- package-bundle <source-directory> <output.hyabundle>");
    };
    pack(hya()?, src.as_ref(), out.as_ref())
}

pub fn run_native_library(args: Vec<String>) -> Result<()> {
    let [src, lib, out] = args.as_slice() else {
        bail!(
            "usage: cargo run -p xtask -- package-native-tool-library <source-directory> <built-library> <output.hyabundle>"
        );
    };
    let staged = stage_native_library(src.as_ref(), lib.as_ref())?;
    pack(hya()?, staged.path(), out.as_ref())
}

fn hya() -> Result<Command> {
    let sibling = std::env::current_exe()?.with_file_name("hya");
    if sibling.is_file() {
        return Ok(Command::new(sibling));
    }
    let mut cargo = Command::new("cargo");
    cargo
        .args(["run", "--quiet", "--manifest-path"])
        .arg(crate::root().join("Cargo.toml"))
        .args(["-p", "hya-backend", "--bin", "hya"]);
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    cargo.arg("--");
    Ok(cargo)
}

fn pack(mut hya: Command, source: &Path, output: &Path) -> Result<()> {
    let status = hya
        .args(["bundle", "pack"])
        .arg(source)
        .arg(output)
        .status()
        .context("run hya bundle pack")?;
    ensure!(status.success(), "hya bundle pack exited {status}");
    Ok(())
}

fn stage_native_library(source: &Path, library: &Path) -> Result<tempfile::TempDir> {
    let mut manifest: Value =
        serde_norway::from_slice(&std::fs::read(source.join("bundle.yaml"))?)?;
    let exposure_tools = if source.join("exposure.yaml").is_file() {
        let p: NativePolicy =
            serde_norway::from_slice(&std::fs::read(source.join("exposure.yaml"))?)?;
        ensure!(
            !p.tools.is_empty(),
            "native tool-family policy has no tools"
        );
        p.tools
    } else {
        Vec::new()
    };

    let root = manifest
        .as_object_mut()
        .context("bundle manifest must be a mapping")?;
    ensure!(
        root.get("kind").and_then(Value::as_str) == Some("Bundle"),
        "native bundle source must be a Bundle"
    );
    let filename = library
        .file_name()
        .and_then(|n| n.to_str())
        .context("native library needs a UTF-8 file name")?;
    let lib_path = format!("native/{filename}");

    if let Some(rt) = root.get_mut("runtime") {
        let rt = rt
            .as_object_mut()
            .context("bundle runtime must be a mapping")?;
        ensure!(
            rt.get("kind").and_then(Value::as_str) == Some("native"),
            "native library packaging requires `runtime.kind: native`"
        );
        ensure!(
            rt.get("library").is_none_or(Value::is_null),
            "native bundle source already declares `runtime.library`"
        );
        rt.insert("library".into(), json!(lib_path));
    } else if root.contains_key("extensions") {
        bail!(
            "tool-family source uses legacy `extensions`; migrate to `schema_version: 2` and `runtime`"
        );
    } else {
        root.insert(
            "runtime".into(),
            json!({"kind": "native", "library": lib_path}),
        );
    }

    let staged = tempfile::tempdir()?;
    copy_tree(source, staged.path())?;
    let existing = root
        .get("resources")
        .and_then(|r| r.get("tools"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    if let Some(declared) = existing {
        if !exposure_tools.is_empty() {
            let d_ids: BTreeSet<_> = declared
                .iter()
                .filter_map(|e| e.get("id").and_then(Value::as_str))
                .collect();
            let e_ids: BTreeSet<_> = exposure_tools.iter().map(|t| t.name.as_str()).collect();
            ensure!(
                d_ids == e_ids,
                "manifest resources.tools ({d_ids:?}) does not match exposure.yaml ({e_ids:?})"
            );
        }
    } else if !exposure_tools.is_empty() {
        let mut placeholder = false;
        let entries: Vec<_> = exposure_tools
            .into_iter()
            .map(|t| {
                let path = find_descriptor(source, &t.name).unwrap_or_else(|| {
                    placeholder = true;
                    "declarations/tool.json".into()
                });
                json!({"id": t.name, "path": path})
            })
            .collect();
        root.entry("resources")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("resources must be a mapping")?
            .insert("tools".into(), Value::Array(entries));
        if placeholder {
            write_staged(staged.path(), "declarations/tool.json", b"{}")?;
        }
    } else {
        let discovered = discover_tools(source)?;
        if !discovered.is_empty() {
            root.entry("resources")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .context("resources must be a mapping")?
                .insert(
                    "tools".into(),
                    Value::Array(
                        discovered
                            .into_iter()
                            .map(|(id, path)| json!({"id": id, "path": path}))
                            .collect(),
                    ),
                );
        }
    }

    write_staged(
        staged.path(),
        "bundle.yaml",
        serde_norway::to_string(&manifest)?.as_bytes(),
    )?;
    write_staged(staged.path(), &lib_path, &std::fs::read(library)?)?;
    Ok(staged)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (path, kind) = (entry.path(), entry.file_type()?);
        ensure!(
            !kind.is_symlink(),
            "bundle source contains a symlink: {}",
            path.display()
        );
        if kind.is_dir() {
            copy_tree(&path, &to.join(entry.file_name()))?;
        } else if kind.is_file() {
            std::fs::copy(&path, to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn write_staged(root: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::write(&p, bytes)?)
}

fn find_descriptor(root: &Path, name: &str) -> Option<String> {
    for ext in ["json", "yaml", "yml"] {
        let rel = format!("tools/{name}.{ext}");
        if root.join(&rel).is_file() {
            return Some(rel);
        }
    }
    for rel in ["tools/tools.json", "tools/tools.yaml", "tools/tools.yml"] {
        if let Ok(bytes) = std::fs::read(root.join(rel))
            && let Ok(h) = parse_header(rel, &bytes)
            && h.tools.iter().any(|t| t.name == name)
        {
            return Some(rel.into());
        }
    }
    None
}

fn discover_tools(root: &Path) -> Result<Vec<(String, String)>> {
    let dir = root.join("tools");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<_> = std::fs::read_dir(&dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.path();
        let Some(name) = path.is_file().then(|| path.file_name()?.to_str()).flatten() else {
            continue;
        };
        if !matches!(
            Path::new(name).extension().and_then(|e| e.to_str()),
            Some("json" | "yaml" | "yml")
        ) {
            continue;
        }
        let rel = format!("tools/{name}");
        let h = parse_header(&rel, &std::fs::read(&path)?)?;
        if !h.tools.is_empty() {
            found.extend(h.tools.into_iter().map(|t| (t.name, rel.clone())));
        } else if let Some(n) = h.name {
            found.push((n, rel));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

fn parse_header(rel: &str, bytes: &[u8]) -> Result<ToolHeader> {
    if rel.ends_with(".json") {
        Ok(serde_json::from_slice(bytes)?)
    } else {
        Ok(serde_norway::from_slice(bytes)?)
    }
}

#[cfg(test)]
mod native_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn stage(manifest: &str, files: &[(&str, &str)]) -> Result<(tempfile::TempDir, Value)> {
        let src = tempfile::tempdir().unwrap();
        write_staged(src.path(), "bundle.yaml", manifest.as_bytes()).unwrap();
        for (p, t) in files {
            write_staged(src.path(), p, t.as_bytes()).unwrap();
        }
        let lib_dir = tempfile::tempdir().unwrap();
        let lib = lib_dir.path().join("libfixture.so");
        std::fs::write(&lib, b"\x7fELF fixture").unwrap();
        let staged = stage_native_library(src.path(), &lib)?;
        let m =
            serde_norway::from_slice(&std::fs::read(staged.path().join("bundle.yaml")).unwrap())
                .unwrap();
        Ok((staged, m))
    }

    #[test]
    fn stages_declared_discovered_and_exposure_native_bundles() {
        let (s1, m1) = stage(
            "schema_version: 2\nkind: Bundle\nidentity: { id: hya/a, version: 1.0.0, publisher: hya }\nruntime:\n  kind: native\n  abi_version: 3\nresources:\n  tools:\n    - { id: task, path: tools/task.json }\n",
            &[("tools/task.json", r#"{"name":"task"}"#)],
        ).unwrap();
        assert_eq!(m1["runtime"]["library"], "native/libfixture.so");
        assert_eq!(
            std::fs::read(s1.path().join("native/libfixture.so")).unwrap(),
            b"\x7fELF fixture"
        );

        let (_, m2) = stage(
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/net, version: 1.0.0, publisher: acme }\nruntime:\n  kind: native\n",
            &[("tools/webfetch.json", r#"{"name":"webfetch"}"#), ("tools/pair.yaml", "tools: [{ name: b }, { name: a }]\n")],
        ).unwrap();
        assert_eq!(
            m2["resources"]["tools"],
            json!([{"id":"a","path":"tools/pair.yaml"},{"id":"b","path":"tools/pair.yaml"},{"id":"webfetch","path":"tools/webfetch.json"}])
        );

        let (s3, m3) = stage(
            "schema_version: 2\nkind: Bundle\nidentity: { id: hya/x, version: 1.0.0, publisher: hya }\n",
            &[("exposure.yaml", "tools: [{ name: fetch }, { name: other }]\n"), ("tools/fetch.json", r#"{"name":"fetch"}"#)],
        ).unwrap();
        assert_eq!(
            m3["resources"]["tools"],
            json!([{"id":"fetch","path":"tools/fetch.json"},{"id":"other","path":"declarations/tool.json"}])
        );
        assert_eq!(
            std::fs::read(s3.path().join("declarations/tool.json")).unwrap(),
            b"{}"
        );

        for bad in [
            "kind: Bundle\nextensions: []\n",
            "kind: Bundle\nruntime: { kind: native, library: native/old.so }\n",
            "kind: Bundle\nruntime: { kind: process }\n",
            "kind: Profile\n",
        ] {
            assert!(stage(bad, &[]).is_err(), "{bad}");
        }
    }
}
