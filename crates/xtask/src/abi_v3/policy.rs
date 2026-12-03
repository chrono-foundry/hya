use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use hya_native_v3_wire::lifecycle::{Interface, Ledger, Lifecycle, release_minor};
use serde::Deserialize;

use crate::gen_native::Service;

pub(crate) const LEDGER_PATH: &str = "crates/hya-native-v3-wire/src/lifecycle.json";

pub(crate) struct Policy {
    pub(super) ledger: Ledger,
}

impl Policy {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct Versions {
            version: String,
        }
        // versions.toml is also the release clock for the CLI's embedded version.
        let versions: Versions = toml::from_str(&fs::read_to_string(root.join("versions.toml"))?)
            .context("parse versions.toml host version")?;
        let version = semver::Version::parse(&versions.version).context("parse host release")?;
        ensure!(
            version.major == 0,
            "expected a 0.x host release for the Native ABI v3 ledger"
        );
        let ledger = serde_json::from_str(&fs::read_to_string(root.join(LEDGER_PATH))?)
            .context("parse Native ABI v3 lifecycle ledger")?;
        Self::new(ledger, version.minor)
    }

    pub(super) fn new(ledger: Ledger, host_minor: u64) -> Result<Self> {
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        for entry in &ledger.interfaces {
            ensure!(
                entry.id != 0 && ids.insert(entry.id) && names.insert(&entry.name),
                "duplicate or zero interface ID/name in ledger: {} ({})",
                entry.name,
                entry.id
            );
            ensure!(entry.revision > 0, "{} has a zero revision", entry.name);
            let interface_intro = check_lifecycle(entry.lifecycle(), host_minor)
                .with_context(|| entry.name.clone())?;
            let mut ids = BTreeSet::new();
            let mut names = BTreeSet::new();
            for method in &entry.methods {
                let name = format!("{}.{}", entry.name, method.name);
                ensure!(
                    method.id != 0 && ids.insert(method.id) && names.insert(&method.name),
                    "duplicate or zero method ID/name in ledger: {name} ({})",
                    method.id
                );
                ensure!(
                    (1..=entry.revision).contains(&method.revision),
                    "{name} has an invalid method revision {}",
                    method.revision
                );
                let method_intro = check_lifecycle(method.lifecycle(), host_minor)
                    .with_context(|| name.clone())?;
                ensure!(
                    method_intro >= interface_intro,
                    "{name} predates its interface"
                );
            }
        }
        Ok(Self { ledger })
    }

    fn interface(&self, id: u32, name: &str) -> Option<&Interface> {
        self.ledger
            .interfaces
            .iter()
            .find(|row| row.id == id && row.name == name)
    }

    pub(crate) fn retired_interface(&self, id: u32, name: &str) -> bool {
        self.interface(id, name).is_some_and(|row| row.retired)
    }

    pub(crate) fn retired_method(
        &self,
        id: u32,
        name: &str,
        method_id: u32,
        method_name: &str,
    ) -> bool {
        self.interface(id, name).is_some_and(|row| {
            row.methods.iter().any(|method| {
                method.id == method_id && method.name == method_name && method.retired
            })
        })
    }

    pub(super) fn check_live(&self, live: &BTreeMap<u32, (String, Service)>) -> Result<()> {
        for (&id, (package, service)) in live {
            let name = format!("{package}.{}", service.name);
            let entry = self
                .ledger
                .interfaces
                .iter()
                .find(|row| row.id == id)
                .with_context(|| format!("missing ledger entry for {name} (interface ID {id})"))?;
            ensure!(
                !entry.retired,
                "reused retired interface ID {id} ({name}, formerly {})",
                entry.name
            );
            ensure!(
                entry.name == name,
                "ledger assignment differs for {name} (interface ID {id})"
            );
            let revision = service
                .options
                .as_ref()
                .context("missing interface assignment")?
                .revision();
            ensure!(
                entry.revision == revision,
                "{name} ledger revision must be {revision}"
            );
            for method in &service.methods {
                let options = method
                    .options
                    .as_ref()
                    .context("missing method assignment")?;
                let method_id = options.id;
                let row = entry
                    .methods
                    .iter()
                    .find(|row| row.id == method_id)
                    .with_context(|| {
                        format!(
                            "missing ledger entry for {name}.{} (method ID {method_id})",
                            method.name
                        )
                    })?;
                ensure!(
                    !row.retired,
                    "reused retired method ID {method_id} in {name}"
                );
                ensure!(
                    row.name == method.name && row.revision == options.revision(),
                    "ledger assignment differs for {name}.{} (method ID {method_id})",
                    method.name
                );
            }
        }

        for entry in &self.ledger.interfaces {
            if entry.retired {
                continue;
            }
            let (_, service) = live.get(&entry.id).with_context(|| {
                format!(
                    "ledger interface {} is absent without retirement",
                    entry.name
                )
            })?;
            for row in &entry.methods {
                let present = service.methods.iter().any(|method| {
                    method
                        .options
                        .as_ref()
                        .is_some_and(|assignment| assignment.id == row.id)
                });
                ensure!(
                    present || row.retired,
                    "ledger method {}.{} is absent without retirement",
                    entry.name,
                    row.name
                );
            }
        }
        Ok(())
    }
}

fn check_lifecycle(lifecycle: Lifecycle<'_>, host_minor: u64) -> Result<u64> {
    let parse = |release: &str| {
        release_minor(release)
            .with_context(|| format!("expected canonical host release 0.<minor>.0, got {release}"))
    };
    let introduced = parse(lifecycle.introduced_in)?;
    ensure!(
        introduced <= host_minor,
        "introduced_in is after the current host minor"
    );
    match (lifecycle.deprecated_in, lifecycle.remove_after) {
        (Some(deprecated), Some(removal)) => {
            let deprecated = parse(deprecated)?;
            let removal = parse(removal)?;
            ensure!(
                (introduced..=host_minor).contains(&deprecated),
                "deprecated_in must be between introduced_in and the current host minor"
            );
            ensure!(
                removal
                    .checked_sub(deprecated)
                    .is_some_and(|distance| distance >= 3),
                "remove_after must be at least three host minor releases after deprecated_in"
            );
            ensure!(
                !lifecycle.retired || host_minor > removal,
                "retirement requires a host release after 0.{removal}.0"
            );
        }
        (None, None) => ensure!(
            !lifecycle.retired,
            "retirement requires deprecated_in and remove_after"
        ),
        _ => anyhow::bail!("deprecated_in and remove_after must be set together"),
    }
    Ok(introduced)
}
