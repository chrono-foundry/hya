use std::collections::BTreeSet;

use hya_bundle::validation::{normalize_js_entry, normalize_source_path, validate_process};
use hya_bundle::{
    BundleError, PreparedJsRuntimeMode, PreparedNativeCapability, PreparedProcessExtension,
    PreparedProcessKind, PreparedRuntime, PreparedRuntimeKind,
};

use crate::source::{
    SourceJsRuntimeMode, SourceNativeCapability, SourceResource, SourceRuntime, SourceRuntimeKind,
};

/// Resolved runtime preparation outputs derived from top-level `runtime:`.
pub(super) struct ResolvedRuntime {
    pub prepared: Option<PreparedRuntime>,
    pub process: Option<PreparedProcessExtension>,
    pub js_entry_resource: Option<SourceResource>,
    pub native_library_resource: Option<SourceResource>,
}

/// Validate and lift the optional top-level `runtime:` block.
pub(super) fn resolve_runtime(
    bundle_id: &str,
    runtime: Option<&SourceRuntime>,
) -> Result<ResolvedRuntime, BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    let Some(runtime) = runtime else {
        return Ok(ResolvedRuntime {
            prepared: None,
            process: None,
            js_entry_resource: None,
            native_library_resource: None,
        });
    };

    let metadata = native_v3_metadata(runtime);
    if !metadata.is_empty() {
        if !matches!(runtime.kind, SourceRuntimeKind::Native) || runtime.abi_version != Some(3) {
            return Err(invalid(
                "encoding and interface requirements require native ABI v3".into(),
            ));
        }
        metadata
            .validate()
            .map_err(|detail| invalid(format!("runtime: {detail}")))?;
    }

    match runtime.kind {
        SourceRuntimeKind::Static => {
            if runtime.mode.is_some()
                || runtime.entry.is_some()
                || !runtime.command.is_empty()
                || runtime.timeout_ms.is_some()
                || runtime.abi_version.is_some()
                || runtime.crate_dir.is_some()
                || runtime.library.is_some()
                || !runtime.capabilities.is_empty()
            {
                return Err(invalid(
                    "runtime: `kind: static` must not set js or native runtime fields".to_string(),
                ));
            }
            Ok(ResolvedRuntime {
                prepared: Some(PreparedRuntime {
                    kind: PreparedRuntimeKind::Static,
                    mode: None,
                    entry: None,
                    abi_version: None,
                    crate_dir: None,
                    library: None,
                    native_artifact: None,
                    capabilities: Vec::new(),
                }),
                process: None,
                js_entry_resource: None,
                native_library_resource: None,
            })
        }
        SourceRuntimeKind::Js => {
            if runtime.abi_version.is_some()
                || runtime.crate_dir.is_some()
                || runtime.library.is_some()
                || !runtime.capabilities.is_empty()
            {
                return Err(invalid(
                    "runtime: `kind: js` must not set native fields (`abi_version`, `crate_dir`, `library`, `capabilities`)"
                        .to_string(),
                ));
            }
            if let Some(timeout) = runtime.timeout_ms
                && !(1000..=3_600_000).contains(&timeout)
            {
                return Err(invalid(format!(
                    "runtime.timeout_ms must be 1000..=3600000 (got {timeout})"
                )));
            }
            let entry = runtime
                .entry
                .as_deref()
                .map(|path| normalize_js_entry(bundle_id, path))
                .transpose()?;
            let mode = match runtime.mode {
                Some(mode) => mode,
                None if !runtime.command.is_empty() && entry.is_none() => {
                    SourceJsRuntimeMode::Process
                }
                None if entry.is_some() && runtime.command.is_empty() => {
                    SourceJsRuntimeMode::Managed
                }
                None => {
                    return Err(invalid(
                        "runtime: `kind: js` requires `mode` (`managed`, `process`, or `claude`)"
                            .to_string(),
                    ));
                }
            };
            match mode {
                SourceJsRuntimeMode::Managed => {
                    if !runtime.command.is_empty() {
                        return Err(invalid(
                            "runtime: `kind: js` with `mode: managed` must not set `command`"
                                .to_string(),
                        ));
                    }
                    let Some(entry_path) = entry else {
                        return Err(invalid(
                            "runtime: `kind: js` with `mode: managed` requires `entry`".to_string(),
                        ));
                    };
                    let js_entry_resource = Some(SourceResource {
                        id: "runtime".to_string(),
                        path: entry_path.clone(),
                        aliases: Vec::new(),
                        overrides: None,
                    });
                    Ok(ResolvedRuntime {
                        prepared: Some(PreparedRuntime {
                            kind: PreparedRuntimeKind::Js,
                            mode: Some(PreparedJsRuntimeMode::Managed),
                            entry: Some(entry_path),
                            abi_version: None,
                            crate_dir: None,
                            library: None,
                            native_artifact: None,
                            capabilities: Vec::new(),
                        }),
                        process: None,
                        js_entry_resource,
                        native_library_resource: None,
                    })
                }
                SourceJsRuntimeMode::Process => {
                    if let Err(detail) = validate_process(&runtime.command, runtime.timeout_ms) {
                        return Err(invalid(detail.replace("extensions.process", "runtime")));
                    }
                    let js_entry_resource = entry.as_ref().map(|path| SourceResource {
                        id: "runtime".to_string(),
                        path: path.clone(),
                        aliases: Vec::new(),
                        overrides: None,
                    });
                    Ok(ResolvedRuntime {
                        prepared: Some(PreparedRuntime {
                            kind: PreparedRuntimeKind::Js,
                            mode: Some(PreparedJsRuntimeMode::Process),
                            entry,
                            abi_version: None,
                            crate_dir: None,
                            library: None,
                            native_artifact: None,
                            capabilities: Vec::new(),
                        }),
                        process: Some(PreparedProcessExtension {
                            kind: PreparedProcessKind::Bun,
                            command: runtime.command.clone(),
                            timeout_ms: runtime.timeout_ms,
                        }),
                        js_entry_resource,
                        native_library_resource: None,
                    })
                }
                SourceJsRuntimeMode::Claude => {
                    if entry.is_some() {
                        return Err(invalid(
                            "runtime: `kind: js` with `mode: claude` must not set `entry`"
                                .to_string(),
                        ));
                    }
                    if let Err(detail) = validate_process(&runtime.command, runtime.timeout_ms) {
                        return Err(invalid(detail.replace("extensions.process", "runtime")));
                    }
                    Ok(ResolvedRuntime {
                        prepared: Some(PreparedRuntime {
                            kind: PreparedRuntimeKind::Js,
                            mode: Some(PreparedJsRuntimeMode::Claude),
                            entry: None,
                            abi_version: None,
                            crate_dir: None,
                            library: None,
                            native_artifact: None,
                            capabilities: Vec::new(),
                        }),
                        process: Some(PreparedProcessExtension {
                            kind: PreparedProcessKind::Claude,
                            command: runtime.command.clone(),
                            timeout_ms: runtime.timeout_ms,
                        }),
                        js_entry_resource: None,
                        native_library_resource: None,
                    })
                }
            }
        }
        SourceRuntimeKind::Native => {
            if runtime.mode.is_some()
                || runtime.entry.is_some()
                || !runtime.command.is_empty()
                || runtime.timeout_ms.is_some()
            {
                return Err(invalid(
                    "runtime: `kind: native` must not set JS fields (`mode`, `entry`, `command`, `timeout_ms`)"
                        .to_string(),
                ));
            }
            let abi_version = runtime.abi_version.unwrap_or(1);
            if !matches!(abi_version, 1..=3) {
                return Err(invalid(format!(
                    "runtime.abi_version must be 1, 2, or 3 (got {abi_version})"
                )));
            }
            let crate_dir = runtime
                .crate_dir
                .as_deref()
                .map(|path| normalize_source_path(bundle_id, path))
                .transpose()?;
            let library = runtime
                .library
                .as_deref()
                .map(|path| normalize_source_path(bundle_id, path))
                .transpose()?;
            let mut seen = BTreeSet::new();
            let mut capabilities = Vec::with_capacity(runtime.capabilities.len());
            for capability in &runtime.capabilities {
                let prepared = match capability {
                    SourceNativeCapability::Tools => PreparedNativeCapability::Tools,
                    SourceNativeCapability::Hooks => PreparedNativeCapability::Hooks,
                    SourceNativeCapability::Rewriters => PreparedNativeCapability::Rewriters,
                    SourceNativeCapability::Services => PreparedNativeCapability::Services,
                    SourceNativeCapability::Drivers => PreparedNativeCapability::Drivers,
                    SourceNativeCapability::Schemas => PreparedNativeCapability::Schemas,
                    SourceNativeCapability::Apis => PreparedNativeCapability::Apis,
                    SourceNativeCapability::Providers => PreparedNativeCapability::Providers,
                };
                if !seen.insert(prepared) {
                    return Err(invalid(format!(
                        "runtime.capabilities: duplicate capability `{}`",
                        prepared.as_str()
                    )));
                }
                capabilities.push(prepared);
            }
            capabilities.sort();
            let native_library_resource = library.as_ref().map(|path| SourceResource {
                id: "runtime".to_string(),
                path: path.clone(),
                aliases: Vec::new(),
                overrides: None,
            });
            Ok(ResolvedRuntime {
                prepared: Some(PreparedRuntime {
                    kind: PreparedRuntimeKind::Native,
                    mode: None,
                    entry: None,
                    abi_version: Some(abi_version),
                    crate_dir,
                    library,
                    native_artifact: None,
                    capabilities,
                }),
                process: None,
                js_entry_resource: None,
                native_library_resource,
            })
        }
    }
}

pub(super) fn native_v3_metadata(runtime: &SourceRuntime) -> hya_bundle::NativeV3Metadata {
    hya_bundle::NativeV3Metadata {
        encoding: runtime.encoding,
        required_interfaces: runtime.required_interfaces.clone(),
        optional_interfaces: runtime.optional_interfaces.clone(),
    }
}
