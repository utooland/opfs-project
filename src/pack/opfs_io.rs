//! OPFS browser I/O primitives and epoch-invalidated thread-local handle caches.

use std::cell::{Cell, RefCell};
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    DomException, File, FileSystemDirectoryHandle, FileSystemFileHandle,
    FileSystemGetDirectoryOptions, FileSystemGetFileOptions, StorageManager,
};

use crate::lru::CountLru;
use crate::path_util::absolutize;

const THREAD_FILE_CACHE_MAX_ENTRIES: usize = 1024;
const THREAD_DIR_CACHE_MAX_ENTRIES: usize = 1024;

/// Global epoch bumped only on directory/file removal or full `clear()` so
/// every worker thread lazily drops potentially stale OPFS handles.
static OPFS_HANDLE_EPOCH: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static LAST_SEEN_EPOCH: Cell<u64> = const { Cell::new(0) };
    static THREAD_FILE_CACHE: RefCell<CountLru<PathBuf, File>> =
        RefCell::new(CountLru::new(THREAD_FILE_CACHE_MAX_ENTRIES));
    static THREAD_DIR_CACHE: RefCell<CountLru<PathBuf, FileSystemDirectoryHandle>> =
        RefCell::new(CountLru::new(THREAD_DIR_CACHE_MAX_ENTRIES));
}

pub(crate) fn bump_opfs_handle_epoch() {
    OPFS_HANDLE_EPOCH.fetch_add(1, Ordering::Release);
}

#[cfg(test)]
pub(crate) fn current_opfs_handle_epoch() -> u64 {
    OPFS_HANDLE_EPOCH.load(Ordering::Acquire)
}

fn sync_epoch() {
    let global_epoch = OPFS_HANDLE_EPOCH.load(Ordering::Acquire);
    LAST_SEEN_EPOCH.with(|last| {
        if last.get() != global_epoch {
            THREAD_FILE_CACHE.with(|c| c.borrow_mut().clear());
            THREAD_DIR_CACHE.with(|c| c.borrow_mut().clear());
            last.set(global_epoch);
        }
    });
}

pub(crate) fn remove_thread_local_file_cache(path: &Path) {
    sync_epoch();
    if let Ok(virt) = virtualize_path(path) {
        THREAD_FILE_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.remove(&virt);
            cache.remove(path);
        });
    } else {
        THREAD_FILE_CACHE.with(|c| c.borrow_mut().remove(path));
    }
}

pub(crate) fn evict_dir_chain(parent: &Path) {
    sync_epoch();
    THREAD_DIR_CACHE.with(|c| {
        c.borrow_mut()
            .retain(|k, _| !k.starts_with(parent) && !parent.starts_with(k));
    });
}

pub(crate) fn clear_thread_local_dir_cache() {
    sync_epoch();
    THREAD_DIR_CACHE.with(|c| c.borrow_mut().clear());
}

#[cfg(test)]
pub(crate) fn thread_dir_cache_len() -> usize {
    sync_epoch();
    THREAD_DIR_CACHE.with(|c| c.borrow().len())
}

pub(crate) fn opfs_err(err: JsValue) -> io::Error {
    match err.dyn_ref::<DomException>() {
        Some(e) => match e.name().as_str() {
            "NotFoundError" => Error::new(ErrorKind::NotFound, e.message()),
            "NotAllowedError" | "SecurityError" => {
                Error::new(ErrorKind::PermissionDenied, e.message())
            }
            "NoModificationAllowedError" => Error::new(ErrorKind::WouldBlock, e.message()),
            "TypeMismatchError" => Error::new(ErrorKind::InvalidData, e.message()),
            "QuotaExceededError" => Error::new(ErrorKind::StorageFull, e.message()),
            "InvalidStateError" => Error::new(ErrorKind::InvalidInput, e.message()),
            "AbortError" => Error::new(ErrorKind::Interrupted, e.message()),
            _ => Error::other(format!("{}: {}", e.name(), e.message())),
        },
        None => {
            let msg = match Reflect::get(&err, &"message".into()) {
                Ok(m) => m
                    .as_string()
                    .unwrap_or_else(|| Object::from(err.clone()).to_string().into()),
                Err(_) => Object::from(err).to_string().into(),
            };
            Error::other(msg)
        }
    }
}

pub(crate) fn is_not_found_error(err: &JsValue) -> bool {
    err.dyn_ref::<DomException>()
        .is_some_and(|dom| dom.name() == "NotFoundError")
}

pub(crate) fn is_stale_non_not_found(err: &JsValue) -> bool {
    err.dyn_ref::<DomException>().is_some_and(|dom| {
        matches!(
            dom.name().as_str(),
            "NotReadableError" | "InvalidStateError"
        )
    })
}

pub(crate) fn virtualize_path(path: &Path) -> io::Result<PathBuf> {
    if path.has_root() {
        Ok(crate::path_util::lexical_normalize(path))
    } else {
        let cwd = tokio_fs_ext::current_dir()?;
        Ok(absolutize(path, &cwd))
    }
}

pub(crate) async fn opfs_root() -> io::Result<FileSystemDirectoryHandle> {
    let global = js_sys::global();
    let navigator = Reflect::get(&global, &"navigator".into()).map_err(opfs_err)?;
    let storage_val = Reflect::get(&navigator, &"storage".into()).map_err(opfs_err)?;
    let storage: StorageManager = storage_val.dyn_into::<StorageManager>().map_err(opfs_err)?;
    JsFuture::from(storage.get_directory())
        .await
        .map_err(opfs_err)?
        .dyn_into::<FileSystemDirectoryHandle>()
        .map_err(opfs_err)
}

pub(crate) async fn open_dir_handle(
    virt: &Path,
    create: bool,
    probe_mode: bool,
) -> io::Result<FileSystemDirectoryHandle> {
    sync_epoch();
    for attempt in 0..2 {
        if let Some(cached) = THREAD_DIR_CACHE.with(|c| c.borrow_mut().get(virt).cloned()) {
            return Ok(cached);
        }

        let mut current = virt;
        let mut missing_segments: Vec<&str> = Vec::new();
        let mut base_dir = None;

        loop {
            if current == Path::new("/") {
                break;
            }
            if let Some(cached) = THREAD_DIR_CACHE.with(|c| c.borrow_mut().get(current).cloned()) {
                base_dir = Some((current.to_path_buf(), cached));
                break;
            }
            if let Some(name) = current.file_name().and_then(|s| s.to_str()) {
                missing_segments.push(name);
            } else {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "non-utf8 directory segment",
                ));
            }
            match current.parent() {
                Some(p) => current = p,
                None => break,
            }
        }

        let used_cached_base = base_dir.is_some();
        let (mut cur_path, mut dir) = match base_dir {
            Some(pair) => pair,
            None => (PathBuf::from("/"), opfs_root().await?),
        };

        let opts = FileSystemGetDirectoryOptions::new();
        opts.set_create(create);
        let mut failed: Option<JsValue> = None;

        for seg in missing_segments.into_iter().rev() {
            match JsFuture::from(dir.get_directory_handle_with_options(seg, &opts)).await {
                Ok(h) => {
                    dir = h.unchecked_into::<FileSystemDirectoryHandle>();
                    cur_path.push(seg);
                    THREAD_DIR_CACHE.with(|c| c.borrow_mut().insert(cur_path.clone(), dir.clone()));
                }
                Err(js_err) => {
                    failed = Some(js_err);
                    break;
                }
            }
        }

        if let Some(js_err) = failed {
            if attempt == 0 && used_cached_base {
                if is_stale_non_not_found(&js_err) {
                    clear_thread_local_dir_cache();
                    continue;
                }
                if !probe_mode && is_not_found_error(&js_err) {
                    evict_dir_chain(virt);
                    continue;
                }
            }
            return Err(opfs_err(js_err));
        }

        return Ok(dir);
    }

    unreachable!()
}

pub(crate) async fn open_file_handle(
    path: &Path,
    create: bool,
    probe_mode: bool,
) -> io::Result<FileSystemFileHandle> {
    let virt = virtualize_path(path)?;
    let parent = virt
        .parent()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "pack path has no parent"))?;
    let file_name = virt
        .file_name()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "pack path has no file name"))?
        .to_string_lossy();

    let opts = FileSystemGetFileOptions::new();
    opts.set_create(create);

    for attempt in 0..2 {
        let dir = open_dir_handle(parent, create, probe_mode).await?;
        match JsFuture::from(dir.get_file_handle_with_options(&file_name, &opts)).await {
            Ok(h) => return Ok(h.unchecked_into::<FileSystemFileHandle>()),
            Err(js_err) => {
                if attempt == 0 {
                    if is_stale_non_not_found(&js_err) {
                        clear_thread_local_dir_cache();
                        continue;
                    }
                    if !probe_mode && is_not_found_error(&js_err) {
                        evict_dir_chain(parent);
                        continue;
                    }
                }
                return Err(opfs_err(js_err));
            }
        }
    }

    unreachable!()
}

pub(crate) async fn open_pack_file_snapshot(path: &Path, probe_mode: bool) -> io::Result<File> {
    sync_epoch();
    let virt = virtualize_path(path)?;
    if let Some(cached) = THREAD_FILE_CACHE.with(|c| c.borrow_mut().get(&virt).cloned()) {
        return Ok(cached);
    }
    let handle = open_file_handle(&virt, false, probe_mode).await?;
    let file: File = JsFuture::from(handle.get_file())
        .await
        .map_err(opfs_err)?
        .unchecked_into();
    THREAD_FILE_CACHE.with(|c| c.borrow_mut().insert(virt, file.clone()));
    Ok(file)
}

async fn read_blob_range(file: &File, start: u64, end: u64) -> Result<Vec<u8>, JsValue> {
    if end <= start {
        return Ok(Vec::new());
    }
    let blob = file.slice_with_f64_and_f64(start as f64, end as f64)?;
    let array_buffer = JsFuture::from(blob.array_buffer()).await?;
    Ok(Uint8Array::new(&array_buffer).to_vec())
}

pub(crate) async fn read_blob_range_resilient(
    path: &Path,
    start: u64,
    end: u64,
    probe_mode: bool,
) -> io::Result<Vec<u8>> {
    for attempt in 0..2 {
        let file = open_pack_file_snapshot(path, probe_mode).await?;
        match read_blob_range(&file, start, end).await {
            Ok(bytes) => return Ok(bytes),
            Err(js_err) => {
                if attempt == 0 && (is_not_found_error(&js_err) || is_stale_non_not_found(&js_err))
                {
                    remove_thread_local_file_cache(path);
                    continue;
                }
                return Err(opfs_err(js_err));
            }
        }
    }
    unreachable!()
}

/// Publish a small installation file. Another worker can remove a cached
/// parent between installations. Recreate that chain from the OPFS root
/// once, without retrying permission, quota or exclusive lock errors.
pub(crate) async fn write_with_parents(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "missing parent"))?;
    let result = async {
        tokio_fs_ext::create_dir_all(parent).await?;
        tokio_fs_ext::write(path, bytes).await
    }
    .await;
    match result {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => {
            evict_dir_chain(parent);
            open_dir_handle(parent, true, false).await?;
            tokio_fs_ext::write(path, bytes).await
        }
        other => other,
    }
}

/// Remove a file directly via a freshly resolved OPFS directory handle, bypassing
/// `tokio-fs-ext`'s cached parent handles (which can go stale across browser tabs).
pub(crate) async fn remove_file_direct(path: &Path) -> io::Result<()> {
    let virt = virtualize_path(path)?;
    let parent = virt
        .parent()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "path has no parent"))?;
    let file_name = virt
        .file_name()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy();

    evict_dir_chain(parent);
    let dir = open_dir_handle(parent, false, true).await?;
    JsFuture::from(dir.remove_entry(&file_name))
        .await
        .map_err(opfs_err)?;
    Ok(())
}
