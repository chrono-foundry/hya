use std::{fs, path::Path};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

/// A registry v1 profile document (`hya bundle install --profile`).
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RegistryProfile {
    schema_version: u32,
    name: String,
    version: String,
    description: String,
    bundles: Vec<String>,
}

const DEFAULT: &[&str] = &[
    "hya/hashline",
    "hya/coding-extras",
    "hya/multi-agent",
    "hya/network",
    "hya/core-skills",
    "hya/core-commands",
    "hya/core-agents",
    "hya/agent-channels",
    "hya/goal",
    "hya/loop",
    "hya/workflow",
    "hya/plan",
    "hya/basic-tui-components",
    "hya/compaction",
    "hya/workspace-files",
    "hya/session-title",
    "hya/provider-anthropic",
    "hya/provider-google",
    "hya/provider-openai",
    "hya/provider-grok",
    "hya/direct-shell",
];

const TUI: &[&str] = &[
    "hya/core-agents",
    "hya/core-skills",
    "hya/core-commands",
    "hya/basic-tui-components",
];
const PROVIDERS: &[&str] = &[
    "hya/provider-anthropic",
    "hya/provider-google",
    "hya/provider-openai",
    "hya/provider-grok",
];
const CODING: &[&str] = &["hya/hashline", "hya/coding-extras", "hya/workspace-files"];

pub fn run(args: Vec<String>) -> anyhow::Result<()> {
    let [flag, out] = args.as_slice() else {
        bail!("usage: generate-profiles --out <DIR>");
    };
    if flag != "--out" || out.is_empty() {
        bail!("usage: generate-profiles --out <DIR>");
    }
    let out = Path::new(out);
    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let minimal = [TUI, PROVIDERS, CODING].concat();

    for (name, description, bundles) in [
        ("default", "All first-party bundles", DEFAULT),
        ("minimal", "Lightweight coding setup", minimal.as_slice()),
        ("providers", "Model providers", PROVIDERS),
        ("tui", "Terminal UI components and static presets", TUI),
    ] {
        let profile = RegistryProfile {
            schema_version: 1,
            name: name.into(),
            version: "1.0.0".into(),
            description: description.into(),
            bundles: bundles.iter().map(|id| (*id).into()).collect(),
        };
        let path = out.join(format!("{name}.json"));
        let json = serde_json::to_string_pretty(&profile)?;
        fs::write(&path, json + "\n").with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn generates_deterministic_registry_profiles() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let generate = |subdir| -> anyhow::Result<_> {
            let dir = temp.path().join(subdir);
            run(vec!["--out".into(), dir.display().to_string()])?;
            Ok(dir)
        };
        let first = generate("first")?;
        let second = generate("second")?;
        let first_party: BTreeSet<_> = DEFAULT.iter().copied().collect();
        assert_eq!(first_party.len(), 21);
        assert_eq!(fs::read_dir(&first)?.count(), 4);

        for (name, count) in [
            ("default", 21),
            ("minimal", 11),
            ("providers", 4),
            ("tui", 4),
        ] {
            let filename = format!("{name}.json");
            let json = fs::read(first.join(&filename))?;
            assert_eq!(json, fs::read(second.join(&filename))?);
            let profile: RegistryProfile = serde_json::from_slice(&json)?;
            assert_eq!(profile.schema_version, 1);
            assert_eq!(profile.name, name);
            assert_eq!(profile.version, "1.0.0");
            assert!(!profile.description.is_empty());
            let ids: BTreeSet<_> = profile.bundles.iter().map(String::as_str).collect();
            assert_eq!(profile.bundles.len(), count);
            assert_eq!(ids.len(), count);
            assert!(ids.is_subset(&first_party));
            if name == "default" {
                assert_eq!(ids, first_party);
            }
        }
        Ok(())
    }
}
