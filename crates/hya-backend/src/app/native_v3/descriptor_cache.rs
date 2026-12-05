//! Disk + in-memory cache of native ABI v3 `DescribeResponse` manifests.
//!
//! Keyed by `(prepared_digest, library_sha256, official)` and gated on the
//! host release version and ABI major, allowing demand-driven lazy loading of
//! provider and pure-export native bundles without eager `dlopen` on startup.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::bundle::Bundle;
use crate::tool_loader::ABI_VERSION_V3;
use hya_native_v3_wire::{
    ffi::ENCODING_PROTOBUF,
    rpc::{Packet, decode_message},
    wire::handshake::DescribeResponse,
};

const MAGIC: &[u8; 8] = b"HYADESC1";
const FORMAT_VERSION: u32 = 1;
const CACHE_FILENAME: &str = "native-v3-descriptors-v1.bin";
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CacheKey {
    prepared_digest: String,
    library_sha256: String,
    official: bool,
}

#[derive(Clone)]
struct StoredEntry {
    describe_pb: Vec<u8>,
    granted_interfaces: Vec<u32>,
}

/// Decoded cached descriptor metadata for one native v3 bundle.
#[derive(Clone)]
pub(crate) struct CachedDescriptor {
    pub(crate) description: Arc<DescribeResponse>,
    pub(crate) granted_interfaces: Vec<u32>,
}

/// One entry queued for batch persistence into the descriptor cache.
pub(crate) struct PendingDescriptor {
    key: CacheKey,
    entry: StoredEntry,
}

type CacheMap = BTreeMap<CacheKey, StoredEntry>;

#[derive(Default)]
struct CacheState {
    path: Option<PathBuf>,
    entries: CacheMap,
}

static CACHE: Mutex<CacheState> = Mutex::new(CacheState {
    path: None,
    entries: BTreeMap::new(),
});
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static WRITE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn cache_disabled() -> bool {
    std::env::var_os("HYA_DISABLE_NATIVE_DESCRIPTOR_CACHE").is_some_and(|v| v == "1")
}

fn cache_file_path() -> Option<PathBuf> {
    if cache_disabled() {
        return None;
    }
    Some(crate::version::paths::cache_dir()?.join(CACHE_FILENAME))
}

fn bundle_key(bundle: &Bundle, official: bool) -> Option<CacheKey> {
    let runtime = bundle.runtime()?;
    let library = runtime.library.as_deref()?;
    let resource = bundle
        .extensions()
        .iter()
        .find(|resource| resource.source_path == library)?;
    let library_sha256 = runtime
        .native_artifact
        .as_ref()
        .map_or(resource.digest.as_str(), |artifact| {
            artifact.library_sha256.as_str()
        });
    Some(CacheKey {
        prepared_digest: bundle.digest().to_owned(),
        library_sha256: library_sha256.to_ascii_lowercase(),
        official,
    })
}

fn ensure_loaded_for(state: &mut CacheState, path: &Path) {
    if state.path.as_deref() == Some(path) {
        return;
    }
    state.path = Some(path.to_path_buf());
    state.entries = read_cache_file(path).unwrap_or_default();
}

/// Look up a cached `DescribeResponse` for `(bundle, official)`.
pub(crate) fn lookup(bundle: &Bundle, official: bool) -> Option<CachedDescriptor> {
    let path = cache_file_path()?;
    let key = bundle_key(bundle, official)?;
    let stored = {
        let mut state = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_loaded_for(&mut state, &path);
        state.entries.get(&key).cloned()?
    };
    let description: DescribeResponse =
        decode_message(&stored.describe_pb, ENCODING_PROTOBUF).ok()?;
    Some(CachedDescriptor {
        description: Arc::new(description),
        granted_interfaces: stored.granted_interfaces,
    })
}

/// Encode one freshly negotiated descriptor for cache storage.
pub(crate) fn prepare_entry(
    bundle: &Bundle,
    official: bool,
    description: &DescribeResponse,
    granted_interfaces: Vec<u32>,
) -> Option<PendingDescriptor> {
    let key = bundle_key(bundle, official)?;
    let encoded = Packet::<_, ()>::new(description.clone())
        .encode(ENCODING_PROTOBUF)
        .ok()?;
    Some(PendingDescriptor {
        key,
        entry: StoredEntry {
            describe_pb: encoded.message,
            granted_interfaces,
        },
    })
}

/// Store a batch of freshly negotiated descriptors in memory and flush the
/// compact cache file atomically (on a blocking worker when inside Tokio).
pub(crate) fn store_batch(entries: Vec<PendingDescriptor>) {
    if entries.is_empty() {
        return;
    }
    let Some(path) = cache_file_path() else {
        return;
    };
    let (seq, snapshot) = {
        let mut state = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_loaded_for(&mut state, &path);
        let mut changed = false;
        for pending in entries {
            let needs_update = state.entries.get(&pending.key).is_none_or(|existing| {
                existing.describe_pb != pending.entry.describe_pb
                    || existing.granted_interfaces != pending.entry.granted_interfaces
            });
            if needs_update {
                state.entries.insert(pending.key, pending.entry);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        let seq = WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        (seq, encode_cache_file(&state.entries))
    };
    let Some(bytes) = snapshot else {
        return;
    };
    let flush = move || {
        let _guard = WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if WRITE_SEQ.load(std::sync::atomic::Ordering::Acquire) != seq {
            return;
        }
        let _ = write_cache_file(&path, &bytes);
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(flush);
    } else {
        flush();
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    let len = u32::try_from(bytes.len()).ok()?;
    push_u32(out, len);
    out.extend_from_slice(bytes);
    Some(())
}

fn encode_cache_file(entries: &CacheMap) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(MAGIC);
    push_u32(&mut out, FORMAT_VERSION);
    push_u32(&mut out, ABI_VERSION_V3);
    push_bytes(&mut out, crate::version::VERSION.as_bytes())?;
    push_u32(&mut out, u32::try_from(entries.len()).ok()?);
    for (key, entry) in entries {
        push_bytes(&mut out, key.prepared_digest.as_bytes())?;
        push_bytes(&mut out, key.library_sha256.as_bytes())?;
        out.push(u8::from(key.official));
        push_bytes(&mut out, &entry.describe_pb)?;
        push_u32(
            &mut out,
            u32::try_from(entry.granted_interfaces.len()).ok()?,
        );
        for &iface in &entry.granted_interfaces {
            push_u32(&mut out, iface);
        }
    }
    if out.len() > MAX_CACHE_BYTES {
        return None;
    }
    Some(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.offset.checked_add(len)?;
        let slice = self.bytes.get(self.offset..end)?;
        self.offset = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        let slice = self.take(4)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.u32()?).ok()?;
        self.take(len)
    }

    fn string(&mut self) -> Option<String> {
        std::str::from_utf8(self.bytes()?).ok().map(str::to_owned)
    }
}

fn read_cache_file(path: &Path) -> Option<CacheMap> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE_BYTES as u64 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    decode_cache_file(&bytes)
}

fn decode_cache_file(bytes: &[u8]) -> Option<CacheMap> {
    let mut reader = Reader { bytes, offset: 0 };
    if reader.take(8)? != MAGIC {
        return None;
    }
    if reader.u32()? != FORMAT_VERSION || reader.u32()? != ABI_VERSION_V3 {
        return None;
    }
    if reader.bytes()? != crate::version::VERSION.as_bytes() {
        return None;
    }
    let count = usize::try_from(reader.u32()?).ok()?;
    let mut entries = BTreeMap::new();
    for _ in 0..count {
        let prepared_digest = reader.string()?;
        let library_sha256 = reader.string()?;
        let official = match reader.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let describe_pb = reader.bytes()?.to_vec();
        let granted_len = usize::try_from(reader.u32()?).ok()?;
        let mut granted_interfaces = Vec::with_capacity(granted_len.min(64));
        for _ in 0..granted_len {
            granted_interfaces.push(reader.u32()?);
        }
        entries.insert(
            CacheKey {
                prepared_digest,
                library_sha256,
                official,
            },
            StoredEntry {
                describe_pb,
                granted_interfaces,
            },
        );
    }
    if reader.offset != bytes.len() {
        return None;
    }
    Some(entries)
}

fn write_cache_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".{CACHE_FILENAME}.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_descriptor_cache_and_rejects_corrupt_bytes() -> anyhow::Result<()> {
        let mut entries = BTreeMap::new();
        let desc = DescribeResponse {
            bundle_id: "acme/provider".into(),
            bundle_version: "1.0.0".into(),
            ..Default::default()
        };
        let encoded = Packet::<_, ()>::new(desc.clone())
            .encode(ENCODING_PROTOBUF)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        let key = CacheKey {
            prepared_digest: "a".repeat(64),
            library_sha256: "b".repeat(64),
            official: true,
        };
        entries.insert(
            key.clone(),
            StoredEntry {
                describe_pb: encoded.message,
                granted_interfaces: vec![1, 2, 3],
            },
        );
        let bytes = encode_cache_file(&entries).ok_or_else(|| anyhow::anyhow!("encode failed"))?;
        let decoded = decode_cache_file(&bytes).ok_or_else(|| anyhow::anyhow!("decode failed"))?;
        let stored = decoded
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("missing cached entry"))?;
        let round_tripped: DescribeResponse =
            decode_message(&stored.describe_pb, ENCODING_PROTOBUF)
                .map_err(|err| anyhow::anyhow!("{err}"))?;
        assert_eq!(round_tripped.bundle_id, "acme/provider");
        assert_eq!(stored.granted_interfaces, vec![1, 2, 3]);

        // Truncated or wrong-magic bytes are ignored safely.
        assert!(decode_cache_file(&bytes[..bytes.len() - 1]).is_none());
        let mut bad_magic = bytes;
        bad_magic[0] = b'X';
        assert!(decode_cache_file(&bad_magic).is_none());
        Ok(())
    }
}
