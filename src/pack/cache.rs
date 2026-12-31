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
use futures::future::{LocalBoxFuture, WeakShared};
use parking_lot::Mutex;

use crate::lru::ByteLru;
use crate::pack::format::{
    CompactPackIndex, PACK_TAIL_READ_BYTES, PACK_TRAILER_LEN, PackFileSpan, TailWindow,
    decode_compact_index, decode_meta,
};
use crate::pack::opfs_io::{
    bump_opfs_handle_epoch, open_pack_file_snapshot, read_blob_range_resilient, remove_file_direct,
    remove_thread_local_file_cache,
};

pub(crate) const DEFAULT_PACK_INDEX_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const DEFAULT_SMALL_PACK_CACHE_MAX_BYTES: usize = 6 * 1024 * 1024;

type SharedIndexResult = Result<Arc<CompactPackIndex>, Arc<io::Error>>;
type IndexFlight = (u64, WeakShared<LocalBoxFuture<'static, SharedIndexResult>>);
type IndexFlightKey = (u64, PathBuf);

static NEXT_PACK_CACHE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Per-thread single-flight map avoids cross-thread `spawn_local` deadlocks
    /// when one worker blocks inside `readSync` or synchronous tar/gzip decoding.
    /// Keyed by `(instance_id, pack_path)` so multiple `PackCache` instances on the
    /// same worker remain isolated.
    static INDEX_IN_FLIGHT: RefCell<HashMap<IndexFlightKey, IndexFlight>> = RefCell::new(HashMap::new());
}

struct PackCacheInner {
    instance_id: u64,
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

impl PackCache {
    pub(crate) fn new(index_max_bytes: usize, small_pack_max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(PackCacheInner {
                instance_id: NEXT_PACK_CACHE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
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
        let instance_id = self.inner.instance_id;
        let flight_key = (instance_id, pack_path.to_path_buf());
        let shared = INDEX_IN_FLIGHT.with(|map| {
            let mut m = map.borrow_mut();
            if let Some((flight_gen, existing)) = m.get(&flight_key)
                && *flight_gen == start_gen
                && let Some(shared) = existing.upgrade()
            {
                return shared;
            }

            let inner = Arc::clone(&self.inner);
            let key = pack_path.to_path_buf();
            let guard_key = flight_key.clone();
            let fut: LocalBoxFuture<'static, SharedIndexResult> = async move {
                struct IndexFlightGuard {
                    key: IndexFlightKey,
                    start_gen: u64,
                }
                impl Drop for IndexFlightGuard {
                    fn drop(&mut self) {
                        INDEX_IN_FLIGHT.with(|flight| {
                            let mut fm = flight.borrow_mut();
                            if let Some((g, _)) = fm.get(&self.key)
                                && *g == self.start_gen
                            {
                                fm.remove(&self.key);
                            }
                        });
                    }
                }
                let _flight_guard = IndexFlightGuard {
                    key: guard_key,
                    start_gen,
                };

                #[cfg(test)]
                inner.index_load_count.fetch_add(1, Ordering::Relaxed);

                let loaded = load_index_and_optional_payload(&key).await;
                match loaded {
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
                    Err(LoadPackError::SmallPayloadCorrupt(err)) => {
                        inner.evict_prefix(&key);
                        remove_corrupt_pack_file(&key).await;
                        Err(Arc::new(err))
                    }
                    Err(LoadPackError::Io(err)) => {
                        // Evict cached File snapshot on decode/CRC/bounds error.
                        remove_thread_local_file_cache(&key);
                        Err(Arc::new(err))
                    }
                }
            }
            .boxed_local();

            let shared = fut.shared();
            // IndexFlightGuard re-enters this map on drop. Never let the map own
            // the last strong reference to an unfinished load.
            let weak = shared.downgrade().expect("new index load is not polled");
            m.insert(flight_key, (start_gen, weak));
            shared
        });

        match shared.await {
            Ok(idx) => Ok(idx),
            Err(arc_err) => Err(Error::new(arc_err.kind(), arc_err.to_string())),
        }
    }

    async fn handle_payload_corruption(&self, pack_path: &Path) -> io::Error {
        self.evict_prefix(pack_path);
        remove_corrupt_pack_file(pack_path).await;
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
                // `small_packs` payloads are validated against `meta.payload_crc32`
                // on insertion so repeated RAM hits avoid per-read scalar CRC32 overhead.
                return Ok(small.slice(start..slice_end));
            }
        }

        let expected_len = span.len as usize;
        let bytes = read_blob_range_resilient(pack_path, span.offset, end, false).await?;
        if bytes.len() == expected_len && crc32fast::hash(&bytes) == span.crc32 {
            return Ok(Bytes::from(bytes));
        }

        // Second check after dropping thread-local File handle to rule out stale snapshots.
        remove_thread_local_file_cache(pack_path);
        let fresh_bytes = read_blob_range_resilient(pack_path, span.offset, end, false).await?;
        if fresh_bytes.len() == expected_len && crc32fast::hash(&fresh_bytes) == span.crc32 {
            return Ok(Bytes::from(fresh_bytes));
        }

        Err(self.handle_payload_corruption(pack_path).await)
    }

    // A project may open a pack without having installed it. Check both
    // independently bounded caches and loads that have yet to publish an index.
    pub(crate) fn tracks_path(&self, path: &Path, recursive: bool) -> bool {
        let matches = |key: &PathBuf| key == path || (recursive && key.starts_with(path));
        if INDEX_IN_FLIGHT.with(|flights| {
            flights
                .borrow()
                .keys()
                .any(|(id, key)| *id == self.inner.instance_id && matches(key))
        }) {
            return true;
        }
        if recursive {
            self.inner.indices.lock().keys().any(matches)
                || self.inner.small_packs.lock().keys().any(matches)
        } else {
            self.inner.indices.lock().contains_key(path)
                || self.inner.small_packs.lock().contains_key(path)
        }
    }

    /// Prefix-evict matching `.pack` entries and bump global handle epoch.
    pub(crate) fn evict_prefix(&self, prefix: &Path) {
        self.inner.evict_prefix(prefix);
    }

    pub(crate) fn clear(&self) {
        self.inner.generation.fetch_add(1, Ordering::Release);
        self.inner.indices.lock().clear();
        self.inner.small_packs.lock().clear();
        let instance_id = self.inner.instance_id;
        INDEX_IN_FLIGHT.with(|m| m.borrow_mut().retain(|(id, _), _| *id != instance_id));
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

impl PackCacheInner {
    fn evict_prefix(&self, prefix: &Path) {
        // Always bump generation BEFORE taking cache locks.
        self.generation.fetch_add(1, Ordering::Release);
        self.indices.lock().retain(|k| !k.starts_with(prefix));
        self.small_packs.lock().retain(|k| !k.starts_with(prefix));
        bump_opfs_handle_epoch();
    }
}

async fn remove_corrupt_pack_file(pack_path: &Path) {
    remove_thread_local_file_cache(pack_path);
    if let Err(e) = tokio_fs_ext::remove_file(pack_path).await
        && e.kind() != ErrorKind::NotFound
    {
        let _ = remove_file_direct(pack_path).await;
    }
}

enum LoadPackError {
    SmallPayloadCorrupt(io::Error),
    Io(io::Error),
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

const INDEX_VERIFY_CHUNK_BYTES: u64 = 256 * 1024;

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
            let chunk_end = (pos + INDEX_VERIFY_CHUNK_BYTES).min(p_end);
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

async fn load_index_and_optional_payload_once(
    pack_path: &Path,
) -> Result<(CompactPackIndex, Option<Bytes>), LoadPackError> {
    let file = open_pack_file_snapshot(pack_path, false)
        .await
        .map_err(LoadPackError::Io)?;
    let file_size = file.size() as u64;
    if file_size < PACK_TRAILER_LEN {
        return Err(LoadPackError::Io(Error::new(
            ErrorKind::InvalidData,
            "pack file smaller than trailer",
        )));
    }

    let tail_start = file_size.saturating_sub(PACK_TAIL_READ_BYTES);
    let tail = read_blob_range_resilient(pack_path, tail_start, file_size, false)
        .await
        .map_err(LoadPackError::Io)?;
    let window = TailWindow::new(&tail, tail_start, file_size).map_err(LoadPackError::Io)?;
    let bounds = window.parse_trailer().map_err(LoadPackError::Io)?;
    let trailer_start = file_size - PACK_TRAILER_LEN;

    // Validate meta CRC32 from the same read when covered (fetch exact span otherwise).
    let meta = if let Some(meta_slice) = window.slice_if_covered(bounds.meta_offset, trailer_start)
    {
        decode_meta(meta_slice, bounds).map_err(LoadPackError::Io)?
    } else {
        let meta_bytes =
            read_section_with_tail(pack_path, &window, bounds.meta_offset, trailer_start, false)
                .await
                .map_err(LoadPackError::Io)?;
        decode_meta(&meta_bytes, bounds).map_err(LoadPackError::Io)?
    };

    let index = if let Some(index_slice) =
        window.slice_if_covered(bounds.index_offset, bounds.meta_offset)
    {
        decode_compact_index(index_slice, bounds).map_err(LoadPackError::Io)?
    } else {
        let combined = read_section_with_tail(
            pack_path,
            &window,
            bounds.index_offset,
            bounds.meta_offset,
            false,
        )
        .await
        .map_err(LoadPackError::Io)?;
        decode_compact_index(&combined, bounds).map_err(LoadPackError::Io)?
    };

    // Strict invariant: cache full payload only when the entire file fit inside the 32 KiB read
    // AND its payload CRC32 matches `meta.payload_crc32`, so RAM hits need no per-read CRC32.
    let small_payload = if window.tail_start() == 0 {
        let slice = window
            .slice_if_covered(0, bounds.index_offset)
            .ok_or_else(|| {
                LoadPackError::Io(Error::new(
                    ErrorKind::InvalidData,
                    "small pack payload out of tail window",
                ))
            })?;
        if crc32fast::hash(slice) != meta.payload_crc32 {
            return Err(LoadPackError::SmallPayloadCorrupt(Error::new(
                ErrorKind::InvalidData,
                format!("small pack payload CRC32 mismatch: {}", pack_path.display()),
            )));
        }
        Some(Bytes::copy_from_slice(slice))
    } else {
        None
    };

    Ok((index, small_payload))
}

async fn load_index_and_optional_payload(
    pack_path: &Path,
) -> Result<(CompactPackIndex, Option<Bytes>), LoadPackError> {
    match load_index_and_optional_payload_once(pack_path).await {
        Err(LoadPackError::SmallPayloadCorrupt(_)) => {
            // Re-read once with a fresh File handle to rule out a stale cross-tab snapshot.
            remove_thread_local_file_cache(pack_path);
            load_index_and_optional_payload_once(pack_path).await
        }
        other => other,
    }
}

/// Fast structural validity check for warm `install()`: validates Trailer + Meta
/// (`CRC32` + fingerprint) + Index `CRC32`, plus `payload_crc32` when the whole
/// file fits inside the single 32 KiB tail read (`tail_start == 0`, zero extra I/O).
///
/// Larger packs (`> 32 KiB`) skip full-payload streaming on install to keep warm
/// installs O(1) I/O per package; per-entry CRC32 verification and self-healing
/// eviction run on `read_entry`.
pub(crate) async fn has_valid_pack(pack_path: &Path, expected_fp: &str) -> bool {
    let Ok(file) = open_pack_file_snapshot(pack_path, true).await else {
        return false;
    };
    let file_size = file.size() as u64;
    if file_size < PACK_TRAILER_LEN {
        remove_thread_local_file_cache(pack_path);
        return false;
    }

    let tail_start = file_size.saturating_sub(PACK_TAIL_READ_BYTES);
    let Ok(tail) = read_blob_range_resilient(pack_path, tail_start, file_size, true).await else {
        return false;
    };
    let Ok(window) = TailWindow::new(&tail, tail_start, file_size) else {
        remove_thread_local_file_cache(pack_path);
        return false;
    };
    let Ok(bounds) = window.parse_trailer() else {
        remove_thread_local_file_cache(pack_path);
        return false;
    };
    let trailer_start = file_size - PACK_TRAILER_LEN;

    let meta_result = if let Some(meta_slice) =
        window.slice_if_covered(bounds.meta_offset, trailer_start)
    {
        decode_meta(meta_slice, bounds)
    } else {
        match read_section_with_tail(pack_path, &window, bounds.meta_offset, trailer_start, true)
            .await
        {
            Ok(fetched) => decode_meta(&fetched, bounds),
            Err(_) => {
                remove_thread_local_file_cache(pack_path);
                return false;
            }
        }
    };

    let Ok(meta) = meta_result else {
        remove_thread_local_file_cache(pack_path);
        return false;
    };
    if meta.fingerprint.as_ref() != expected_fp {
        return false;
    }

    let Ok(index_crc) = hash_section_with_tail(
        pack_path,
        &window,
        bounds.index_offset,
        bounds.meta_offset,
        true,
    )
    .await
    else {
        remove_thread_local_file_cache(pack_path);
        return false;
    };
    if index_crc != bounds.index_crc32 {
        remove_thread_local_file_cache(pack_path);
        return false;
    }

    if window.tail_start() == 0 {
        let Some(payload_slice) = window.slice_if_covered(0, bounds.index_offset) else {
            remove_thread_local_file_cache(pack_path);
            return false;
        };
        if crc32fast::hash(payload_slice) != meta.payload_crc32 {
            remove_thread_local_file_cache(pack_path);
            return false;
        }
    }

    true
}
