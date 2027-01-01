//! Two-pool `Send + Sync` `.pack` cache with thread-local `futures::Shared`
//! single-flight coalescing and `generation`-guarded writes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures::FutureExt;
use futures::future::{LocalBoxFuture, Shared};
use parking_lot::Mutex;

use crate::lru::ByteLru;
use crate::pack::format::{
    CompactPackIndex, PACK_TAIL_READ_BYTES, PACK_TRAILER_LEN, PackFileSpan, TailWindow,
    decode_compact_index, decode_meta,
};
use crate::pack::opfs_io::{
    bump_opfs_handle_epoch, open_pack_file_snapshot, read_blob_range_resilient,
    remove_thread_local_file_cache,
};

pub(crate) const DEFAULT_PACK_INDEX_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const DEFAULT_SMALL_PACK_CACHE_MAX_BYTES: usize = 6 * 1024 * 1024;

type SharedIndexResult = Result<Arc<CompactPackIndex>, Arc<io::Error>>;
type IndexFlight = (u64, Shared<LocalBoxFuture<'static, SharedIndexResult>>);

thread_local! {
    /// Per-thread single-flight map avoids cross-thread `spawn_local` deadlocks
    /// when one worker blocks inside `readSync` or synchronous tar/gzip decoding.
    static INDEX_IN_FLIGHT: RefCell<HashMap<PathBuf, IndexFlight>> = RefCell::new(HashMap::new());
}

struct PackCacheInner {
    indices: Mutex<ByteLru<PathBuf, Arc<CompactPackIndex>>>,
    small_packs: Mutex<ByteLru<PathBuf, Bytes>>,
    generation: AtomicU64,
    #[cfg(test)]
    index_load_count: AtomicUsize,
}

/// Two-pool byte-budgeted LRU cache for `.pack` indices and small-pack payloads.
pub(crate) struct PackCache {
    inner: Arc<PackCacheInner>,
}

const VERIFY_CHUNK_BYTES: u64 = 256 * 1024;

impl PackCache {
    pub(crate) fn new(index_max_bytes: usize, small_pack_max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(PackCacheInner {
                indices: Mutex::new(ByteLru::new(index_max_bytes)),
                small_packs: Mutex::new(ByteLru::new(small_pack_max_bytes)),
                generation: AtomicU64::new(0),
                #[cfg(test)]
                index_load_count: AtomicUsize::new(0),
            }),
        }
    }

    pub(crate) fn set_index_cache_max_bytes(&self, max_bytes: usize) {
        self.inner.indices.lock().set_max_bytes(max_bytes);
    }

    pub(crate) async fn get_or_load_index(
        &self,
        pack_path: &Path,
    ) -> io::Result<Arc<CompactPackIndex>> {
        if let Some(hit) = self.inner.indices.lock().get_cloned(pack_path) {
            return Ok(hit);
        }

        let start_gen = self.inner.generation.load(Ordering::Acquire);
        let shared = INDEX_IN_FLIGHT.with(|map| {
            let mut m = map.borrow_mut();
            if let Some((flight_gen, existing)) = m.get(pack_path)
                && *flight_gen == start_gen
            {
                return existing.clone();
            }

            let inner = Arc::clone(&self.inner);
            let key = pack_path.to_path_buf();
            let fut: LocalBoxFuture<'static, SharedIndexResult> = async move {
                #[cfg(test)]
                inner.index_load_count.fetch_add(1, Ordering::Relaxed);

                let loaded = load_index_and_optional_payload(&key).await;
                let result = match loaded {
                    Ok((index, maybe_small_payload)) => {
                        let arc_idx = Arc::new(index);
                        let est = arc_idx.estimated_bytes;
                        // Strict lock ordering: check generation AFTER acquiring the cache lock.
                        {
                            let mut indices = inner.indices.lock();
                            if inner.generation.load(Ordering::Acquire) == start_gen {
                                indices.insert(key.clone(), Arc::clone(&arc_idx), est);
                            }
                        }
                        if let Some(payload) = maybe_small_payload {
                            let len = payload.len();
                            let mut small = inner.small_packs.lock();
                            if inner.generation.load(Ordering::Acquire) == start_gen {
                                small.insert(key.clone(), payload, len);
                            }
                        }
                        Ok(arc_idx)
                    }
                    Err(err) => {
                        // Evict cached File snapshot on decode/CRC/bounds error.
                        remove_thread_local_file_cache(&key);
                        Err(Arc::new(err))
                    }
                };

                INDEX_IN_FLIGHT.with(|flight| {
                    let mut fm = flight.borrow_mut();
                    if let Some((g, _)) = fm.get(&key)
                        && *g == start_gen
                    {
                        fm.remove(&key);
                    }
                });
                result
            }
            .boxed_local();

            let shared = fut.shared();
            m.insert(pack_path.to_path_buf(), (start_gen, shared.clone()));
            shared
        });

        match shared.await {
            Ok(idx) => Ok(idx),
            Err(arc_err) => Err(Error::new(arc_err.kind(), arc_err.to_string())),
        }
    }

    async fn handle_payload_corruption(&self, pack_path: &Path) -> io::Error {
        self.evict_prefix(pack_path);
        let _ = tokio_fs_ext::remove_file(pack_path).await;
        Error::new(
            ErrorKind::InvalidData,
            format!("pack entry CRC32 mismatch: {}", pack_path.display()),
        )
    }

    pub(crate) async fn read_entry(
        &self,
        pack_path: &Path,
        span: PackFileSpan,
    ) -> io::Result<Bytes> {
        if span.len == 0 {
            if span.crc32 != 0 {
                return Err(self.handle_payload_corruption(pack_path).await);
            }
            return Ok(Bytes::new());
        }
        let end = span
            .offset
            .checked_add(span.len as u64)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack entry offset overflow"))?;

        let cached_small = self.inner.small_packs.lock().get_cloned(pack_path);
        if let Some(small) = cached_small {
            let start = span.offset as usize;
            let slice_end = start + span.len as usize;
            if slice_end <= small.len() {
                let slice = small.slice(start..slice_end);
                if crc32fast::hash(&slice) == span.crc32 {
                    return Ok(slice);
                }
                // Re-read from OPFS below to avoid deleting a pack replaced concurrently.
                self.inner.small_packs.lock().retain(|k| k != pack_path);
                remove_thread_local_file_cache(pack_path);
            }
        }

        let bytes = read_blob_range_resilient(pack_path, span.offset, end, false).await?;
        if crc32fast::hash(&bytes) == span.crc32 {
            return Ok(Bytes::from(bytes));
        }

        // Second check after dropping thread-local File handle to rule out stale snapshots.
        remove_thread_local_file_cache(pack_path);
        let fresh_bytes = read_blob_range_resilient(pack_path, span.offset, end, false).await?;
        if crc32fast::hash(&fresh_bytes) == span.crc32 {
            return Ok(Bytes::from(fresh_bytes));
        }

        Err(self.handle_payload_corruption(pack_path).await)
    }

    /// Prefix-evict matching `.pack` entries and bump global handle epoch.
    pub(crate) fn evict_prefix(&self, prefix: &Path) {
        // Always bump generation BEFORE taking cache locks.
        self.inner.generation.fetch_add(1, Ordering::Release);
        self.inner.indices.lock().retain(|k| !k.starts_with(prefix));
        self.inner
            .small_packs
            .lock()
            .retain(|k| !k.starts_with(prefix));
        bump_opfs_handle_epoch();
    }

    pub(crate) fn clear(&self) {
        self.inner.generation.fetch_add(1, Ordering::Release);
        self.inner.indices.lock().clear();
        self.inner.small_packs.lock().clear();
        INDEX_IN_FLIGHT.with(|m| m.borrow_mut().clear());
        bump_opfs_handle_epoch();
    }

    #[cfg(test)]
    pub(crate) fn index_load_count(&self) -> usize {
        self.inner.index_load_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn has_cached_index(&self, pack_path: &Path) -> bool {
        self.inner.indices.lock().get_cloned(pack_path).is_some()
    }
}

async fn read_exact_blob_range(
    pack_path: &Path,
    start: u64,
    end: u64,
    probe_mode: bool,
) -> io::Result<Vec<u8>> {
    let expected_len = end
        .checked_sub(start)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid pack read range"))?;
    let bytes = read_blob_range_resilient(pack_path, start, end, probe_mode).await?;
    if bytes.len() != expected_len {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "short read on pack section",
        ));
    }
    Ok(bytes)
}

async fn read_section_with_tail(
    pack_path: &Path,
    window: &TailWindow<'_>,
    start: u64,
    end: u64,
    probe_mode: bool,
) -> io::Result<Vec<u8>> {
    let (prefix, overlap) = window.split_range(start, end);
    match prefix {
        None => Ok(overlap.to_vec()),
        Some((p_start, p_end)) => {
            let head = read_exact_blob_range(pack_path, p_start, p_end, probe_mode).await?;
            if overlap.is_empty() {
                return Ok(head);
            }
            let mut combined = Vec::with_capacity(head.len() + overlap.len());
            combined.extend_from_slice(&head);
            combined.extend_from_slice(overlap);
            Ok(combined)
        }
    }
}

async fn hash_section_with_tail(
    pack_path: &Path,
    window: &TailWindow<'_>,
    start: u64,
    end: u64,
    probe_mode: bool,
) -> io::Result<u32> {
    let (prefix, overlap) = window.split_range(start, end);
    let mut hasher = crc32fast::Hasher::new();
    if let Some((p_start, p_end)) = prefix {
        let mut pos = p_start;
        while pos < p_end {
            let chunk_end = (pos + VERIFY_CHUNK_BYTES).min(p_end);
            let chunk = read_exact_blob_range(pack_path, pos, chunk_end, probe_mode).await?;
            hasher.update(&chunk);
            pos = chunk_end;
        }
    }
    if !overlap.is_empty() {
        hasher.update(overlap);
    }
    Ok(hasher.finalize())
}

async fn load_index_and_optional_payload(
    pack_path: &Path,
) -> io::Result<(CompactPackIndex, Option<Bytes>)> {
    let file = open_pack_file_snapshot(pack_path, false).await?;
    let file_size = file.size() as u64;
    if file_size < PACK_TRAILER_LEN {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack file smaller than trailer",
        ));
    }

    let tail_start = file_size.saturating_sub(PACK_TAIL_READ_BYTES);
    let tail = read_blob_range_resilient(pack_path, tail_start, file_size, false).await?;
    let window = TailWindow::new(&tail, tail_start, file_size)?;
    let bounds = window.parse_trailer()?;
    let trailer_start = file_size - PACK_TRAILER_LEN;

    // Validate meta CRC32 from the same read when covered (fetch exact span otherwise).
    if let Some(meta_slice) = window.slice_if_covered(bounds.meta_offset, trailer_start) {
        let _ = decode_meta(meta_slice, bounds)?;
    } else {
        let meta_bytes =
            read_section_with_tail(pack_path, &window, bounds.meta_offset, trailer_start, false)
                .await?;
        let _ = decode_meta(&meta_bytes, bounds)?;
    }

    let index = if let Some(index_slice) =
        window.slice_if_covered(bounds.index_offset, bounds.meta_offset)
    {
        decode_compact_index(index_slice, bounds)?
    } else {
        let combined = read_section_with_tail(
            pack_path,
            &window,
            bounds.index_offset,
            bounds.meta_offset,
            false,
        )
        .await?;
        decode_compact_index(&combined, bounds)?
    };

    // Strict invariant: cache full payload only when the entire file fit inside the 32 KiB read.
    let small_payload = if window.tail_start() == 0 {
        window
            .slice_if_covered(0, bounds.index_offset)
            .map(Bytes::copy_from_slice)
    } else {
        None
    };

    Ok((index, small_payload))
}

/// A hint for skipping the payload scan, never a substitute for validating the
/// trailer, fingerprint, index and each entry as it is read.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PackStamp {
    size: u64,
    modified_ms: u64,
}

impl PackStamp {
    pub(crate) fn from_file(file: &web_sys::File) -> Self {
        Self {
            size: file.size() as u64,
            modified_ms: file.last_modified() as u64,
        }
    }

    pub(crate) fn reusable_at(self, now_ms: u64) -> bool {
        // A second write in the same clock tick can have the same size and
        // lastModified. Leave such a pack unrecorded until it can be rechecked.
        self.size > PACK_TAIL_READ_BYTES && self.modified_ms != 0 && self.modified_ms < now_ms
    }

    async fn snapshot(path: &Path) -> Option<Self> {
        let file = open_pack_file_snapshot(path, true).await.ok()?;
        Some(Self::from_file(&file))
    }
}

/// A competing writer can publish a file while we download its replacement.
/// With no verified stamp, only reuse it after checking the entire payload.
pub(crate) async fn has_valid_pack(pack_path: &Path, expected_fp: &str) -> bool {
    verify_install_pack(pack_path, expected_fp, None)
        .await
        .is_some()
}

pub(crate) async fn verify_install_pack(
    path: &Path,
    expected_fp: &str,
    previous: Option<&PackStamp>,
) -> Option<PackStamp> {
    // A previous File may belong to a different generation of the same path.
    remove_thread_local_file_cache(path);
    let stamp = PackStamp::snapshot(path).await?;
    let unchanged = previous == Some(&stamp) && stamp.reusable_at(js_sys::Date::now() as u64);
    if check_sections(path, expected_fp, stamp.size, unchanged)
        .await
        .is_err()
    {
        remove_thread_local_file_cache(path);
        return None;
    }
    // A sliced read may recover from a stale File by reopening the path.
    // Never carry a validation result over to a different generation.
    (PackStamp::snapshot(path).await? == stamp).then_some(stamp)
}

async fn check_sections(
    path: &Path,
    expected_fp: &str,
    size: u64,
    unchanged: bool,
) -> io::Result<()> {
    let trailer_start = size
        .checked_sub(PACK_TRAILER_LEN)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "short pack trailer"))?;
    let start = size.saturating_sub(PACK_TAIL_READ_BYTES);
    let tail = read_exact_blob_range(path, start, size, true).await?;
    let window = TailWindow::new(&tail, start, size)?;
    let bounds = window.parse_trailer()?;
    let meta = if let Some(slice) = window.slice_if_covered(bounds.meta_offset, trailer_start) {
        decode_meta(slice, bounds)?
    } else {
        let bytes =
            read_section_with_tail(path, &window, bounds.meta_offset, trailer_start, true).await?;
        decode_meta(&bytes, bounds)?
    };
    if meta.fingerprint.as_ref() != expected_fp {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack fingerprint mismatch",
        ));
    }
    let index_crc =
        hash_section_with_tail(path, &window, bounds.index_offset, bounds.meta_offset, true)
            .await?;
    if index_crc != bounds.index_crc32 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack index CRC32 mismatch",
        ));
    }
    // Small packs are already in the tail. For an unknown or changed large
    // file, stream only the missing prefix in bounded chunks.
    if !unchanged
        && hash_section_with_tail(path, &window, 0, bounds.index_offset, true).await?
            != meta.payload_crc32
    {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack payload CRC32 mismatch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{PackFile, gzip};
    use crate::pack::stream_tgz_to_pack;
    use wasm_bindgen_test::wasm_bindgen_test;

    #[wasm_bindgen_test]
    async fn warm_checks_still_validate_metadata_and_changed_payloads() {
        let path = Path::new("/test_verified_pack/large.pack");
        let _ = tokio_fs_ext::remove_file(path).await;
        let tgz = gzip(&[PackFile::new("package/data", vec![7; 600 * 1024])]).unwrap();
        let stamp = stream_tgz_to_pack(&tgz, path, "fp").await.unwrap().unwrap();
        assert!(!stamp.reusable_at(stamp.modified_ms));
        assert!(stamp.reusable_at(stamp.modified_ms + 1));
        assert_eq!(
            verify_install_pack(path, "fp", Some(&stamp)).await,
            Some(stamp)
        );
        assert!(
            verify_install_pack(path, "wrong", Some(&stamp))
                .await
                .is_none()
        );

        let mut bytes = tokio_fs_ext::read(path).await.unwrap();
        // Same size, new timestamp. Keep all metadata and the entire tail intact.
        wasmtimer::tokio::sleep(std::time::Duration::from_millis(5)).await;
        bytes[16] ^= 1;
        tokio_fs_ext::write(path, &bytes).await.unwrap();
        assert!(
            verify_install_pack(path, "fp", Some(&stamp))
                .await
                .is_none()
        );
        assert!(!has_valid_pack(path, "fp").await);

        // Even a matching hint for an invalid index must not hide corruption.
        bytes[16] ^= 1;
        bytes[600 * 1024] ^= 1;
        tokio_fs_ext::write(path, &bytes).await.unwrap();
        remove_thread_local_file_cache(path);
        let modified = PackStamp::snapshot(path).await.unwrap();
        assert!(
            verify_install_pack(path, "fp", Some(&modified))
                .await
                .is_none()
        );
    }
}
