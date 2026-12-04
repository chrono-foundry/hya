//! Offline/authoring bundle source preparation for hyabundle v2.
//!
//! The runtime reaches it only through the source-preparer hook, so a process
//! that does not install it only decodes and verifies pre-prepared catalogs. Call [`install_source_preparer`] at process
//! startup when dev-mode source directories or project `.hya/bundles` hot-reload
//! need on-the-fly preparation.

mod extensions;
mod parse;
mod resources;
mod source;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use crate::validation::{
    PREPARED_FORMAT_VERSION, digest_bytes, normalize_source_path, set_bundle_digest, validate_apis,
    validate_cli, validate_identity, validate_overrides, validate_permission_modes,
    validate_relations, validate_resource_views, validate_schemas, validate_tui,
};
use crate::{
    Bundle, BundleError, BundleSource, PreparedApi, PreparedCatalog, PreparedCheck,
    PreparedPermissionMode, PreparedResource, PreparedRuntimeKind, PreparedSchema,
    PreparedTuiExtension, SourceFile, closure_paths,
};
use hya_native_v3_wire::domain::AgentName;

use self::extensions::{ResolvedRuntime, resolve_runtime};
use self::parse::{parse_source, resolve_namespace, split_markdown};
use self::resources::{
    PreparedResourceSets, prepare_agent, prepare_resource_sets, resolve_catalog_references,
    resolve_source_agent_entry,
};
use self::source::{ParsedSource, SourceCheck, SourceResource};

pub use self::source::SourceTuiExtension;

/// Register [`prepare_package`] and [`read_bundle_identity`] with `hya-bundle`
/// so dev-mode source directories and project hot-reload can prepare raw trees.
pub fn install_source_preparer() {
    crate::register_source_preparer(prepare_package, read_bundle_identity);
}

fn reject_removed_exposure(
    bundle_id: &str,
    files: &BTreeMap<String, Vec<u8>>,
    assets: &[SourceResource],
) -> Result<(), BundleError> {
    if let Some(path) = files
        .keys()
        .find(|path| *path == "exposure.yaml" || path.ends_with("/exposure.yaml"))
    {
        return Err(BundleError::InvalidManifest {
            source_name: bundle_id.to_string(),
            detail: format!(
                "`{path}` is not allowed: `exposure.yaml` was removed in hyabundle schema_version 2; declare tools under `resources.tools` instead"
            ),
        });
    }
    for asset in assets {
        let path_is_exposure = normalize_source_path(bundle_id, &asset.path)
            .ok()
            .is_some_and(|path| path == "exposure.yaml" || path.ends_with("/exposure.yaml"));
        if asset.id == "exposure"
            || asset.aliases.iter().any(|alias| alias == "exposure")
            || path_is_exposure
        {
            return Err(BundleError::InvalidManifest {
                source_name: bundle_id.to_string(),
                detail: "`assets` entry `exposure` / `exposure.yaml` was removed in hyabundle schema_version 2; declare tools under `resources.tools` instead".to_string(),
            });
        }
    }
    Ok(())
}

/// Read manifest identity before preparing resources or starting providers.
pub fn read_bundle_identity(root: &std::path::Path) -> Result<(String, String), BundleError> {
    let yaml = root.join("bundle.yaml");
    let path = if yaml.exists() {
        yaml
    } else {
        root.join("bundle.hya.md")
    };
    let text = std::fs::read_to_string(&path).map_err(|error| BundleError::Io {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    let manifest_text = if path.extension().is_some_and(|ext| ext == "md") {
        split_markdown(&text)
            .ok_or_else(|| BundleError::InvalidManifest {
                source_name: path.display().to_string(),
                detail: "bundle.hya.md requires YAML frontmatter".into(),
            })?
            .0
    } else {
        &text
    };
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: path.display().to_string(),
        detail,
    };
    let manifest: serde_json::Value =
        serde_norway::from_str(manifest_text).map_err(|error| invalid(error.to_string()))?;
    let kind = manifest["kind"]
        .as_str()
        .ok_or_else(|| invalid("kind must be a string".into()))?;
    if kind != "Bundle" {
        return Err(BundleError::WrongKind {
            source_name: path.display().to_string(),
            found: kind.to_string(),
        });
    }
    let id = manifest["identity"]["id"]
        .as_str()
        .ok_or_else(|| invalid("identity.id must be a string".into()))?;
    let namespace = match manifest.get("namespace") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(invalid("namespace must be a string".into())),
    };
    let namespace = resolve_namespace(id, id, &namespace)?;
    Ok((id.to_string(), namespace))
}

fn prepared_check(check: &SourceCheck) -> PreparedCheck {
    PreparedCheck {
        command: check.command.clone(),
        timeout_secs: check.timeout_secs,
    }
}

/// Validate and deterministically prepare one installable package source.
///
/// # Errors
///
/// Returns a typed error when the source, Agents, resources, or canonical
/// prepared representation is invalid.
pub fn prepare_package(source: BundleSource) -> Result<PreparedCatalog, BundleError> {
    let parsed = parse_source(source)?;
    prepare_parsed(parsed)
}

/// Prepare `source` once and return both the [`PreparedCatalog`] and its
/// declared source closure (normalized paths, sorted by path), avoiding
/// redundant source cloning and double preparation.
///
/// # Errors
///
/// Returns a typed error when the source does not prepare, repeats a normalized
/// path, or lacks a referenced file.
pub fn package_closure_with_prepared(
    source: &BundleSource,
) -> Result<(PreparedCatalog, Vec<SourceFile>), BundleError> {
    let mut by_path = BTreeMap::new();
    for file in source.files() {
        let path = normalize_source_path("public-package", file.path())?;
        if by_path.insert(path.clone(), file.bytes()).is_some() {
            return Err(BundleError::DuplicateSourcePath {
                source_name: "public-package".to_string(),
                path,
            });
        }
    }
    let manifest = if by_path.contains_key("bundle.yaml") {
        "bundle.yaml"
    } else {
        "bundle.hya.md"
    };
    let prepared = prepare_package(source.clone())?;
    let files = closure_paths(&prepared, manifest)
        .into_iter()
        .map(|path| {
            let bytes =
                by_path
                    .remove(path.as_str())
                    .ok_or_else(|| BundleError::MissingReference {
                        bundle_id: "public-package".to_string(),
                        path: path.clone(),
                    })?;
            Ok(SourceFile::new(path, bytes.to_vec()))
        })
        .collect::<Result<Vec<_>, BundleError>>()?;
    Ok((prepared, files))
}

/// The declared closure of `source`: its manifest plus every file the
/// prepared payload references (agent prompts and resource sources), with
/// normalized paths, sorted by path.
///
/// # Errors
///
/// The source does not prepare, repeats a normalized path, or lacks a
/// referenced file.
pub fn package_closure(source: &BundleSource) -> Result<Vec<SourceFile>, BundleError> {
    package_closure_with_prepared(source).map(|(_, files)| files)
}

fn prepare_parsed(source: ParsedSource) -> Result<PreparedCatalog, BundleError> {
    let mut bundle = prepare_bundle(source, &mut BTreeSet::new())?;
    resolve_catalog_references(std::slice::from_mut(&mut bundle))?;
    let bytes = serde_json::to_vec(&bundle).map_err(|error| BundleError::PreparedEncode {
        detail: error.to_string(),
    })?;
    let digest = digest_bytes(&bytes);
    // Decode through the same boundary validation as installed packages.
    PreparedCatalog::decode(&bytes, &digest)
}

fn prepare_bundle(
    source: ParsedSource,
    stable_agent_ids: &mut BTreeSet<String>,
) -> Result<Bundle, BundleError> {
    let ParsedSource {
        files,
        manifest,
        markdown_prompt,
    } = source;
    let check = manifest.check.as_ref().map(prepared_check);
    let bundle_id = manifest.identity.id.clone();
    validate_identity(&bundle_id, &manifest.identity.version)?;
    reject_removed_exposure(&bundle_id, &files, &manifest.assets)?;
    if manifest.removed_templates.is_some() {
        return Err(BundleError::RemovedManifestKey {
            source_name: bundle_id,
            key: "channels".to_string(),
            guidance: "list each template as an asset `channels/<id>.yaml` under `assets:`"
                .to_string(),
        });
    }
    let namespace = Some(resolve_namespace(
        &bundle_id,
        &manifest.identity.id,
        &manifest.namespace,
    )?);
    let ResolvedRuntime {
        prepared: runtime,
        process,
        js_entry_resource,
        native_library_resource,
    } = resolve_runtime(&bundle_id, manifest.runtime.as_ref())?;
    let PreparedResourceSets {
        tools,
        skills,
        commands,
        mcp,
        hooks,
        mut extensions,
    } = prepare_resource_sets(
        &bundle_id,
        &files,
        manifest.resources,
        manifest.assets,
        manifest.overrides.as_deref(),
        runtime.as_ref(),
        process.as_ref(),
        js_entry_resource,
        native_library_resource,
    )?;
    validate_overrides(&bundle_id, manifest.overrides.as_deref(), &tools)?;
    let tui = prepare_tui(&bundle_id, manifest.tui.as_ref(), &extensions)?;
    let raw_schemas: Vec<PreparedSchema> = manifest
        .schemas
        .into_iter()
        .map(|schema| PreparedSchema {
            scheme: schema.scheme,
            tool: schema.tool,
            writable: schema.writable,
        })
        .collect();
    let schemas = validate_schemas(&bundle_id, &raw_schemas, &tools)?;
    let raw_apis: Vec<PreparedApi> = manifest
        .apis
        .into_iter()
        .map(|api| PreparedApi {
            id: api.id,
            method: api.method,
            scope: api.scope,
            path: api.path,
            description: api.description,
            request_schema: api.request_schema,
            response_schema: api.response_schema,
        })
        .collect();
    let apis = validate_apis(&bundle_id, &raw_apis, process.as_ref(), &extensions)?;
    let raw_modes: Vec<PreparedPermissionMode> = manifest
        .permission_modes
        .into_iter()
        .map(|mode| PreparedPermissionMode {
            id: mode.id,
            title: mode.title,
            description: mode.description,
        })
        .collect();
    let permission_modes = validate_permission_modes(
        &bundle_id,
        &raw_modes,
        process.is_some() || crate::validation::native_v3_hooks(runtime.as_ref()),
        &hooks,
    )?;
    validate_cli(
        &bundle_id,
        &manifest.cli,
        &apis.iter().map(|api| api.id.as_str()).collect(),
        runtime
            .as_ref()
            .is_some_and(|rt| rt.kind == PreparedRuntimeKind::Native),
    )?;
    let mut source_agents = manifest
        .agents
        .into_iter()
        .map(|entry| resolve_source_agent_entry(&bundle_id, &files, entry))
        .collect::<Result<Vec<_>, _>>()?;
    source_agents.sort_by(|(left, _), (right, _)| left.id.cmp(&right.id));
    let mut agents = Vec::with_capacity(source_agents.len());
    let mut local_agent_ids = BTreeSet::new();
    for (source_agent, file_prompt) in source_agents {
        if source_agent.harness_access.is_some() {
            return Err(BundleError::RemovedManifestKey {
                source_name: bundle_id.clone(),
                key: "harness_access".to_string(),
                guidance: "the tool plane is host-controlled".to_string(),
            });
        }
        if !local_agent_ids.insert(source_agent.id.clone()) {
            return Err(BundleError::NamespaceCollision {
                bundle_id: bundle_id.clone(),
                name: source_agent.id,
            });
        }
        let prompt_override = match (&file_prompt, markdown_prompt.as_deref()) {
            (Some((body, path)), None) => Some((body.as_str(), path.as_str())),
            (None, Some(body)) => Some((body, "bundle.hya.md")),
            (None, None) => None,
            (Some(_), Some(_)) => {
                return Err(BundleError::InvalidManifest {
                    source_name: bundle_id.clone(),
                    detail: "Markdown bundle body cannot combine with standalone agent files"
                        .to_string(),
                });
            }
        };
        agents.push(prepare_agent(
            &bundle_id,
            &files,
            prompt_override,
            source_agent,
            stable_agent_ids,
        )?);
    }
    agents.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
    for agent in &agents {
        validate_resource_views(&bundle_id, agent, &tools, &skills)?;
    }
    let mut requires = manifest.requires;
    requires.sort();
    requires.dedup();
    let default_agent = manifest.default_agent.map(AgentName::new);
    validate_relations(&bundle_id, &requires, default_agent.as_ref(), &agents)?;
    if let Some(runtime) = &manifest.runtime {
        let metadata = extensions::native_v3_metadata(runtime);
        if !metadata.is_empty() {
            extensions.push(crate::prepare_native_v3_metadata(&bundle_id, &metadata)?);
            extensions.sort_by(crate::validation::resource_order);
        }
    }
    let mut bundle = Bundle {
        format_version: PREPARED_FORMAT_VERSION,
        check,
        identity: manifest.identity,
        namespace,
        overrides: manifest.overrides,
        requires,
        default_agent,
        tool_plane: manifest.tool_plane,
        digest: String::new(),
        tui,
        agents,
        tools,
        skills,
        commands,
        mcp,
        hooks,
        extensions,
        schemas,
        process,
        runtime,
        apis,
        permission_modes,
        cli: manifest.cli,
    };
    set_bundle_digest(&mut bundle)?;
    Ok(bundle)
}

fn prepare_tui(
    bundle_id: &str,
    source: Option<&SourceTuiExtension>,
    extensions: &[PreparedResource],
) -> Result<Option<PreparedTuiExtension>, BundleError> {
    let Some(source) = source else {
        return Ok(None);
    };
    let mut tui = PreparedTuiExtension {
        api_version: source.api_version,
        entry: normalize_source_path(bundle_id, &source.entry)?,
        sdk: source.sdk.clone(),
        permissions: source.permissions.clone(),
    };
    validate_tui(&tui, extensions).map_err(|detail| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    })?;
    tui.permissions.sort();
    Ok(Some(tui))
}
