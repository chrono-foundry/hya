//! Generic post-write normalization plane invoked by file-writing tools while
//! holding their per-file write lock.
//!
//! Core has no knowledge of domain post-processing tools; native bundles
//! register [`PostWriteNormalizer`] adapters, and the
//! host attaches them to [`crate::tool::ToolCtx::post_write`] as a
//! [`PostWritePlane`].

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;

/// Result of running one or more [`PostWriteNormalizer`] callbacks against a
/// written file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostWriteOutcome {
    /// Whether any normalizer rewrote the file on disk.
    pub modified: bool,
    /// Non-fatal warnings produced during normalization.
    pub warnings: Vec<String>,
}

/// Callback that normalizes a freshly written regular filesystem file in place
/// before the writing tool reloads final bytes and computes snapshots, diffs,
/// or anchors.
pub trait PostWriteNormalizer: Send + Sync {
    /// Normalize `path` (always a regular filesystem file, never an internal
    /// scratch handle or custom URI) relative to `workdir`.
    fn normalize<'a>(
        &'a self,
        workdir: &'a Path,
        path: &'a Path,
    ) -> BoxFuture<'a, PostWriteOutcome>;
}

/// Ordered chain of [`PostWriteNormalizer`] callbacks attached to
/// [`crate::tool::ToolCtx::post_write`].
#[derive(Clone, Default)]
pub struct PostWritePlane {
    normalizers: Arc<[Arc<dyn PostWriteNormalizer>]>,
}

impl std::fmt::Debug for PostWritePlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostWritePlane")
            .field("count", &self.normalizers.len())
            .finish()
    }
}

impl PostWritePlane {
    /// Construct a plane from an ordered list of normalizers.
    #[must_use]
    pub fn new(normalizers: Vec<Arc<dyn PostWriteNormalizer>>) -> Self {
        Self {
            normalizers: normalizers.into(),
        }
    }

    /// Return `true` when no normalizers are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.normalizers.is_empty()
    }

    /// Run every registered normalizer in order against `path`.
    pub async fn normalize(&self, workdir: &Path, path: &Path) -> PostWriteOutcome {
        let mut outcome = PostWriteOutcome::default();
        for normalizer in self.normalizers.iter() {
            let step = normalizer.normalize(workdir, path).await;
            outcome.modified |= step.modified;
            outcome.warnings.extend(step.warnings);
        }
        outcome
    }
}
