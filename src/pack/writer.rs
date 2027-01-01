//! Single-pass streaming `.pack` writer with atomic temp-file publication,
//! cached `move()` feature detection, and lock-internal verification fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Error, ErrorKind, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use flate2::bufread::MultiGzDecoder;
use js_sys::{Date, Math, Reflect, TypeError, Uint8Array};
use tar::Archive;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    DomException, File, FileSystemDirectoryHandle, FileSystemFileHandle,
    FileSystemReadWriteOptions, FileSystemSyncAccessHandle,
};

use crate::pack::cache::{PackStamp, has_valid_pack};
#[cfg(test)]
use crate::pack::format::parse_trailer;
use crate::pack::format::{
    PACK_TAIL_READ_BYTES, PACK_TRAILER_LEN, TailWindow, TrailerBounds, decode_meta,
    encode_compact_index, encode_meta, encode_trailer, normalize_tar_entry_path,
};
use crate::pack::opfs_io::{
    bump_opfs_handle_epoch, open_dir_handle, open_file_handle, opfs_err, remove_file_direct,
    remove_thread_local_file_cache, virtualize_path,
};

const PACK_WRITE_MIN_CHUNK_BYTES: usize = 64 * 1024;
const PACK_WRITE_MAX_CHUNK_BYTES: usize = 512 * 1024;
const LOCK_RETRY_DELAYS_MS: &[u64] = &[25, 50, 100, 200, 400, 800, 1000, 1000];
const ORPHAN_TMP_MAX_AGE_MS: f64 = 10.0 * 60.0 * 1000.0;

const MOVE_UNKNOWN: u8 = 0;
const MOVE_SUPPORTED: u8 = 1;
const MOVE_UNSUPPORTED: u8 = 2;

static MOVE_SUPPORT: AtomicU8 = AtomicU8::new(MOVE_UNKNOWN);

#[derive(Debug)]
pub(crate) enum PackWriteError {
    /// Corrupt/truncated gzip or tar stream (retryable on transient transfer corruption).
    InvalidArchive(io::Error),
    /// Permanently rejected archive (Zip-Slip traversal or >4 GiB entry; never retry).
    RejectedArchive(io::Error),
    /// OPFS storage I/O error.
    Io(io::Error),
}

enum MoveError {
    Unsupported,
    Contended,
    Io(io::Error),
}

pub(crate) fn adaptive_staging_bytes(tgz_len: usize) -> usize {
    tgz_len
        .saturating_mul(3)
        .clamp(PACK_WRITE_MIN_CHUNK_BYTES, PACK_WRITE_MAX_CHUNK_BYTES)
}

struct SyncHandleGuard(Option<FileSystemSyncAccessHandle>);

impl SyncHandleGuard {
    fn new(handle: FileSystemSyncAccessHandle) -> Self {
        Self(Some(handle))
    }

    fn get(&self) -> &FileSystemSyncAccessHandle {
        self.0
            .as_ref()
            .expect("SyncHandleGuard accessed after close")
    }

    fn close(&mut self) {
        if let Some(h) = self.0.take() {
            h.close();
        }
    }
}

impl Drop for SyncHandleGuard {
    fn drop(&mut self) {
        self.close();
    }
}

struct PackWriter<'a> {
    guard: &'a SyncHandleGuard,
    staging: Vec<u8>,
    staging_len: usize,
    disk_offset: u64,
    use_non_shared_fallback: bool,
}

impl<'a> PackWriter<'a> {
    fn new(guard: &'a SyncHandleGuard, staging_cap: usize) -> Self {
        Self {
            guard,
            staging: vec![
                0u8;
                staging_cap.clamp(PACK_WRITE_MIN_CHUNK_BYTES, PACK_WRITE_MAX_CHUNK_BYTES)
            ],
            staging_len: 0,
            disk_offset: 0,
            use_non_shared_fallback: false,
        }
    }

    fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let space = self.staging.len() - self.staging_len;
            if space == 0 {
                self.flush_staging()?;
                continue;
            }
            let take = space.min(data.len());
            self.staging[self.staging_len..self.staging_len + take].copy_from_slice(&data[..take]);
            self.staging_len += take;
            data = &data[take..];
        }
        Ok(())
    }

    fn write_slice_exact(
        guard: &SyncHandleGuard,
        use_non_shared_fallback: &mut bool,
        mut offset: u64,
        slice: &[u8],
    ) -> io::Result<u64> {
        let mut done = 0usize;
        while done < slice.len() {
            let opts = FileSystemReadWriteOptions::new();
            opts.set_at(offset as f64);
            let chunk = &slice[done..];

            let written = if *use_non_shared_fallback {
                let js_buf = Uint8Array::from(chunk);
                guard
                    .get()
                    .write_with_js_u8_array_and_options(&js_buf, &opts)
                    .map_err(opfs_err)?
            } else {
                match guard.get().write_with_u8_array_and_options(chunk, &opts) {
                    Ok(n) => n,
                    Err(js_err) if js_err.is_instance_of::<TypeError>() => {
                        *use_non_shared_fallback = true;
                        let js_buf = Uint8Array::from(chunk);
                        guard
                            .get()
                            .write_with_js_u8_array_and_options(&js_buf, &opts)
                            .map_err(opfs_err)?
                    }
                    Err(js_err) => return Err(opfs_err(js_err)),
                }
            };

            let n = written as usize;
            if n == 0 {
                return Err(Error::new(
                    ErrorKind::WriteZero,
                    "OPFS SyncAccessHandle wrote 0 bytes",
                ));
            }
            done += n;
            offset += n as u64;
        }
        Ok(offset)
    }

    fn flush_staging(&mut self) -> io::Result<()> {
        if self.staging_len == 0 {
            return Ok(());
        }
        let len = self.staging_len;
        let next_offset = Self::write_slice_exact(
            self.guard,
            &mut self.use_non_shared_fallback,
            self.disk_offset,
            &self.staging[..len],
        )?;
        self.disk_offset = next_offset;
        self.staging_len = 0;
        Ok(())
    }

    fn total_written(&self) -> u64 {
        self.disk_offset + self.staging_len as u64
    }
}

fn detect_move_supported() -> bool {
    match MOVE_SUPPORT.load(Ordering::Acquire) {
        MOVE_SUPPORTED => return true,
        MOVE_UNSUPPORTED => return false,
        _ => {}
    }

    let supported = (|| {
        let global = js_sys::global();
        let ctor = Reflect::get(&global, &"FileSystemFileHandle".into()).ok()?;
        let proto = Reflect::get(&ctor, &"prototype".into()).ok()?;
        let move_prop = Reflect::get(&proto, &"move".into()).ok()?;
        Some(move_prop.is_function())
    })()
    .unwrap_or(false);

    MOVE_SUPPORT.store(
        if supported {
            MOVE_SUPPORTED
        } else {
            MOVE_UNSUPPORTED
        },
        Ordering::Release,
    );
    supported
}

fn classify_move_error(js_err: JsValue) -> MoveError {
    if js_err.is_instance_of::<TypeError>() {
        return MoveError::Unsupported;
    }
    if let Some(dom) = js_err.dyn_ref::<DomException>() {
        return match dom.name().as_str() {
            "NotSupportedError" => MoveError::Unsupported,
            "NoModificationAllowedError" | "InvalidModificationError" | "NotFoundError" => {
                MoveError::Contended
            }
            _ => MoveError::Io(opfs_err(js_err)),
        };
    }
    MoveError::Io(opfs_err(js_err))
}

async fn try_atomic_move(
    tmp_handle: &FileSystemFileHandle,
    final_name: &str,
) -> Result<(), MoveError> {
    let move_val = Reflect::get(tmp_handle, &"move".into()).map_err(|_| MoveError::Unsupported)?;
    let move_fn = move_val
        .dyn_into::<js_sys::Function>()
        .map_err(|_| MoveError::Unsupported)?;
    let res = move_fn
        .call1(tmp_handle, &JsValue::from_str(final_name))
        .map_err(classify_move_error)?;
    if let Ok(promise) = res.dyn_into::<js_sys::Promise>() {
        JsFuture::from(promise).await.map_err(classify_move_error)?;
    }
    Ok(())
}

fn random_hex_suffix() -> String {
    let a = (Math::random() * (u32::MAX as f64)) as u32;
    let b = (Math::random() * (u32::MAX as f64)) as u32;
    format!("{a:08x}{b:08x}")
}

async fn remove_file_quiet(path: &Path) {
    remove_thread_local_file_cache(path);
    match tokio_fs_ext::remove_file(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            if let Err(de) = remove_file_direct(path).await
                && de.kind() != ErrorKind::NotFound
            {
                tracing::warn!(
                    "failed to remove file {} ({e}; direct fallback: {de})",
                    path.display()
                );
            }
        }
    }
}

/// Best-effort cleanup of stale orphaned tmp files belonging to `final_name`.
/// Only called AFTER `final_name` is confirmed valid, and only deletes files
/// whose `lastModified` is older than `ORPHAN_TMP_MAX_AGE_MS`.
async fn cleanup_stale_orphan_tmps(parent: &Path, final_name: &str) {
    let Ok(virt_parent) = virtualize_path(parent) else {
        return;
    };
    let Ok(dir): io::Result<FileSystemDirectoryHandle> =
        open_dir_handle(&virt_parent, false, true).await
    else {
        return;
    };
    let prefix = format!(".{final_name}.");
    let now_ms = Date::now();

    let Ok(entries_fn) = Reflect::get(&dir, &"entries".into()) else {
        return;
    };
    let Ok(entries_fn) = entries_fn.dyn_into::<js_sys::Function>() else {
        return;
    };
    let Ok(iter) = entries_fn.call0(&dir) else {
        return;
    };
    let Ok(next_fn) = Reflect::get(&iter, &"next".into()) else {
        return;
    };
    let Ok(next_fn) = next_fn.dyn_into::<js_sys::Function>() else {
        return;
    };

    loop {
        let Ok(step_promise) = next_fn.call0(&iter) else {
            break;
        };
        let Ok(step_promise) = step_promise.dyn_into::<js_sys::Promise>() else {
            break;
        };
        let Ok(step) = JsFuture::from(step_promise).await else {
            break;
        };
        if Reflect::get(&step, &"done".into())
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
        {
            break;
        }
        let Ok(pair) = Reflect::get(&step, &"value".into()) else {
            continue;
        };
        let arr: js_sys::Array = pair.into();
        let Some(name) = arr.get(0).as_string() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".tmp") {
            continue;
        }
        let Ok(handle) = arr.get(1).dyn_into::<FileSystemFileHandle>() else {
            continue;
        };
        let Ok(file_val) = JsFuture::from(handle.get_file()).await else {
            continue;
        };
        let Ok(file) = file_val.dyn_into::<File>() else {
            continue;
        };
        if now_ms - file.last_modified() >= ORPHAN_TMP_MAX_AGE_MS {
            let _ = JsFuture::from(dir.remove_entry(&name)).await;
        }
    }
}

/// Only large packs can benefit from a receipt. Reuse the writer's handle
/// instead of resolving every just-published file through OPFS a second time.
async fn written_stamp(handle: &FileSystemFileHandle, size: u64) -> Option<PackStamp> {
    if size <= PACK_TAIL_READ_BYTES {
        return None;
    }
    let file = JsFuture::from(handle.get_file())
        .await
        .ok()?
        .dyn_into::<File>()
        .ok()?;
    (file.size() as u64 == size).then(|| PackStamp::from_file(&file))
}

/// Stream a `.tgz` byte buffer into a `.pack` archive.
pub(crate) async fn stream_tgz_to_pack(
    tgz_bytes: &[u8],
    pack_path: &Path,
    fingerprint: &str,
) -> Result<Option<PackStamp>, PackWriteError> {
    stream_tgz_to_pack_with_store_hint(tgz_bytes, pack_path, fingerprint, false).await
}

pub(crate) async fn stream_tgz_to_pack_with_store_hint(
    tgz_bytes: &[u8],
    pack_path: &Path,
    fingerprint: &str,
    store_was_missing: bool,
) -> Result<Option<PackStamp>, PackWriteError> {
    let parent = pack_path
        .parent()
        .ok_or_else(|| PackWriteError::Io(Error::new(ErrorKind::InvalidInput, "no parent dir")))?;
    let final_name = pack_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| PackWriteError::Io(Error::new(ErrorKind::InvalidInput, "bad pack name")))?;
    let staging_cap = adaptive_staging_bytes(tgz_bytes.len());

    if !detect_move_supported() {
        return write_pack_in_place(tgz_bytes, pack_path, fingerprint, staging_cap).await;
    }

    let tmp_path = parent.join(format!(".{final_name}.{}.tmp", random_hex_suffix()));
    let tmp_handle = open_file_handle(&tmp_path, true, false)
        .await
        .map_err(PackWriteError::Io)?;

    let tmp_sync = match JsFuture::from(tmp_handle.create_sync_access_handle()).await {
        Ok(h) => h.unchecked_into::<FileSystemSyncAccessHandle>(),
        Err(js_err) => {
            // Always clean up our own temp file even if acquiring the handle failed.
            remove_file_quiet(&tmp_path).await;
            return Err(PackWriteError::Io(opfs_err(js_err)));
        }
    };

    let mut guard = SyncHandleGuard::new(tmp_sync);
    let write_res = stream_entries_into_handle(tgz_bytes, fingerprint, &guard, staging_cap);
    guard.close();

    let size = match write_res {
        Ok(size) => size,
        Err(err) => {
            remove_file_quiet(&tmp_path).await;
            return Err(err);
        }
    };

    if has_valid_pack(pack_path, fingerprint).await {
        remove_file_quiet(&tmp_path).await;
        cleanup_stale_orphan_tmps(parent, final_name).await;
        return Ok(None);
    }

    match try_atomic_move(&tmp_handle, final_name).await {
        Ok(()) => {
            remove_thread_local_file_cache(&tmp_path);
            remove_thread_local_file_cache(pack_path);
            bump_opfs_handle_epoch();
            // A new store has no leftovers from earlier installs. Still check
            // for racing writers before publishing and on move contention.
            let cleanup = async {
                if !store_was_missing {
                    cleanup_stale_orphan_tmps(parent, final_name).await;
                }
            };
            let (stamp, ()) = futures::join!(written_stamp(&tmp_handle, size), cleanup);
            Ok(stamp)
        }
        Err(MoveError::Unsupported) => {
            MOVE_SUPPORT.store(MOVE_UNSUPPORTED, Ordering::Release);
            remove_file_quiet(&tmp_path).await;
            write_pack_in_place(tgz_bytes, pack_path, fingerprint, staging_cap).await
        }
        Err(MoveError::Contended) => {
            remove_file_quiet(&tmp_path).await;
            if has_valid_pack(pack_path, fingerprint).await {
                cleanup_stale_orphan_tmps(parent, final_name).await;
                return Ok(None);
            }
            write_pack_in_place(tgz_bytes, pack_path, fingerprint, staging_cap).await
        }
        Err(MoveError::Io(err)) => {
            remove_file_quiet(&tmp_path).await;
            Err(PackWriteError::Io(err))
        }
    }
}

/// Write directly to `pack_path` under an exclusive `SyncAccessHandle`,
/// re-verifying inside the lock before ever truncating.
pub(crate) async fn write_pack_in_place(
    tgz_bytes: &[u8],
    pack_path: &Path,
    fingerprint: &str,
    staging_cap: usize,
) -> Result<Option<PackStamp>, PackWriteError> {
    let file_handle = open_file_handle(pack_path, true, false)
        .await
        .map_err(PackWriteError::Io)?;
    let mut delays = LOCK_RETRY_DELAYS_MS.iter().copied();
    let handle = loop {
        match JsFuture::from(file_handle.create_sync_access_handle()).await {
            Ok(h) => break h.unchecked_into::<FileSystemSyncAccessHandle>(),
            Err(js_err) => {
                let err = opfs_err(js_err);
                if err.kind() == ErrorKind::WouldBlock
                    && let Some(delay_ms) = delays.next()
                {
                    wasmtimer::tokio::sleep(Duration::from_millis(delay_ms)).await;
                    remove_thread_local_file_cache(pack_path);
                    if has_valid_pack(pack_path, fingerprint).await {
                        return Ok(None);
                    }
                    continue;
                }
                return Err(PackWriteError::Io(err));
            }
        }
    };

    let mut guard = SyncHandleGuard::new(handle);
    if verify_pack_via_sync_handle(guard.get(), fingerprint) {
        guard.close();
        remove_thread_local_file_cache(pack_path);
        return Ok(None);
    }

    guard
        .get()
        .truncate_with_u32(0)
        .map_err(opfs_err)
        .map_err(PackWriteError::Io)?;

    let res = stream_entries_into_handle(tgz_bytes, fingerprint, &guard, staging_cap);
    if res.is_err() {
        // Leave file visibly invalid before releasing the exclusive lock so concurrent
        // readers/writers never mistake partial bytes for a valid pack.
        let _ = guard.get().truncate_with_u32(0);
    }
    guard.close();
    remove_thread_local_file_cache(pack_path);
    bump_opfs_handle_epoch();

    match res {
        Ok(size) => Ok(written_stamp(&file_handle, size).await),
        Err(err) => {
            if !has_valid_pack(pack_path, fingerprint).await {
                remove_file_quiet(pack_path).await;
            }
            Err(err)
        }
    }
}

fn verify_pack_via_sync_handle(handle: &FileSystemSyncAccessHandle, expected_fp: &str) -> bool {
    let Ok(size_f64) = handle.get_size() else {
        return false;
    };
    let file_size = size_f64 as u64;
    if file_size < PACK_TRAILER_LEN {
        return false;
    }

    let read_from_handle = |offset: u64, len: usize| -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            let opts = FileSystemReadWriteOptions::new();
            opts.set_at((offset + done as u64) as f64);
            let n = match handle.read_with_u8_array_and_options(&mut buf[done..], &opts) {
                Ok(n) => n as usize,
                Err(js_err) if js_err.is_instance_of::<TypeError>() => {
                    let scratch = Uint8Array::new_with_length((len - done) as u32);
                    let n = handle
                        .read_with_js_u8_array_and_options(&scratch, &opts)
                        .map_err(opfs_err)? as usize;
                    scratch
                        .subarray(0, n as u32)
                        .copy_to(&mut buf[done..done + n]);
                    n
                }
                Err(js_err) => return Err(opfs_err(js_err)),
            };
            if n == 0 {
                return Err(Error::new(ErrorKind::UnexpectedEof, "short sync read"));
            }
            done += n;
        }
        Ok(buf)
    };

    let hash_range_from_handle = |start: u64, end: u64, hasher: &mut crc32fast::Hasher| -> bool {
        let mut pos = start;
        while pos < end {
            let chunk_len = ((end - pos) as usize).min(64 * 1024);
            let Ok(chunk) = read_from_handle(pos, chunk_len) else {
                return false;
            };
            hasher.update(&chunk);
            pos += chunk_len as u64;
        }
        true
    };

    let tail_start = file_size.saturating_sub(PACK_TAIL_READ_BYTES);
    let tail_len = (file_size - tail_start) as usize;
    let Ok(tail) = read_from_handle(tail_start, tail_len) else {
        return false;
    };
    let Ok(window) = TailWindow::new(&tail, tail_start, file_size) else {
        return false;
    };
    let Ok(bounds) = window.parse_trailer() else {
        return false;
    };
    let trailer_start = file_size - PACK_TRAILER_LEN;

    let meta = if let Some(meta_slice) = window.slice_if_covered(bounds.meta_offset, trailer_start)
    {
        decode_meta(meta_slice, bounds)
    } else {
        let Ok(fetched) = read_from_handle(bounds.meta_offset, bounds.meta_len as usize) else {
            return false;
        };
        decode_meta(&fetched, bounds)
    };

    let Ok(meta) = meta else {
        return false;
    };
    if meta.fingerprint.as_ref() != expected_fp {
        return false;
    }

    let hash_with_window = |start: u64, end: u64| -> Option<u32> {
        let (prefix, overlap) = window.split_range(start, end);
        let mut hasher = crc32fast::Hasher::new();
        if let Some((p_start, p_end)) = prefix
            && !hash_range_from_handle(p_start, p_end, &mut hasher)
        {
            return None;
        }
        if !overlap.is_empty() {
            hasher.update(overlap);
        }
        Some(hasher.finalize())
    };

    let Some(index_crc) = hash_with_window(bounds.index_offset, bounds.meta_offset) else {
        return false;
    };
    if index_crc != bounds.index_crc32 {
        return false;
    }

    let Some(payload_crc) = hash_with_window(0, bounds.index_offset) else {
        return false;
    };
    payload_crc == meta.payload_crc32
}

fn stream_entries_into_handle(
    tgz_bytes: &[u8],
    fingerprint: &str,
    guard: &SyncHandleGuard,
    staging_cap: usize,
) -> Result<u64, PackWriteError> {
    if tgz_bytes.is_empty() {
        return Err(PackWriteError::InvalidArchive(Error::new(
            ErrorKind::UnexpectedEof,
            "empty tgz archive",
        )));
    }
    let gz = MultiGzDecoder::new(tgz_bytes);
    let mut archive = Archive::new(gz);
    let mut writer = PackWriter::new(guard, staging_cap);

    let mut files: BTreeMap<String, (u64, u32, u32)> = BTreeMap::new();
    let mut explicit_dirs: BTreeSet<String> = BTreeSet::new();
    let mut read_buf = vec![0u8; 64 * 1024];
    let mut payload_hasher = crc32fast::Hasher::new();

    {
        let entries = archive.entries().map_err(PackWriteError::InvalidArchive)?;
        for entry_result in entries {
            let mut entry = entry_result.map_err(PackWriteError::InvalidArchive)?;
            let entry_type = entry.header().entry_type();
            let is_dir = entry_type.is_dir();

            if !is_dir && !entry_type.is_file() {
                continue;
            }

            let path = entry
                .path()
                .map_err(PackWriteError::InvalidArchive)?
                .to_path_buf();
            let Some(rel_path) =
                normalize_tar_entry_path(&path, is_dir).map_err(PackWriteError::RejectedArchive)?
            else {
                continue;
            };

            if is_dir {
                explicit_dirs.insert(rel_path);
                continue;
            }

            let entry_offset = writer.total_written();
            let mut entry_len: u64 = 0;
            let mut entry_hasher = crc32fast::Hasher::new();
            loop {
                let n = entry
                    .read(&mut read_buf)
                    .map_err(PackWriteError::InvalidArchive)?;
                if n == 0 {
                    break;
                }
                let slice = &read_buf[..n];
                writer.write_all(slice).map_err(PackWriteError::Io)?;
                payload_hasher.update(slice);
                entry_hasher.update(slice);
                entry_len += n as u64;
            }

            let entry_len_u32 = u32::try_from(entry_len).map_err(|_| {
                PackWriteError::RejectedArchive(Error::new(
                    ErrorKind::InvalidInput,
                    format!("tar entry exceeds 4 GiB limit: {rel_path}"),
                ))
            })?;
            files.insert(
                rel_path,
                (entry_offset, entry_len_u32, entry_hasher.finalize()),
            );
        }
    }

    // Drain the MultiGzDecoder to EOF so flate2 validates the gzip CRC32/ISIZE trailer(s)
    // and rejects trailing garbage before we commit the pack index/meta/trailer.
    let mut gz = archive.into_inner();
    loop {
        let n = gz
            .read(&mut read_buf)
            .map_err(PackWriteError::InvalidArchive)?;
        if n == 0 {
            break;
        }
    }

    let index_offset = writer.total_written();
    let index_bytes = encode_compact_index(&files, &explicit_dirs).map_err(PackWriteError::Io)?;
    let index_len = index_bytes.len() as u64;
    let index_crc32 = crc32fast::hash(&index_bytes);
    writer.write_all(&index_bytes).map_err(PackWriteError::Io)?;

    let meta_offset = index_offset + index_len;
    let meta_bytes =
        encode_meta(fingerprint, payload_hasher.finalize()).map_err(PackWriteError::Io)?;
    let meta_len = meta_bytes.len() as u64;
    let meta_crc32 = crc32fast::hash(&meta_bytes);
    writer.write_all(&meta_bytes).map_err(PackWriteError::Io)?;

    let trailer = encode_trailer(TrailerBounds {
        index_offset,
        index_len,
        meta_offset,
        meta_len,
        index_crc32,
        meta_crc32,
        file_size: meta_offset + meta_len + PACK_TRAILER_LEN,
    });
    writer.write_all(&trailer).map_err(PackWriteError::Io)?;
    writer.flush_staging().map_err(PackWriteError::Io)?;
    guard
        .get()
        .flush()
        .map_err(opfs_err)
        .map_err(PackWriteError::Io)?;

    Ok(writer.total_written())
}

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_dedicated_worker);

    use super::*;
    use crate::archive::{PackFile, gzip};
    use crate::pack::cache::{
        DEFAULT_PACK_INDEX_CACHE_MAX_BYTES, DEFAULT_SMALL_PACK_CACHE_MAX_BYTES, PackCache,
    };
    use crate::pack::opfs_io::{current_opfs_handle_epoch, thread_dir_cache_len};
    use wasm_bindgen_test::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[wasm_bindgen_test]
    fn test_pack_types_are_send_sync() {
        assert_send_sync::<crate::pack::format::CompactPackIndex>();
        assert_send_sync::<PackCache>();
        assert_send_sync::<crate::OpfsProject>();
    }

    #[wasm_bindgen_test]
    async fn test_small_and_large_pack_and_top_level_dir_fix() {
        let base = Path::new("/test_pack_roundtrip");
        let _ = tokio_fs_ext::remove_dir_all(base).await;

        // Small pack with explicit top-level `package/` dir entry (must NOT become phantom dir).
        let small_tgz = {
            use flate2::{Compression, GzBuilder};
            use std::io::Write;
            let mut enc = GzBuilder::new().write(Vec::new(), Compression::default());
            let mut dir_hdr = [0u8; 512];
            let dname = b"package/";
            dir_hdr[..dname.len()].copy_from_slice(dname);
            dir_hdr[100..108].copy_from_slice(b"0000755\0");
            dir_hdr[108..116].copy_from_slice(b"0001750\0");
            dir_hdr[116..124].copy_from_slice(b"0001750\0");
            dir_hdr[124..136].copy_from_slice(b"00000000000\0");
            dir_hdr[136..148].copy_from_slice(b"00000000000\0");
            dir_hdr[148..156].copy_from_slice(b"        ");
            dir_hdr[156] = b'5';
            dir_hdr[257..263].copy_from_slice(b"ustar\0");
            dir_hdr[263..265].copy_from_slice(b"00");
            let cksum: u32 = dir_hdr.iter().map(|&b| b as u32).sum();
            dir_hdr[148..156].copy_from_slice(format!("{cksum:06o}\0 ").as_bytes());
            enc.write_all(&dir_hdr).unwrap();

            let mut file_hdr = [0u8; 512];
            let fname = b"package/package.json";
            let payload = br#"{"name":"s"}"#;
            file_hdr[..fname.len()].copy_from_slice(fname);
            file_hdr[100..108].copy_from_slice(b"0000644\0");
            file_hdr[108..116].copy_from_slice(b"0001750\0");
            file_hdr[116..124].copy_from_slice(b"0001750\0");
            file_hdr[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
            file_hdr[136..148].copy_from_slice(b"00000000000\0");
            file_hdr[148..156].copy_from_slice(b"        ");
            file_hdr[156] = b'0';
            file_hdr[257..263].copy_from_slice(b"ustar\0");
            file_hdr[263..265].copy_from_slice(b"00");
            let fsum: u32 = file_hdr.iter().map(|&b| b as u32).sum();
            file_hdr[148..156].copy_from_slice(format!("{fsum:06o}\0 ").as_bytes());
            enc.write_all(&file_hdr).unwrap();
            let mut blk = [0u8; 512];
            blk[..payload.len()].copy_from_slice(payload);
            enc.write_all(&blk).unwrap();
            enc.write_all(&[0u8; 1024]).unwrap();
            enc.finish().unwrap()
        };

        let small_path = base.join("small.pack");
        stream_tgz_to_pack(&small_tgz, &small_path, "fp-s")
            .await
            .unwrap();
        assert!(has_valid_pack(&small_path, "fp-s").await);
        assert!(!has_valid_pack(&small_path, "fp-wrong").await);

        // Corrupt a single byte in the index region while keeping trailer & meta intact.
        let mut raw = tokio_fs_ext::read(&small_path).await.unwrap();
        let trailer_start = raw.len() - crate::pack::format::PACK_TRAILER_LEN as usize;
        let bounds =
            crate::pack::format::parse_trailer(&raw[trailer_start..], raw.len() as u64).unwrap();
        raw[bounds.index_offset as usize] ^= 0xff;
        let corrupt_idx_path = base.join("small-corrupt-idx.pack");
        tokio_fs_ext::write(&corrupt_idx_path, &raw).await.unwrap();
        assert!(!has_valid_pack(&corrupt_idx_path, "fp-s").await);

        let cache = PackCache::new(
            DEFAULT_PACK_INDEX_CACHE_MAX_BYTES,
            DEFAULT_SMALL_PACK_CACHE_MAX_BYTES,
        );
        let idx = cache.get_or_load_index(&small_path).await.unwrap();
        assert!(
            !idx.has_dir("package"),
            "top-level package/ must be stripped"
        );
        let span = idx.find_file("package.json").unwrap();
        assert_eq!(
            cache.read_entry(&small_path, span).await.unwrap().as_ref(),
            br#"{"name":"s"}"#
        );

        // Corrupt a single payload byte while keeping trailer, meta, and index intact:
        // has_valid_pack (7A) detects it immediately, and read_entry refuses dirty bytes & deletes the pack.
        let mut raw_payload_bad = tokio_fs_ext::read(&small_path).await.unwrap();
        raw_payload_bad[span.offset as usize] ^= 0x01;
        let corrupt_payload_path = base.join("small-corrupt-payload.pack");
        tokio_fs_ext::write(&corrupt_payload_path, &raw_payload_bad)
            .await
            .unwrap();
        assert!(!has_valid_pack(&corrupt_payload_path, "fp-s").await);
        assert!(
            cache.read_entry(&corrupt_payload_path, span).await.is_err(),
            "read_entry must reject corrupted payload bytes"
        );
        assert!(
            tokio_fs_ext::metadata(&corrupt_payload_path).await.is_err(),
            "read_entry must delete corrupted pack file"
        );

        // Large pack > 32 KiB: payload read via range, index loads once for 16 concurrent callers.
        let mut big = vec![0u8; 48 * 1024];
        for (i, b) in big.iter_mut().enumerate() {
            *b = ((i * 131) ^ (i >> 3)) as u8;
        }
        let big_tgz = gzip(&[
            PackFile::new("package/package.json", br#"{"name":"big"}"#.to_vec()),
            PackFile::new("package/big.bin", big.clone()),
        ])
        .unwrap();
        let big_path = base.join("big.pack");
        stream_tgz_to_pack(&big_tgz, &big_path, "fp-b")
            .await
            .unwrap();

        let loads_before = cache.index_load_count();
        let indices =
            futures::future::try_join_all((0..16).map(|_| cache.get_or_load_index(&big_path)))
                .await
                .unwrap();
        assert_eq!(indices.len(), 16);
        assert_eq!(cache.index_load_count(), loads_before + 1);
        let bspan = indices[0].find_file("big.bin").unwrap();
        assert_eq!(
            cache.read_entry(&big_path, bspan).await.unwrap().as_ref(),
            big.as_slice()
        );

        cache.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_write_pack_in_place_and_reverify_without_mutating_move_support() {
        let base = Path::new("/test_pack_in_place");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let path = base.join("in-place.pack");
        let tgz = gzip(&[PackFile::new(
            "package/a.js",
            b"export const a = 1;".to_vec(),
        )])
        .unwrap();

        write_pack_in_place(&tgz, &path, "fp-ip", adaptive_staging_bytes(tgz.len()))
            .await
            .unwrap();
        assert!(has_valid_pack(&path, "fp-ip").await);

        // Second call with matching fingerprint must keep existing valid pack without truncating.
        write_pack_in_place(b"corrupt", &path, "fp-ip", adaptive_staging_bytes(7))
            .await
            .unwrap();
        assert!(has_valid_pack(&path, "fp-ip").await);

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_new_store_avoids_reopening_dirs_but_keeps_concurrent_winner() {
        let base = Path::new("/test_pack_new_store");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let path = base.join("stores/a/-/a-1.0.0.pack");
        let first = gzip(&[PackFile::new("package/a.js", b"first".to_vec())]).unwrap();
        stream_tgz_to_pack_with_store_hint(&first, &path, "fp-a", true)
            .await
            .unwrap();

        if detect_move_supported() {
            // Moving the file invalidates all cached directory handles. A
            // cleanup scan would immediately reopen the parent directory.
            assert_eq!(thread_dir_cache_len(), 0);
        }
        assert!(has_valid_pack(&path, "fp-a").await);
        let original = tokio_fs_ext::read(&path).await.unwrap();

        // A second tab may have observed the store missing at the same time.
        let second = gzip(&[PackFile::new("package/a.js", b"second".to_vec())]).unwrap();
        stream_tgz_to_pack_with_store_hint(&second, &path, "fp-a", true)
            .await
            .unwrap();
        assert_eq!(tokio_fs_ext::read(&path).await.unwrap(), original);
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_cold_probe_not_found_does_not_clear_dir_cache() {
        let base = Path::new("/test_pack_probe_dir_cache");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let existing = base.join("stores/a/-/a-1.0.0.pack");
        let tgz = gzip(&[PackFile::new("package/a.js", b"ok".to_vec())]).unwrap();
        stream_tgz_to_pack(&tgz, &existing, "fp-a").await.unwrap();

        let dir_count_before = thread_dir_cache_len();
        assert!(dir_count_before > 0);
        let epoch_before = current_opfs_handle_epoch();

        // Probing a missing pack in a non-existent store subtree must NOT wipe dir cache or bump epoch.
        let missing = base.join("stores/missing/-/missing-1.0.0.pack");
        assert!(!has_valid_pack(&missing, "fp-m").await);
        assert_eq!(current_opfs_handle_epoch(), epoch_before);
        assert!(thread_dir_cache_len() >= dir_count_before);

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_stale_orphan_tmp_cleanup_keeps_fresh_tmp() {
        let base = Path::new("/test_pack_orphan_tmp");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let final_path = base.join("pkg-1.0.0.pack");
        let fresh_tmp = base.join(".pkg-1.0.0.pack.deadbeef.tmp");
        tokio_fs_ext::create_dir_all(base).await.unwrap();
        tokio_fs_ext::write(&fresh_tmp, b"in-progress")
            .await
            .unwrap();

        let tgz = gzip(&[PackFile::new("package/index.js", b"1".to_vec())]).unwrap();
        stream_tgz_to_pack(&tgz, &final_path, "fp-p").await.unwrap();

        // Fresh tmp file MUST survive so concurrent writers are never sabotaged.
        assert!(tokio_fs_ext::metadata(&fresh_tmp).await.is_ok());

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    fn push_ustar_header(out: &mut Vec<u8>, name: &str, size: usize, typeflag: u8, linkname: &str) {
        let mut hdr = [0u8; 512];
        let name_b = name.as_bytes();
        hdr[..name_b.len()].copy_from_slice(name_b);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{size:011o}\0");
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"14400000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = typeflag;
        if !linkname.is_empty() {
            let ln = linkname.as_bytes();
            hdr[157..157 + ln.len()].copy_from_slice(ln);
        }
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        hdr[148..156].copy_from_slice(format!("{cksum:06o}\0 ").as_bytes());
        out.extend_from_slice(&hdr);
    }

    fn push_tar_payload(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }

    fn gzip_raw(data: &[u8]) -> Vec<u8> {
        use flate2::{Compression, GzBuilder};
        use std::io::Write;
        let mut enc = GzBuilder::new().write(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn pax_record(key: &str, val: &str) -> Vec<u8> {
        let body = format!(" {key}={val}\n");
        let mut len = body.len() + 1;
        loop {
            let s = format!("{len}{body}");
            if s.len() == len {
                return s.into_bytes();
            }
            len = s.len();
        }
    }

    #[wasm_bindgen_test]
    async fn test_stream_tgz_gnu_longname_pax_global_symlinks_dups_and_empty() {
        use crate::pack::cache::PackCache;

        let base = Path::new("/test_pack_archive_edge");
        let _ = tokio_fs_ext::remove_dir_all(base).await;

        // 1. Empty tarball succeeds cleanly.
        let empty_pack = base.join("empty.pack");
        stream_tgz_to_pack(&gzip_raw(&[0u8; 1024]), &empty_pack, "fp-empty")
            .await
            .unwrap();
        assert!(has_valid_pack(&empty_pack, "fp-empty").await);

        // 2. Zip-Slip rejected with InvalidInput.
        let mut evil_tar = Vec::new();
        push_ustar_header(&mut evil_tar, "../escape.js", 5, b'0', "");
        push_tar_payload(&mut evil_tar, b"PWNED");
        evil_tar.resize(evil_tar.len() + 1024, 0);
        let evil_pack = base.join("evil.pack");
        match stream_tgz_to_pack(&gzip_raw(&evil_tar), &evil_pack, "fp-evil").await {
            Err(PackWriteError::RejectedArchive(e)) => {
                assert_eq!(e.kind(), ErrorKind::InvalidInput)
            }
            other => panic!("expected RejectedArchive, got {other:?}"),
        }
        assert!(tokio_fs_ext::metadata(&evil_pack).await.is_err());

        // 3. PAX global (g), GNU LongName (L), Unicode PAX (x), symlink/hardlink skip, dup last-wins.
        let long_rel = format!("{}leaf.txt", "longseg/".repeat(15));
        let long_full = format!("package/{long_rel}");
        let uni_rel = "docs/中文 空格/说明-🚀.md";
        let uni_full = format!("package/{uni_rel}");

        let mut tar = Vec::new();
        let g = pax_record("comment", "git-archive-sha");
        push_ustar_header(&mut tar, "pax_global_header", g.len(), b'g', "");
        push_tar_payload(&mut tar, &g);

        let mut gnu_name = long_full.as_bytes().to_vec();
        gnu_name.push(0);
        push_ustar_header(&mut tar, "././@LongLink", gnu_name.len(), b'L', "");
        push_tar_payload(&mut tar, &gnu_name);
        push_ustar_header(&mut tar, "gnu-placeholder", 7, b'0', "");
        push_tar_payload(&mut tar, b"GNU_VAL");

        let px = pax_record("path", &uni_full);
        push_ustar_header(&mut tar, "PaxHeader/u", px.len(), b'x', "");
        push_tar_payload(&mut tar, &px);
        push_ustar_header(&mut tar, "pax-u", 7, b'0', "");
        push_tar_payload(&mut tar, b"UNI_VAL");

        push_ustar_header(&mut tar, "package/sym.js", 0, b'2', "../../etc/passwd");
        push_ustar_header(&mut tar, "package/hard.js", 0, b'1', "package/dup.js");
        push_ustar_header(&mut tar, "package/dup.js", 5, b'0', "");
        push_tar_payload(&mut tar, b"FIRST");
        push_ustar_header(&mut tar, "package/dup.js", 6, b'0', "");
        push_tar_payload(&mut tar, b"SECOND");
        tar.resize(tar.len() + 1024, 0);

        let rich_pack = base.join("rich.pack");
        stream_tgz_to_pack(&gzip_raw(&tar), &rich_pack, "fp-rich")
            .await
            .unwrap();

        let cache = PackCache::new(1024 * 1024, 1024 * 1024);
        let idx = cache.get_or_load_index(&rich_pack).await.unwrap();
        assert!(idx.find_file("sym.js").is_none());
        assert!(idx.find_file("hard.js").is_none());
        let span = idx.find_file(&long_rel).unwrap();
        assert_eq!(
            cache.read_entry(&rich_pack, span).await.unwrap().as_ref(),
            b"GNU_VAL"
        );
        let span = idx.find_file(uni_rel).unwrap();
        assert_eq!(
            cache.read_entry(&rich_pack, span).await.unwrap().as_ref(),
            b"UNI_VAL"
        );
        let span = idx.find_file("dup.js").unwrap();
        assert_eq!(
            cache.read_entry(&rich_pack, span).await.unwrap().as_ref(),
            b"SECOND"
        );

        // Corrupt gzip CRC32 trailer, truncated 8-byte trailer, and trailing garbage must all
        // be rejected by draining MultiGzDecoder to EOF (even when tar contents decode cleanly).
        let rich_tgz = gzip_raw(&tar);
        let mut bad_crc_tgz = rich_tgz.clone();
        let len_tgz = bad_crc_tgz.len();
        bad_crc_tgz[len_tgz - 6] ^= 0xff;
        let bad_crc_pack = base.join("bad_crc_gz.pack");
        assert!(matches!(
            stream_tgz_to_pack(&bad_crc_tgz, &bad_crc_pack, "fp-bad-crc").await,
            Err(PackWriteError::InvalidArchive(_))
        ));
        assert!(tokio_fs_ext::metadata(&bad_crc_pack).await.is_err());

        let trunc_trailer_tgz = &rich_tgz[..rich_tgz.len() - 8];
        let trunc_pack = base.join("trunc_gz.pack");
        assert!(matches!(
            stream_tgz_to_pack(trunc_trailer_tgz, &trunc_pack, "fp-trunc").await,
            Err(PackWriteError::InvalidArchive(_))
        ));
        assert!(tokio_fs_ext::metadata(&trunc_pack).await.is_err());

        let mut trailing_garbage = rich_tgz.clone();
        trailing_garbage.extend_from_slice(b"GARBAGE");
        let garbage_pack = base.join("garbage_gz.pack");
        assert!(matches!(
            stream_tgz_to_pack(&trailing_garbage, &garbage_pack, "fp-garbage").await,
            Err(PackWriteError::InvalidArchive(_))
        ));
        assert!(tokio_fs_ext::metadata(&garbage_pack).await.is_err());

        // In-place overwrite must recover when an existing pack has a damaged index.
        let mut bad_idx = tokio_fs_ext::read(&rich_pack).await.unwrap();
        let t_start = bad_idx.len() - PACK_TRAILER_LEN as usize;
        let b = parse_trailer(&bad_idx[t_start..], bad_idx.len() as u64).unwrap();
        bad_idx[b.index_offset as usize] ^= 0xff;
        let ip_recover_path = base.join("ip_recover.pack");
        tokio_fs_ext::write(&ip_recover_path, &bad_idx)
            .await
            .unwrap();
        write_pack_in_place(&rich_tgz, &ip_recover_path, "fp-rich", 64 * 1024)
            .await
            .unwrap();
        assert!(has_valid_pack(&ip_recover_path, "fp-rich").await);
        cache.evict_prefix(&ip_recover_path);
        let recovered_idx = cache.get_or_load_index(&ip_recover_path).await.unwrap();
        let rspan = recovered_idx.find_file("dup.js").unwrap();
        assert_eq!(
            cache
                .read_entry(&ip_recover_path, rspan)
                .await
                .unwrap()
                .as_ref(),
            b"SECOND"
        );

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_read_entry_payload_corruption_self_evicts_small_and_large_packs() {
        use crate::pack::cache::PackCache;

        let base = Path::new("/test_pack_read_entry_crc_evict");
        let _ = tokio_fs_ext::remove_dir_all(base).await;

        // 1. Small pack (<= 32 KiB, hits `small_packs` in-memory cache path).
        let small_pack = base.join("small.pack");
        let small_payload = b"SMALL_PACK_OK_CONTENT_1234567890";
        let mut small_tar = Vec::new();
        push_ustar_header(
            &mut small_tar,
            "package/index.js",
            small_payload.len(),
            b'0',
            "",
        );
        push_tar_payload(&mut small_tar, small_payload);
        small_tar.resize(small_tar.len() + 1024, 0);
        stream_tgz_to_pack(&gzip_raw(&small_tar), &small_pack, "fp-small")
            .await
            .unwrap();
        assert!(has_valid_pack(&small_pack, "fp-small").await);

        let small_cache = PackCache::new(1024 * 1024, 1024 * 1024);
        let small_idx = small_cache.get_or_load_index(&small_pack).await.unwrap();
        let small_span = small_idx.find_file("index.js").unwrap();
        assert_eq!(
            small_cache
                .read_entry(&small_pack, small_span)
                .await
                .unwrap()
                .as_ref(),
            small_payload
        );

        // Corrupt a payload byte on disk while keeping trailer/meta/index intact.
        let mut small_bytes = tokio_fs_ext::read(&small_pack).await.unwrap();
        assert!(small_bytes.len() as u64 <= PACK_TAIL_READ_BYTES);
        small_bytes[small_span.offset as usize] ^= 0xff;
        tokio_fs_ext::write(&small_pack, &small_bytes)
            .await
            .unwrap();
        assert!(!has_valid_pack(&small_pack, "fp-small").await);

        // Reload on a fresh PackCache: small-pack payload CRC32 is verified on insertion,
        // so `get_or_load_index` immediately detects corruption, refuses to cache dirty
        // payload bytes, and deletes the corrupt `.pack`.
        let small_cache_fresh = PackCache::new(1024 * 1024, 1024 * 1024);
        let err = small_cache_fresh
            .get_or_load_index(&small_pack)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!small_cache_fresh.has_cached_index(&small_pack));
        assert!(tokio_fs_ext::metadata(&small_pack).await.is_err());

        // 2. A modified large pack must also fail the writer's reuse check.
        let large_pack = base.join("large.pack");
        let large_payload: Vec<u8> = (0..(48 * 1024)).map(|i| (i % 251) as u8).collect();
        let mut large_tar = Vec::new();
        push_ustar_header(
            &mut large_tar,
            "package/bundle.bin",
            large_payload.len(),
            b'0',
            "",
        );
        push_tar_payload(&mut large_tar, &large_payload);
        large_tar.resize(large_tar.len() + 1024, 0);
        stream_tgz_to_pack(&gzip_raw(&large_tar), &large_pack, "fp-large")
            .await
            .unwrap();
        assert!(has_valid_pack(&large_pack, "fp-large").await);

        let large_cache = PackCache::new(1024 * 1024, 1024 * 1024);
        let large_idx = large_cache.get_or_load_index(&large_pack).await.unwrap();
        let large_span = large_idx.find_file("bundle.bin").unwrap();
        assert_eq!(
            large_cache
                .read_entry(&large_pack, large_span)
                .await
                .unwrap()
                .as_ref(),
            large_payload.as_slice()
        );

        let mut large_bytes = tokio_fs_ext::read(&large_pack).await.unwrap();
        assert!(large_bytes.len() as u64 > PACK_TAIL_READ_BYTES);
        let flip_pos = 16usize;
        assert!((flip_pos as u64) < (large_bytes.len() as u64 - PACK_TAIL_READ_BYTES));
        large_bytes[flip_pos] ^= 0xff;
        tokio_fs_ext::write(&large_pack, &large_bytes)
            .await
            .unwrap();
        assert!(!has_valid_pack(&large_pack, "fp-large").await);

        let err = large_cache
            .read_entry(&large_pack, large_span)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!large_cache.has_cached_index(&large_pack));
        assert!(tokio_fs_ext::metadata(&large_pack).await.is_err());

        // 3. Empty tgz input is rejected explicitly before touching gzip/tar decoders.
        let empty_pack = base.join("empty-input.pack");
        assert!(matches!(
            stream_tgz_to_pack(b"", &empty_pack, "fp-empty").await,
            Err(PackWriteError::InvalidArchive(_))
        ));
        assert!(tokio_fs_ext::metadata(&empty_pack).await.is_err());

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_multi_member_gzip_valid_and_corrupt_second_member() {
        use crate::pack::cache::PackCache;

        let base = Path::new("/test_pack_multi_member_gz");
        let _ = tokio_fs_ext::remove_dir_all(base).await;

        let mut tar = Vec::new();
        push_ustar_header(&mut tar, "package/a.js", 6, b'0', "");
        push_tar_payload(&mut tar, b"PART_A");
        push_ustar_header(&mut tar, "package/b.js", 6, b'0', "");
        push_tar_payload(&mut tar, b"PART_B");
        tar.resize(tar.len() + 1024, 0);

        let split = tar.len() / 2;
        let member1 = gzip_raw(&tar[..split]);
        let member2 = gzip_raw(&tar[split..]);

        // 1. Valid concatenated two-member gzip succeeds and extracts both files.
        let mut valid_multi = Vec::with_capacity(member1.len() + member2.len());
        valid_multi.extend_from_slice(&member1);
        valid_multi.extend_from_slice(&member2);
        let ok_pack = base.join("multi_ok.pack");
        stream_tgz_to_pack(&valid_multi, &ok_pack, "fp-multi-ok")
            .await
            .unwrap();
        assert!(has_valid_pack(&ok_pack, "fp-multi-ok").await);

        let cache = PackCache::new(1024 * 1024, 1024 * 1024);
        let idx = cache.get_or_load_index(&ok_pack).await.unwrap();
        assert_eq!(
            cache
                .read_entry(&ok_pack, idx.find_file("a.js").unwrap())
                .await
                .unwrap()
                .as_ref(),
            b"PART_A"
        );
        assert_eq!(
            cache
                .read_entry(&ok_pack, idx.find_file("b.js").unwrap())
                .await
                .unwrap()
                .as_ref(),
            b"PART_B"
        );

        // 2. Corrupt CRC32 in the second gzip member must be rejected without committing `.pack`.
        let mut bad_member2 = member2.clone();
        let m2_len = bad_member2.len();
        bad_member2[m2_len - 6] ^= 0xff;
        let mut bad_multi = Vec::with_capacity(member1.len() + bad_member2.len());
        bad_multi.extend_from_slice(&member1);
        bad_multi.extend_from_slice(&bad_member2);
        let bad_pack = base.join("multi_bad.pack");
        assert!(matches!(
            stream_tgz_to_pack(&bad_multi, &bad_pack, "fp-multi-bad").await,
            Err(PackWriteError::InvalidArchive(_))
        ));
        assert!(tokio_fs_ext::metadata(&bad_pack).await.is_err());

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_large_meta_spanning_before_tail_start_loads_without_underflow() {
        use crate::pack::cache::PackCache;

        let base = Path::new("/test_pack_large_meta_underflow");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let path = base.join("large-meta.pack");

        // Fingerprint > 32 KiB pushes `meta_offset < tail_start` while remaining <= u16::MAX.
        let long_fp = "f".repeat(40_000);
        let tgz = gzip(&[
            PackFile::new("package/package.json", br#"{"name":"big-meta"}"#.to_vec()),
            PackFile::new("package/index.js", b"export const ok = true;".to_vec()),
        ])
        .unwrap();

        stream_tgz_to_pack(&tgz, &path, &long_fp).await.unwrap();
        assert!(has_valid_pack(&path, &long_fp).await);

        let cache = PackCache::new(1024 * 1024, 1024 * 1024);
        let idx = cache.get_or_load_index(&path).await.unwrap();
        let span = idx.find_file("index.js").unwrap();
        assert_eq!(
            cache.read_entry(&path, span).await.unwrap().as_ref(),
            b"export const ok = true;"
        );

        // Also exercise in-place re-verification (`verify_pack_via_sync_handle`) with large meta.
        write_pack_in_place(b"corrupt", &path, &long_fp, 64 * 1024)
            .await
            .unwrap();
        assert!(has_valid_pack(&path, &long_fp).await);

        cache.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }
}
