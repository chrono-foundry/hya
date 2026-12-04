//! Deterministic public `.hyabundle` packaging through `hya bundle pack`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, bail, ensure};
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
struct ToolDescriptorHeader {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tools: Vec<NativeTool>,
}

/// Validate one source directory and atomically write canonical public package bytes.
pub fn run(args: Vec<String>) -> anyhow::Result<()> {
    let [source, output] = args.as_slice() else {
        bail!("usage: cargo run -p xtask -- package-bundle <source-directory> <output.hyabundle>");
    };
    pack(hya()?, source.as_ref(), output.as_ref())
}

/// Add a target-specific Rust dynamic library to a native bundle source.
pub fn run_native_library(args: Vec<String>) -> anyhow::Result<()> {
    let [source, library, output] = args.as_slice() else {
        bail!(
            "usage: cargo run -p xtask -- package-native-tool-library <source-directory> <built-library> <output.hyabundle>"
        );
    };
    package_native_library(hya()?, source.as_ref(), library.as_ref(), output.as_ref())
}

/// The `hya` built next to this xtask, else `cargo run` of this checkout's `hya`.
pub(crate) fn hya() -> anyhow::Result<Command> {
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

pub(crate) fn pack(mut hya: Command, source: &Path, output: &Path) -> anyhow::Result<()> {
    let status = hya
        .args(["bundle", "pack"])
        .arg(source)
        .arg(output)
        .status()
        .context("run hya bundle pack")?;
    ensure!(status.success(), "hya bundle pack exited {status}");
    Ok(())
}

/// Package a native bundle source with its built dynamic library at `output`.
///
/// Supports both standardized `runtime: { kind: native }` manifests (with
/// structured `tools/*.{json,yaml}` descriptors and no `native/src/*.rs`
/// entries in `bundle.yaml`) and legacy `exposure.yaml` + `extensions:`
/// manifests.
pub(crate) fn package_native_library(
    hya: Command,
    source: &Path,
    library: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    let staged = stage_native_library(source, library)?;
    pack(hya, staged.path(), output)
}

/// Copy `source` with `library` under `native/` and the manifest naming it.
fn stage_native_library(source: &Path, library: &Path) -> anyhow::Result<tempfile::TempDir> {
    let source_root = source;
    let manifest_path = source_root.join("bundle.yaml");
    let exposure_path = source_root.join("exposure.yaml");
    let mut manifest: Value = serde_norway::from_slice(
        &std::fs::read(&manifest_path)
            .with_context(|| format!("read {}", manifest_path.display()))?,
    )
    .context("parse tool-family bundle manifest")?;
    // A tool family may declare its tools in `exposure.yaml`, in `resources.tools`
    // via structured `tools/` descriptors, or both; an internal bundle without
    // tools (e.g. compaction) has none.
    let exposure_tools = if exposure_path.is_file() {
        let policy: NativePolicy = serde_norway::from_slice(
            &std::fs::read(&exposure_path)
                .with_context(|| format!("read {}", exposure_path.display()))?,
        )
        .context("parse tool-family exposure policy")?;
        if policy.tools.is_empty() {
            bail!("native tool-family policy has no tools");
        }
        policy.tools
    } else {
        Vec::new()
    };
    let root = manifest
        .as_object_mut()
        .context("bundle manifest must be a mapping")?;
    if root.get("kind").and_then(Value::as_str) != Some("Bundle") {
        bail!("native bundle source must be a Bundle");
    }
    let filename = library
        .file_name()
        .and_then(|name| name.to_str())
        .context("native library needs a UTF-8 file name")?;
    let library_path = format!("native/{filename}");

    if let Some(runtime_val) = root.get_mut("runtime") {
        let runtime = runtime_val
            .as_object_mut()
            .context("bundle runtime must be a mapping")?;
        if runtime.get("kind").and_then(Value::as_str) != Some("native") {
            bail!("native library packaging requires `runtime.kind: native`");
        }
        if runtime.get("library").is_some_and(|value| !value.is_null()) {
            bail!("native bundle source already declares `runtime.library`");
        }
        runtime.insert("library".into(), json!(library_path));
    } else if root.contains_key("extensions") {
        bail!(
            "tool-family source uses legacy `extensions`; migrate to `schema_version: 2` and `runtime`"
        );
    } else {
        root.insert(
            "runtime".into(),
            json!({"kind": "native", "library": library_path}),
        );
    }

    let staged = tempfile::tempdir().context("create native bundle staging directory")?;
    copy_tree(source_root, staged.path())?;
    let existing_tools = root
        .get("resources")
        .and_then(|res| res.get("tools"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty());

    if let Some(declared_tools) = existing_tools {
        if !exposure_tools.is_empty() {
            let declared_ids: BTreeSet<&str> = declared_tools
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                .collect();
            let exposure_ids: BTreeSet<&str> = exposure_tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            if declared_ids != exposure_ids {
                bail!(
                    "manifest resources.tools ({declared_ids:?}) does not match exposure.yaml ({exposure_ids:?})"
                );
            }
        }
    } else if !exposure_tools.is_empty() {
        let mut needs_placeholder = false;
        let mut entries = Vec::with_capacity(exposure_tools.len());
        for tool in exposure_tools {
            if let Some(descriptor_path) = find_structured_tool_descriptor(source_root, &tool.name)
            {
                entries.push(json!({"id": tool.name, "path": descriptor_path}));
            } else {
                needs_placeholder = true;
                entries.push(json!({"id": tool.name, "path": "declarations/tool.json"}));
            }
        }
        let resources = root
            .entry("resources")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("resources must be a mapping")?;
        resources.insert("tools".into(), Value::Array(entries));
        if needs_placeholder {
            write_staged(staged.path(), "declarations/tool.json", b"{}")?;
        }
    } else {
        let discovered = discover_structured_tools(source_root)?;
        if !discovered.is_empty() {
            let resources = root
                .entry("resources")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .context("resources must be a mapping")?;
            resources.insert(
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
    let bytes = std::fs::read(library)
        .with_context(|| format!("read built native library {}", library.display()))?;
    write_staged(staged.path(), &library_path, &bytes)?;
    Ok(staged)
}

/// Copy the regular files of a bundle source tree; symlinks are not sources.
fn copy_tree(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        ensure!(
            !kind.is_symlink(),
            "bundle source contains a symlink: {}",
            path.display()
        );
        if kind.is_dir() {
            copy_tree(&path, &to.join(entry.file_name()))?;
        } else if kind.is_file() {
            std::fs::copy(&path, to.join(entry.file_name()))
                .with_context(|| format!("copy {}", path.display()))?;
        }
    }
    Ok(())
}

fn write_staged(root: &Path, relative: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))
}

/// Look for a structured tool descriptor under `tools/` matching `tool_name`.
fn find_structured_tool_descriptor(source_root: &Path, tool_name: &str) -> Option<String> {
    for ext in ["json", "yaml", "yml"] {
        let rel = format!("tools/{tool_name}.{ext}");
        if source_root.join(&rel).is_file() {
            return Some(rel);
        }
    }
    for rel in ["tools/tools.json", "tools/tools.yaml", "tools/tools.yml"] {
        let full = source_root.join(rel);
        if full.is_file()
            && let Ok(bytes) = std::fs::read(&full)
            && let Ok(header) = parse_tool_descriptor_header(rel, &bytes)
            && header.tools.iter().any(|tool| tool.name == tool_name)
        {
            return Some(rel.to_string());
        }
    }
    None
}

/// Discover structured tool descriptors under `source_root/tools/` when no
/// `exposure.yaml` or `resources.tools` is present.
fn discover_structured_tools(source_root: &Path) -> anyhow::Result<Vec<(String, String)>> {
    let tools_dir = source_root.join("tools");
    if !tools_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = std::fs::read_dir(&tools_dir)
        .with_context(|| format!("read {}", tools_dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("list {}", tools_dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") && !name.ends_with(".yaml") && !name.ends_with(".yml") {
            continue;
        }
        let rel = format!("tools/{name}");
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let header = parse_tool_descriptor_header(&rel, &bytes)
            .with_context(|| format!("parse tool descriptor {}", path.display()))?;
        if !header.tools.is_empty() {
            for tool in header.tools {
                found.push((tool.name, rel.clone()));
            }
        } else if let Some(tool_name) = header.name {
            found.push((tool_name, rel));
        }
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(found)
}

fn parse_tool_descriptor_header(rel: &str, bytes: &[u8]) -> anyhow::Result<ToolDescriptorHeader> {
    if rel.ends_with(".json") {
        serde_json::from_slice(bytes).context("parse JSON tool descriptor")
    } else {
        serde_norway::from_slice(bytes).context("parse YAML tool descriptor")
    }
}

#[cfg(test)]
mod native_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn source(manifest: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_staged(dir.path(), "bundle.yaml", manifest.as_bytes()).unwrap();
        for (path, text) in files {
            write_staged(dir.path(), path, text.as_bytes()).unwrap();
        }
        dir
    }

    fn stage(source: &Path) -> anyhow::Result<(tempfile::TempDir, Value)> {
        let library_dir = tempfile::tempdir().unwrap();
        let library = library_dir.path().join("libfixture.so");
        std::fs::write(&library, b"\x7fELF fixture").unwrap();
        let staged = stage_native_library(source, &library)?;
        let manifest =
            serde_norway::from_slice(&std::fs::read(staged.path().join("bundle.yaml")).unwrap())
                .unwrap();
        Ok((staged, manifest))
    }

    #[test]
    fn staged_source_names_the_library_and_keeps_declared_tools_and_bytes() {
        let dir = source(
            "schema_version: 2\nkind: Bundle\nidentity: { id: hya/multi-agent, version: 1.0.0, publisher: hya }\nruntime:\n  kind: native\n  abi_version: 3\nresources:\n  tools:\n    - { id: task, path: tools/task.json }\n",
            &[
                ("tools/task.json", r#"{"name":"task"}"#),
                ("native/src/lib.rs", ""),
            ],
        );
        let (staged, manifest) = stage(dir.path()).unwrap();
        assert_eq!(manifest["runtime"]["library"], "native/libfixture.so");
        assert_eq!(manifest["runtime"]["abi_version"], 3);
        assert_eq!(
            manifest["resources"]["tools"],
            json!([{"id": "task", "path": "tools/task.json"}])
        );
        assert_eq!(
            std::fs::read(staged.path().join("native/libfixture.so")).unwrap(),
            b"\x7fELF fixture"
        );
        assert!(staged.path().join("tools/task.json").is_file());
        assert!(staged.path().join("native/src/lib.rs").is_file());
    }

    #[test]
    fn structured_tool_descriptors_are_declared_when_the_manifest_has_none() {
        let dir = source(
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/net, version: 1.0.0, publisher: acme }\nruntime:\n  kind: native\n",
            &[
                ("tools/webfetch.json", r#"{"name":"webfetch"}"#),
                ("tools/pair.yaml", "tools: [{ name: b }, { name: a }]\n"),
            ],
        );
        let (_staged, manifest) = stage(dir.path()).unwrap();
        assert_eq!(
            manifest["resources"]["tools"],
            json!([
                {"id": "a", "path": "tools/pair.yaml"},
                {"id": "b", "path": "tools/pair.yaml"},
                {"id": "webfetch", "path": "tools/webfetch.json"},
            ])
        );
    }

    #[test]
    fn exposure_tools_get_descriptors_or_a_placeholder() {
        let dir = source(
            "schema_version: 2\nkind: Bundle\nidentity: { id: hya/x, version: 1.0.0, publisher: hya }\n",
            &[
                (
                    "exposure.yaml",
                    "tools: [{ name: fetch }, { name: other }]\n",
                ),
                ("tools/fetch.json", r#"{"name":"fetch"}"#),
            ],
        );
        let (staged, manifest) = stage(dir.path()).unwrap();
        assert_eq!(
            manifest["runtime"],
            json!({"kind": "native", "library": "native/libfixture.so"})
        );
        assert_eq!(
            manifest["resources"]["tools"],
            json!([
                {"id": "fetch", "path": "tools/fetch.json"},
                {"id": "other", "path": "declarations/tool.json"},
            ])
        );
        assert_eq!(
            std::fs::read(staged.path().join("declarations/tool.json")).unwrap(),
            b"{}"
        );
    }

    #[test]
    fn rejects_legacy_extensions_and_a_declared_library() {
        for manifest in [
            "kind: Bundle\nextensions: []\n",
            "kind: Bundle\nruntime: { kind: native, library: native/old.so }\n",
            "kind: Bundle\nruntime: { kind: process }\n",
            "kind: Profile\n",
        ] {
            let dir = source(manifest, &[]);
            assert!(stage(dir.path()).is_err(), "{manifest}");
        }
    }
}
