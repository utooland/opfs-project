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
    CompactPackIndex, PACK_TAIL_READ_BYTES, PACK_TRAILER_LEN, PackFileSpan, decode_compact_index,
    decode_meta, parse_trailer,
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

const PAYLOAD_VERIFY_CHUNK_BYTES: u64 = 256 * 1024;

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
    if tail.len() < PACK_TRAILER_LEN as usize {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "short read on pack trailer",
        ));
    }

    let trailer = &tail[tail.len() - PACK_TRAILER_LEN as usize..];
    let bounds = parse_trailer(trailer, file_size)?;
    let trailer_start = file_size - PACK_TRAILER_LEN;

    // Validate meta CRC32 from the same read when covered (fetch exact span otherwise).
    if bounds.meta_offset >= tail_start {
        let s = (bounds.meta_offset - tail_start) as usize;
        let e = (trailer_start - tail_start) as usize;
        let _ = decode_meta(&tail[s..e], bounds)?;
    } else {
        let meta_bytes =
            read_blob_range_resilient(pack_path, bounds.meta_offset, trailer_start, false).await?;
        let _ = decode_meta(&meta_bytes, bounds)?;
    }

    let index = if bounds.index_offset >= tail_start {
        let s = (bounds.index_offset - tail_start) as usize;
        let e = (bounds.meta_offset - tail_start) as usize;
        decode_compact_index(&tail[s..e], bounds)?
    } else {
        // Reuse the overlapping tail portion and only fetch `[index_offset .. tail_start)`.
        let mut combined = Vec::with_capacity(bounds.index_len as usize);
        let head =
            read_blob_range_resilient(pack_path, bounds.index_offset, tail_start, false).await?;
        combined.extend_from_slice(&head);
        let overlap_end = (bounds.meta_offset - tail_start) as usize;
        combined.extend_from_slice(&tail[..overlap_end]);
        decode_compact_index(&combined, bounds)?
    };

    // Strict invariant: cache full payload only when the entire file fit inside the 32 KiB read.
    let small_payload = if tail_start == 0 {
        Some(Bytes::copy_from_slice(
            &tail[..bounds.index_offset as usize],
        ))
    } else {
        None
    };

    Ok((index, small_payload))
}

/// Full validity check reading Trailer + Meta (`CRC32` + fingerprint) + Index `CRC32`
/// + Payload `CRC32`. Packs `<= PACK_TAIL_READ_BYTES` (32 KiB) validate everything in
/// a single Blob slice with zero extra I/O; larger packs stream `[0 .. index_offset)`
/// in 256 KiB chunks so any single-bit payload corruption heals in a single `install()`.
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
    if tail.len() < PACK_TRAILER_LEN as usize {
        remove_thread_local_file_cache(pack_path);
        return false;
    }

    let trailer = &tail[tail.len() - PACK_TRAILER_LEN as usize..];
    let Ok(bounds) = parse_trailer(trailer, file_size) else {
        remove_thread_local_file_cache(pack_path);
        return false;
    };
    let trailer_start = file_size - PACK_TRAILER_LEN;

    let meta_result = if bounds.meta_offset >= tail_start {
        let s = (bounds.meta_offset - tail_start) as usize;
        let e = (trailer_start - tail_start) as usize;
        decode_meta(&tail[s..e], bounds)
    } else {
        match read_blob_range_resilient(pack_path, bounds.meta_offset, trailer_start, true).await {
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

    let index_crc = if bounds.index_offset >= tail_start {
        let s = (bounds.index_offset - tail_start) as usize;
        let e = (bounds.meta_offset - tail_start) as usize;
        crc32fast::hash(&tail[s..e])
    } else {
        let mut hasher = crc32fast::Hasher::new();
        let prefix_end = tail_start.min(bounds.meta_offset);
        let Ok(head) =
            read_blob_range_resilient(pack_path, bounds.index_offset, prefix_end, true).await
        else {
            remove_thread_local_file_cache(pack_path);
            return false;
        };
        hasher.update(&head);
        if bounds.meta_offset > tail_start {
            let overlap_end = (bounds.meta_offset - tail_start) as usize;
            hasher.update(&tail[..overlap_end]);
        }
        hasher.finalize()
    };

    if index_crc != bounds.index_crc32 {
        remove_thread_local_file_cache(pack_path);
        return false;
    }

    let payload_crc = if tail_start == 0 {
        crc32fast::hash(&tail[..bounds.index_offset as usize])
    } else {
        let mut hasher = crc32fast::Hasher::new();
        let stream_end = tail_start.min(bounds.index_offset);
        let mut pos = 0u64;
        while pos < stream_end {
            let chunk_end = (pos + PAYLOAD_VERIFY_CHUNK_BYTES).min(stream_end);
            let Ok(chunk) = read_blob_range_resilient(pack_path, pos, chunk_end, true).await else {
                remove_thread_local_file_cache(pack_path);
                return false;
            };
            hasher.update(&chunk);
            pos = chunk_end;
        }
        if bounds.index_offset > tail_start {
            let overlap_end = (bounds.index_offset - tail_start) as usize;
            hasher.update(&tail[..overlap_end]);
        }
        hasher.finalize()
    };

    if payload_crc != meta.payload_crc32 {
        remove_thread_local_file_cache(pack_path);
        return false;
    }

    true
}
