//! In-memory Bundle source trees and directory loaders.
//!
//! Runtime code decodes pre-prepared [`crate::bundle::PreparedCatalog`] bytes instead of
//! parsing source manifests at process start.

use std::path::{Path, PathBuf};

use crate::bundle::BundleError;

/// One logical file in a bundle source: relative path plus raw bytes.
#[derive(Clone, Debug)]
pub struct SourceFile {
    path: String,
    bytes: Vec<u8>,
}

impl SourceFile {
    /// Build a source file from a logical path (`/`-separated) and its contents.
    #[must_use]
    pub fn new(path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            bytes: bytes.into(),
        }
    }

    /// Logical `/`-separated path relative to the bundle root.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Raw file contents.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Deconstruct into `(path, bytes)`.
    #[must_use]
    pub fn into_parts(self) -> (String, Vec<u8>) {
        (self.path, self.bytes)
    }
}

/// Named collection of source files that prepare into one complete Bundle.
///
/// The `name` is diagnostic only (directory display path or package label).
#[derive(Clone, Debug)]
pub struct BundleSource {
    name: String,
    files: Vec<SourceFile>,
}

impl BundleSource {
    /// Wrap an in-memory file set under a diagnostic source name.
    #[must_use]
    pub fn new(name: impl Into<String>, files: Vec<SourceFile>) -> Self {
        Self {
            name: name.into(),
            files,
        }
    }

    /// Diagnostic source name (directory path or package label).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Source files in this bundle tree.
    #[must_use]
    pub fn files(&self) -> &[SourceFile] {
        &self.files
    }

    /// Read one source directory for build-time preparation or hot-reload.
    pub fn read_directory(root: impl AsRef<Path>) -> Result<Self, BundleError> {
        let root = root.as_ref();
        let mut paths = Vec::new();
        collect_directory(root, root, &mut paths)?;
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let relative = path.strip_prefix(root).map_err(|error| BundleError::Io {
                path: path.display().to_string(),
                detail: error.to_string(),
            })?;
            let logical = relative
                .iter()
                .map(|component| component.to_str())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| BundleError::InvalidSourcePath {
                    source_name: root.display().to_string(),
                    path: relative.display().to_string(),
                })?
                .join("/");
            let bytes = std::fs::read(&path).map_err(|error| BundleError::Io {
                path: path.display().to_string(),
                detail: error.to_string(),
            })?;
            files.push(SourceFile::new(logical, bytes));
        }
        Ok(Self::new(root.display().to_string(), files))
    }

    /// Replace or add one logical file before preparing a generated package.
    #[must_use]
    pub fn with_file(mut self, path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        let path = path.into();
        self.files.retain(|file| file.path != path);
        self.files.push(SourceFile::new(path, bytes));
        self
    }

    /// Deconstruct into `(name, files)`.
    #[must_use]
    pub fn into_parts(self) -> (String, Vec<SourceFile>) {
        (self.name, self.files)
    }
}

fn collect_directory(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), BundleError> {
    let entries = std::fs::read_dir(dir).map_err(|error| BundleError::Io {
        path: dir.display().to_string(),
        detail: error.to_string(),
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| BundleError::Io {
            path: dir.display().to_string(),
            detail: error.to_string(),
        })?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| BundleError::Io {
            path: path.display().to_string(),
            detail: error.to_string(),
        })?;
        if metadata.file_type().is_symlink() {
            return Err(BundleError::InvalidSourcePath {
                source_name: root.display().to_string(),
                path: path.display().to_string(),
            });
        }
        if metadata.is_dir() {
            collect_directory(root, &path, files)?;
        } else if metadata.is_file() {
            files.push(path);
        }
    }
    Ok(())
}
