//! Native implementation of the `hya/workflow` built-in bundle exported via
//! Lockstep Native Runtime ABI v2.
//!
//! All host interactions flow exclusively through `Arc<dyn HostRuntime>` with
//! zero dependencies on `hya-store`, `sqlx`, `hya-engine`, `hya-server`, `axum`,
//! or `tonic`.

use std::sync::Arc;

/// Native HTTP/gRPC `BundleApi` handler for `hya/workflow`.
pub mod api;
/// Workflow filesystem & bundle catalog discovery.
pub mod catalog;
/// `hya workflow` command endpoints of the BundleApi handler.
mod cli;
/// Compiler for user-authored Workflow documents.
pub mod compile;
/// Workflow DAG preflight, scheduling, and loop verification.
pub mod dag;
/// Typed workflow execution and control error definitions.
pub mod error;
/// Durable `hya/workflow` extension events.
pub mod events;
/// Workflow identities, commands, and replay projections.
pub mod model;
/// Durable `Event::Extension` projection reducer for `hya/workflow`.
pub mod reducer;
/// Managed [`hya_runtime_abi::NativeService`] owning workflow admission and runs.
pub mod service;
/// Native `workflow` model tool.
pub mod tool;

pub use api::WorkflowBundleApiHandler;
pub use catalog::{
    FIRST_PARTY_BUNDLE_ID, ResolvedWorkflow, WorkflowCatalog, WorkflowCatalogOwner,
    WorkflowCatalogRoots, bundle_workflow_revision, discover_workflow_files_in_root,
    load_workflow_file, workflow_dirs_for_workdir, workflow_project_dir, workflow_user_dir,
};
pub use dag::{
    PreparedWorkflowRun, StageReport, StageStatus, WorkflowRunReport, WorkflowStatus,
    prepare_workflow_run,
};
pub use error::{
    WorkflowControlError, WorkflowError, bounded_error, map_workflow_error_with_detail,
    map_workflow_preflight_error,
};
pub use events::WorkflowEvent;
pub use reducer::{
    WorkflowProjectionReducer, decode_workflow_projection, extension_event_parts, historical_run,
    workflow_event_run,
};
pub use service::{
    WORKFLOW_BUNDLE_ID, WORKFLOW_SERVICE_ID, WorkflowInvocation, WorkflowService,
    workflow_request_hash,
};
pub use tool::WorkflowTool;

/// The Workflow sources this bundle ships as `assets:` (asset id, source).
const OWN_WORKFLOWS: [(&str, &str); 1] = [(
    "plan-impl-review",
    include_str!("../../../workflows/plan-impl-review.hya.md"),
)];

/// Compile this bundle's own Workflow sources, so a broken one fails the
/// bundle's registration (a bundle load diagnostic) instead of becoming an
/// `INVALID:` catalog row.
fn validate_own_workflows() -> Result<(), String> {
    for (id, source) in OWN_WORKFLOWS {
        let path = format!("workflows/{id}.hya.md");
        let workflow = compile::compile(compile::WorkflowSource::new(&path, source))
            .map_err(|error| format!("hya/workflow `{path}`: {error}"))?;
        let name = workflow.definition().name();
        if name != id {
            return Err(format!(
                "hya/workflow `{path}`: the Workflow declares `{name}`"
            ));
        }
    }
    Ok(())
}

/// Register all `hya/workflow` services, tools, API handlers, and reducers into `out`.
///
/// # Errors
/// Returns the compile error of one of this bundle's own Workflow sources.
pub fn register_bundle(out: &mut hya_runtime_abi::NativeRegistrations) -> Result<(), String> {
    register_bundle_inner(None, out)
}

/// Register all `hya/workflow` extensions into `out` with a registration-time
/// [`hya_runtime_abi::HostRuntime`] fallback for read-only CLI inspection.
///
/// # Errors
/// Returns the compile error of one of this bundle's own Workflow sources.
pub fn register_bundle_with_runtime(
    runtime: &Arc<dyn hya_runtime_abi::HostRuntime>,
    out: &mut hya_runtime_abi::NativeRegistrations,
) -> Result<(), String> {
    register_bundle_inner(Some(Arc::clone(runtime)), out)
}

fn register_bundle_inner(
    runtime: Option<Arc<dyn hya_runtime_abi::HostRuntime>>,
    out: &mut hya_runtime_abi::NativeRegistrations,
) -> Result<(), String> {
    validate_own_workflows()?;
    let service = Arc::new(match runtime {
        Some(runtime) => WorkflowService::with_host_runtime(runtime),
        None => WorkflowService::new(),
    });
    out.services
        .push(Arc::clone(&service) as Arc<dyn hya_runtime_abi::NativeService>);
    out.tools
        .push(Arc::new(WorkflowTool::new(Arc::clone(&service))) as Arc<dyn hya_tool::Tool>);
    out.api_handlers
        .push(Arc::new(WorkflowBundleApiHandler::new(service))
            as Arc<dyn hya_runtime_abi::NativeBundleApiHandler>);
    out.projection_reducers
        .push(Arc::new(WorkflowProjectionReducer) as Arc<dyn hya_runtime_abi::ProjectionReducer>);
    Ok(())
}

#[cfg(test)]
mod tests;
