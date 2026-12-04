use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use crate::hook::{has_source_preparer, prepare_source_via_hook};
use crate::prepared::digest_bytes;
use crate::{BundleError, BundleSource, PreparedCatalog, SourceFile};
use sevenz_rust2::{
    ArchiveReader, ArchiveReaderOptions, EncoderMethod, Error as ArchiveError, Password,
};

const PUBLIC_MAGIC: &[u8; 6] = &[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c];
/// The largest public package archive the reader accepts, in bytes.
pub const PUBLIC_PACKAGE_MAX_BYTES: usize = 128 * 1024 * 1024;
/// Archive entry holding the pre-prepared canonical [`PreparedCatalog`] JSON bytes.
///
/// Emitted at package time by `hya-bundle-tooling` so runtime package loading
/// decodes and verifies the prepared catalog directly without source parsing.
pub const PREPARED_ARCHIVE_ENTRY: &str = ".hya-prepared.json";
const PUBLIC_MANIFEST_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PUBLIC_MANIFEST_MAX_BYTES_USIZE: usize = 64 * 1024 * 1024;
const PUBLIC_EXPANDED_MAX_BYTES: usize = 256 * 1024 * 1024;
const MAX_EXPANSION_RATIO: u128 = 1_000;
const PUBLIC_MANIFEST_MAX_PATH_BYTES: usize = 1024;
const PUBLIC_MANIFEST_MAX_PATH_DEPTH: usize = 32;
const WINDOWS_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const WINDOWS_ATTRIBUTE_DEVICE: u32 = 0x40;
const WINDOWS_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const UNIX_FILE_TYPE_MASK: u32 = 0o170000;
const UNIX_REGULAR_FILE_TYPE: u32 = 0o100000;

/// Detected on-disk package format for a `.hyabundle` (or staged) byte stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackageFormat {
    /// Public 7z archive (`PUBLIC_MAGIC`); expands to a verified prepared closure.
    PublicV1,
}

/// Recognize the supported public 7z package format.
///
/// # Errors
/// Returns [`BundleError::InvalidPackageFormat`] for unsupported bytes.
pub fn detect_package_format(bytes: &[u8]) -> Result<PackageFormat, BundleError> {
    if bytes.get(..PUBLIC_MAGIC.len()) == Some(PUBLIC_MAGIC.as_slice()) {
        Ok(PackageFormat::PublicV1)
    } else {
        Err(BundleError::InvalidPackageFormat)
    }
}

/// `manifest` plus every source path the prepared payload references.
#[must_use]
pub fn closure_paths(prepared: &PreparedCatalog, manifest: &str) -> BTreeSet<String> {
    let mut paths = BTreeSet::from([manifest.to_string()]);
    for bundle in prepared.bundles() {
        paths.extend(
            bundle
                .agents()
                .iter()
                .filter_map(|agent| agent.prompt_source.clone()),
        );
        paths.extend(
            bundle
                .tools()
                .iter()
                .chain(bundle.skills())
                .chain(bundle.commands())
                .chain(bundle.mcp())
                .chain(bundle.hooks())
                .chain(
                    bundle
                        .extensions()
                        .iter()
                        .filter(|resource| !crate::native_v3::is_native_v3_metadata(resource)),
                )
                .map(|resource| resource.source_path.clone()),
        );
    }
    paths
}

/// Strictly validates and decodes an untrusted public package.
///
/// Enforces archive size (128 MiB), per-entry (64 MiB), total expanded (256 MiB),
/// expansion ratio (1000:1, streaming), path length (1024), and path depth (32).
/// Undeclared archive members and unsafe entry types fail closed.
pub fn inspect_public_package(bytes: &[u8]) -> Result<PreparedCatalog, BundleError> {
    read_public_package(bytes).map(|(prepared, _)| prepared)
}

/// Strictly validates and decodes a public package using its embedded
/// [`PREPARED_ARCHIVE_ENTRY`] without re-preparing from source even when a
/// source-preparer hook is registered in the current process.
///
/// Intended for runtime verification of already-signed packages so verifying
/// installed official archives never re-runs source preparation over
/// multi-megabyte native libraries.
pub fn inspect_public_package_prepared_only(bytes: &[u8]) -> Result<PreparedCatalog, BundleError> {
    read_public_package_inner(bytes, false).map(|(prepared, _)| prepared)
}

/// [`inspect_public_package`] that also returns the archive's source files:
/// exactly the declared closure (excluding [`PREPARED_ARCHIVE_ENTRY`]), sorted
/// by path.
///
/// # Errors
/// The same as [`inspect_public_package`].
pub fn read_public_package(
    bytes: &[u8],
) -> Result<(PreparedCatalog, Vec<SourceFile>), BundleError> {
    read_public_package_inner(bytes, true)
}

fn read_public_package_inner(
    bytes: &[u8],
    reprepare_with_hook: bool,
) -> Result<(PreparedCatalog, Vec<SourceFile>), BundleError> {
    if bytes.len() > PUBLIC_PACKAGE_MAX_BYTES {
        return Err(BundleError::PackageLimitExceeded {
            limit: "archive bytes",
        });
    }
    if !matches!(detect_package_format(bytes), Ok(PackageFormat::PublicV1)) {
        return Err(BundleError::InvalidPackageFormat);
    }

    let mut reader = ArchiveReader::new_with_options(
        Cursor::new(bytes),
        Password::empty(),
        ArchiveReaderOptions::strict(),
    )
    .map_err(map_archive_error)?;
    let (expected_entries, declared_expanded_bytes, archive_paths) = {
        let archive = reader.archive();
        if archive.files.is_empty()
            || archive
                .files
                .iter()
                .filter(|entry| entry.name == "bundle.hya.md" || entry.name == "bundle.yaml")
                .count()
                != 1
        {
            return Err(BundleError::UnsafePackage);
        }
        if archive.is_solid || archive.blocks.len() != archive.files.len() {
            return Err(BundleError::InvalidPackageFormat);
        }
        if archive.stream_map.file_block_index.len() != archive.files.len()
            || archive.stream_map.block_first_file_index.len() != archive.blocks.len()
            || archive.stream_map.block_first_pack_stream_index().len() != archive.blocks.len()
        {
            return Err(BundleError::InvalidPackageFormat);
        }

        let pack_stream_starts = archive.stream_map.block_first_pack_stream_index();
        let pack_sizes = archive.pack_sizes();
        if pack_stream_starts.first().copied() != Some(0) {
            return Err(BundleError::InvalidPackageFormat);
        }
        if archive.blocks.is_empty() || pack_sizes.is_empty() {
            return Err(BundleError::InvalidPackageFormat);
        }

        let mut names = BTreeSet::new();
        let mut ascii_case_names = BTreeSet::new();
        let mut used_blocks = vec![false; archive.blocks.len()];
        let mut expected_entries = Vec::with_capacity(archive.files.len());
        let mut declared_expanded_bytes = 0_usize;
        for (file_index, entry) in archive.files.iter().enumerate() {
            if !valid_public_archive_path(&entry.name) || !names.insert(entry.name.clone()) {
                return Err(BundleError::InvalidPackageFormat);
            }
            if !ascii_case_names.insert(entry.name.to_ascii_lowercase()) {
                return Err(BundleError::UnsafePackage);
            }
            if !entry.has_stream
                || entry.is_directory
                || entry.is_anti_item
                || !entry.has_crc
                || entry.size > PUBLIC_MANIFEST_MAX_BYTES
            {
                return Err(BundleError::InvalidPackageFormat);
            }

            if entry.has_windows_attributes {
                let attributes = entry.windows_attributes;
                if attributes
                    & (WINDOWS_ATTRIBUTE_DIRECTORY
                        | WINDOWS_ATTRIBUTE_DEVICE
                        | WINDOWS_ATTRIBUTE_REPARSE_POINT)
                    != 0
                {
                    return Err(BundleError::InvalidPackageFormat);
                }

                let unix_file_type = (attributes >> 16) & UNIX_FILE_TYPE_MASK;
                if unix_file_type != 0 && unix_file_type != UNIX_REGULAR_FILE_TYPE {
                    return Err(BundleError::InvalidPackageFormat);
                }
            }

            let block_index = archive
                .stream_map
                .file_block_index
                .get(file_index)
                .copied()
                .flatten()
                .ok_or(BundleError::InvalidPackageFormat)?;
            if block_index >= archive.blocks.len()
                || used_blocks[block_index]
                || archive.stream_map.block_first_file_index[block_index] != file_index
            {
                return Err(BundleError::InvalidPackageFormat);
            }
            used_blocks[block_index] = true;

            let block = archive
                .blocks
                .get(block_index)
                .ok_or(BundleError::InvalidPackageFormat)?;
            if block.coders.is_empty() || block.coders.len() > 2 {
                return Err(BundleError::InvalidPackageFormat);
            }
            for coder in &block.coders {
                let coder_id = coder.encoder_method_id();
                if coder_id != EncoderMethod::ID_COPY
                    && coder_id != EncoderMethod::ID_LZMA
                    && coder_id != EncoderMethod::ID_LZMA2
                {
                    return Err(BundleError::InvalidPackageFormat);
                }
            }

            let first_pack_stream_index = pack_stream_starts
                .get(block_index)
                .copied()
                .ok_or(BundleError::InvalidPackageFormat)?;
            let next_pack_stream_index = pack_stream_starts
                .get(block_index + 1)
                .copied()
                .unwrap_or(pack_sizes.len());
            if first_pack_stream_index >= next_pack_stream_index
                || next_pack_stream_index > pack_sizes.len()
            {
                return Err(BundleError::InvalidPackageFormat);
            }
            let referenced_pack_sizes = pack_sizes
                .get(first_pack_stream_index..next_pack_stream_index)
                .ok_or(BundleError::InvalidPackageFormat)?;
            let packed_bytes =
                referenced_pack_sizes
                    .iter()
                    .try_fold(0_u64, |total, packed_size| {
                        total
                            .checked_add(*packed_size)
                            .ok_or(BundleError::InvalidPackageFormat)
                    })?;
            if !within_expansion_ratio(entry.size, packed_bytes) {
                return Err(BundleError::PackageLimitExceeded {
                    limit: "expansion ratio",
                });
            }

            let entry_size =
                usize::try_from(entry.size).map_err(|_| BundleError::InvalidPackageFormat)?;
            declared_expanded_bytes = declared_expanded_bytes
                .checked_add(entry_size)
                .ok_or(BundleError::InvalidPackageFormat)?;
            if declared_expanded_bytes > PUBLIC_EXPANDED_MAX_BYTES {
                return Err(BundleError::InvalidPackageFormat);
            }
            expected_entries.push((entry.name.clone(), entry.size, entry.crc, packed_bytes));
        }
        if used_blocks.iter().any(|used| !used)
            || pack_stream_starts
                .windows(2)
                .any(|window| window[0] >= window[1])
            || *pack_stream_starts
                .last()
                .ok_or(BundleError::InvalidPackageFormat)?
                >= pack_sizes.len()
        {
            return Err(BundleError::InvalidPackageFormat);
        }

        (expected_entries, declared_expanded_bytes, names)
    };

    let mut callback_count = 0_usize;
    let mut expanded_bytes = 0_usize;
    let mut invalid_layout = false;
    let mut callback_error = None;
    let mut prepared_entry_bytes: Option<Vec<u8>> = None;
    let mut source_files = Vec::with_capacity(expected_entries.len());
    reader
        .for_each_entries(|entry, stream| {
            callback_count = callback_count
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("public package callback count overflow"))?;
            let Some((expected_entry_name, expected_entry_size, expected_entry_crc, packed_bytes)) =
                expected_entries.get(callback_count - 1)
            else {
                invalid_layout = true;
                return Ok(false);
            };
            if entry.name.as_str() != expected_entry_name.as_str()
                || !entry.has_stream
                || entry.is_directory
                || entry.is_anti_item
                || !entry.has_crc
                || entry.size != *expected_entry_size
                || entry.crc != *expected_entry_crc
            {
                invalid_layout = true;
                return Ok(false);
            }

            let declared_size = usize::try_from(*expected_entry_size).map_err(|_| {
                std::io::Error::other("public package manifest size does not fit usize")
            })?;
            let mut file_actual = 0_usize;
            let mut file_bytes = Vec::with_capacity(declared_size.min(4 * 1024 * 1024));
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let read = stream.read(&mut buffer)?;
                if read == 0 {
                    break;
                }

                let chunk = buffer.get(..read).ok_or_else(|| {
                    std::io::Error::other("public package stream read exceeded buffer")
                })?;
                let next_expanded_bytes = match expanded_bytes.checked_add(chunk.len()) {
                    Some(next) if next <= PUBLIC_EXPANDED_MAX_BYTES => next,
                    _ => {
                        callback_error = Some(BundleError::InvalidPackageFormat);
                        return Ok(false);
                    }
                };
                if let Err(error) =
                    retain_public_chunk(&mut file_bytes, &mut file_actual, chunk, *packed_bytes)
                {
                    callback_error = Some(error);
                    return Ok(false);
                }
                expanded_bytes = next_expanded_bytes;
            }

            if file_actual != declared_size || file_bytes.len() != declared_size {
                invalid_layout = true;
                return Ok(false);
            }
            if entry.name == PREPARED_ARCHIVE_ENTRY {
                prepared_entry_bytes = Some(file_bytes);
            } else {
                source_files.push(SourceFile::new(entry.name.clone(), file_bytes));
            }

            Ok(true)
        })
        .map_err(map_archive_error)?;

    if let Some(error) = callback_error {
        return Err(error);
    }
    let extracted_count = source_files.len() + usize::from(prepared_entry_bytes.is_some());
    if invalid_layout
        || callback_count != expected_entries.len()
        || extracted_count != expected_entries.len()
        || expanded_bytes != declared_expanded_bytes
    {
        return Err(BundleError::InvalidPackageFormat);
    }

    source_files.sort_by(|left, right| left.path().cmp(right.path()));
    let mut source_archive_paths = archive_paths;
    source_archive_paths.remove(PREPARED_ARCHIVE_ENTRY);
    let manifest = if source_archive_paths.contains("bundle.yaml") {
        "bundle.yaml"
    } else {
        "bundle.hya.md"
    };

    let prepared = if let Some(prepared_bytes) = prepared_entry_bytes {
        let digest = digest_bytes(&prepared_bytes);
        let prepared = PreparedCatalog::decode(&prepared_bytes, &digest)?;
        verify_archive_against_prepared(&prepared, manifest, &source_archive_paths, &source_files)?;
        if reprepare_with_hook && has_source_preparer() {
            let reprepared =
                prepare_source_via_hook(BundleSource::new("public-package", source_files.clone()))?;
            let reprepared = match prepared.bundles()[0]
                .runtime()
                .and_then(|runtime| runtime.native_artifact.clone())
            {
                Some(artifact) => reprepared.with_native_artifact(artifact)?,
                None => reprepared,
            };
            if reprepared.digest() != prepared.digest() || reprepared.bytes() != prepared.bytes() {
                return Err(BundleError::PreparedDigestMismatch {
                    expected: reprepared.digest().to_string(),
                    actual: prepared.digest().to_string(),
                });
            }
        }
        prepared
    } else if has_source_preparer() {
        let prepared =
            prepare_source_via_hook(BundleSource::new("public-package", source_files.clone()))?;
        if closure_paths(&prepared, manifest) != source_archive_paths {
            return Err(BundleError::UnsafePackage);
        }
        prepared
    } else {
        return Err(BundleError::InvalidPackageFormat);
    };

    Ok((prepared, source_files))
}

/// Verify that extracted archive source files match the decoded prepared catalog's
/// closure and resource content digests, without running source preparation.
fn verify_archive_against_prepared(
    prepared: &PreparedCatalog,
    manifest: &str,
    source_archive_paths: &BTreeSet<String>,
    source_files: &[SourceFile],
) -> Result<(), BundleError> {
    if closure_paths(prepared, manifest) != *source_archive_paths {
        return Err(BundleError::UnsafePackage);
    }
    let by_path: BTreeMap<&str, &[u8]> = source_files
        .iter()
        .map(|file| (file.path(), file.bytes()))
        .collect();
    for bundle in prepared.bundles() {
        for resource in bundle
            .tools()
            .iter()
            .chain(bundle.skills())
            .chain(bundle.commands())
            .chain(bundle.mcp())
            .chain(bundle.hooks())
            .chain(bundle.extensions())
        {
            if crate::native_v3::is_native_v3_metadata(resource)
                && bundle.extensions().contains(resource)
            {
                continue;
            }
            let Some(&raw_bytes) = by_path.get(resource.source_path.as_str()) else {
                return Err(BundleError::UnsafePackage);
            };
            if digest_bytes(raw_bytes) != resource.digest {
                return Err(BundleError::PreparedContentDigestMismatch {
                    bundle_id: bundle.identity().id.clone(),
                    source_path: resource.source_path.clone(),
                });
            }
        }
        for agent in bundle.agents() {
            if let Some(prompt_source) = agent.prompt_source.as_deref() {
                let Some(&raw_bytes) = by_path.get(prompt_source) else {
                    return Err(BundleError::UnsafePackage);
                };
                let Some(expected_digest) = agent.prompt_digest.as_deref() else {
                    return Err(BundleError::NonCanonicalPreparedCatalog);
                };
                if !prompt_bytes_match_digest(raw_bytes, expected_digest) {
                    return Err(BundleError::PreparedContentDigestMismatch {
                        bundle_id: bundle.identity().id.clone(),
                        source_path: prompt_source.to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn prompt_bytes_match_digest(raw_bytes: &[u8], expected_digest: &str) -> bool {
    let Ok(text) = std::str::from_utf8(raw_bytes) else {
        return false;
    };
    if digest_bytes(text.trim_end().as_bytes()) == expected_digest
        || digest_bytes(raw_bytes) == expected_digest
    {
        return true;
    }
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return false;
    };
    let Some((_frontmatter, body)) = rest.split_once("\n---") else {
        return false;
    };
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body)
        .trim();
    digest_bytes(body.as_bytes()) == expected_digest
}

fn valid_public_archive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty()
        || bytes.len() > PUBLIC_MANIFEST_MAX_PATH_BYTES
        || bytes[0] == b'/'
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || bytes.iter().any(|byte| *byte == b'\\' || *byte == 0)
    {
        return false;
    }
    let mut segments = path.split('/');
    if segments.clone().count() > PUBLIC_MANIFEST_MAX_PATH_DEPTH {
        return false;
    }
    segments.all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn map_archive_error(error: ArchiveError) -> BundleError {
    match error {
        ArchiveError::StructuralLimitExceeded { field, .. } => {
            BundleError::PackageLimitExceeded { limit: field }
        }
        ArchiveError::MaxMemLimited { .. } => BundleError::PackageLimitExceeded {
            limit: "decoder memory bytes",
        },
        _ => BundleError::CorruptPackage,
    }
}

fn retain_public_chunk(
    retained: &mut Vec<u8>,
    actual: &mut usize,
    chunk: &[u8],
    packed_bytes: u64,
) -> Result<(), BundleError> {
    let next_manifest_length = retained
        .len()
        .checked_add(chunk.len())
        .ok_or(BundleError::InvalidPackageFormat)?;
    let next_actual = (*actual)
        .checked_add(chunk.len())
        .ok_or(BundleError::InvalidPackageFormat)?;
    if next_manifest_length > PUBLIC_MANIFEST_MAX_BYTES_USIZE
        || next_actual > PUBLIC_EXPANDED_MAX_BYTES
    {
        return Err(BundleError::InvalidPackageFormat);
    }

    let next_actual_u64 =
        u64::try_from(next_actual).map_err(|_| BundleError::InvalidPackageFormat)?;
    if !within_expansion_ratio(next_actual_u64, packed_bytes) {
        return Err(BundleError::PackageLimitExceeded {
            limit: "expansion ratio",
        });
    }

    retained.extend_from_slice(chunk);
    *actual = next_actual;
    Ok(())
}

fn within_expansion_ratio(expanded_bytes: u64, packed_bytes: u64) -> bool {
    if packed_bytes == 0 {
        return expanded_bytes == 0;
    }

    u128::from(expanded_bytes) <= u128::from(packed_bytes) * MAX_EXPANSION_RATIO
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expansion_ratio_boundary_and_zero_semantics() {
        assert!(within_expansion_ratio(1_024_000, 1_024));
        assert!(!within_expansion_ratio(1_024_001, 1_024));
        assert!(within_expansion_ratio(0, 0));
        assert!(!within_expansion_ratio(1, 0));
        assert!(within_expansion_ratio(0, 1_024));
    }

    #[test]
    fn streaming_ratio_rejects_before_retaining_crossing_chunk() {
        let mut retained = vec![0x61; 999];
        let unchanged = retained.clone();
        let mut actual = 999_usize;
        let chunk = [0x62; 2];

        let result = retain_public_chunk(&mut retained, &mut actual, &chunk, 1_u64);

        assert!(matches!(
            result,
            Err(BundleError::PackageLimitExceeded { limit }) if limit == "expansion ratio"
        ));
        assert_eq!(retained, unchanged);
        assert_eq!(actual, 999);
    }
}
