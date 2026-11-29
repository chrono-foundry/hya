//! Generic post-write normalization plane invoked by file-writing tools while
//! holding their per-file write lock.
//!
//! Core has no knowledge of domain post-processing tools; native bundles
//! register [`PostWriteNormalizer`] implementations through ABI v2, and the
//! host attaches them to [`crate::ToolCtx::extensions`] as a
//! [`PostWritePlane`].

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

/// Source bytes of this module hashed into the lockstep native ABI v2 digest.
#[doc(hidden)]
pub const NATIVE_ABI_SOURCE: &[u8] = include_bytes!("post_write.rs");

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
#[async_trait]
pub trait PostWriteNormalizer: Send + Sync {
    /// Normalize `path` (always a regular filesystem file, never an internal
    /// scratch handle or custom URI) relative to `workdir`.
    async fn normalize(&self, workdir: &Path, path: &Path) -> PostWriteOutcome;
}

/// Ordered chain of [`PostWriteNormalizer`] callbacks attached to
/// [`crate::ToolCtx::extensions`].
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
