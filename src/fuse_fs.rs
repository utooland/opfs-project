//! Pack-mount (`fuse.link`) filesystem layer.
//!
//! A `fuse.link` file placed inside `node_modules/<pkg>/` points to either an
//! immutable `.pack` archive in the store, a local workspace directory (`|dir`),
//! or a legacy extracted store directory for backward-compatible reads.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures::FutureExt;
use futures::future::{LocalBoxFuture, WeakShared};
use futures::lock::Mutex as AsyncMutex;
use parking_lot::Mutex;
use tokio_fs_ext::{DirEntry, FileType, Metadata};

use crate::lru::CountLru;
use crate::pack::format::CompactPackIndex;
use crate::pack::{
    self, DEFAULT_PACK_INDEX_CACHE_MAX_BYTES, DEFAULT_SMALL_PACK_CACHE_MAX_BYTES, PackCache,
};
use crate::path_util::{absolutize, normalize_rel_path};

// Low bits hold the hint. The rest count mutations, including true -> true writes.
const ROOT_EXTRA_MASK: u64 = 0b11;
const ROOT_EXTRA_UNKNOWN: u64 = 0;
const ROOT_EXTRA_FALSE: u64 = 1;
const ROOT_EXTRA_TRUE: u64 = 2;
const MAX_FUSE_LINK_DEPTH: usize = 8;

// An upgrade may turn an archive directory into a file. Keep any local
// extras on disk, but never let a fallback walk through that file.
fn check_pack_parents(index: &CompactPackIndex, key: &str, path: &Path) -> Result<()> {
    if key
        .match_indices('/')
        .any(|(end, _)| index.find_file(&key[..end]).is_some())
    {
        return Err(Error::new(
            ErrorKind::NotADirectory,
            format!("not a directory: {}", path.display()),
        ));
    }
    Ok(())
}

/// Kind of external filesystem mutation passed to [`OpfsProject::invalidate_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    /// Overwrote or updated an existing file.
    Write,
    /// Created a new file or directory.
    Create,
    /// Removed a file or directory (bumps global handle epoch & generation).
    Remove,
}

// ── FuseLink (public SemVer-stable representation) ───────────────────────

/// Parsed representation of a `fuse.link` file.
#[derive(Debug, Clone)]
pub struct FuseLink {
    /// Absolute OPFS path to the target `.pack` archive or extracted directory.
    pub target_dir: PathBuf,
}

fn parse_fuse_link_with_kind(content: &str) -> Option<(FuseLink, bool)> {
    let line = content.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    let (path, tag) = match line.split_once('|') {
        Some((p, t)) => (p, Some(t.trim())),
        None => (line, None),
    };
    let target_dir = PathBuf::from(path);
    let is_pack = match tag {
        Some("dir") => false,
        Some("pack") => true,
        _ => target_dir.extension().and_then(|s| s.to_str()) == Some("pack"),
    };
    Some((FuseLink { target_dir }, is_pack))
}

fn format_fuse_link_content(target_dir: &Path, is_pack: bool) -> String {
    let tag = if !is_pack {
        "|dir"
    } else if target_dir.extension().is_some_and(|ext| ext == "pack") {
        ""
    } else {
        "|pack"
    };
    format!("{}{tag}\n", target_dir.display())
}

impl FuseLink {
    /// Parse the first line of a `fuse.link` file.
    ///
    /// To preserve explicit `|dir` / `|pack` discriminators (for example,
    /// workspace directories whose name ends in `.pack`), use [`Self::parse_with_kind`].
    pub fn parse(content: &str) -> Option<Self> {
        parse_fuse_link_with_kind(content).map(|(link, _)| link)
    }

    /// Parse a `fuse.link` file and return `(link, is_pack)`, honoring explicit
    /// `|dir` and `|pack` discriminators over extension-based heuristics.
    pub fn parse_with_kind(content: &str) -> Option<(Self, bool)> {
        parse_fuse_link_with_kind(content)
    }

    /// Serialize back to the on-disk format using the target extension heuristic.
    ///
    /// Use [`Self::to_dir_content`] or [`Self::to_pack_content`] when the target
    /// kind must be preserved explicitly (e.g. directories ending in `.pack`).
    pub fn to_content(&self) -> String {
        format_fuse_link_content(&self.target_dir, self.is_pack())
    }

    /// Serialize as an explicit directory `fuse.link` entry (`<path>|dir\n`).
    pub fn to_dir_content(&self) -> String {
        format_fuse_link_content(&self.target_dir, false)
    }

    /// Serialize as a pack entry, retaining `|pack` when the extension is ambiguous.
    pub fn to_pack_content(&self) -> String {
        format_fuse_link_content(&self.target_dir, true)
    }

    /// Returns `true` when `target_dir` has a `.pack` extension.
    ///
    /// Because `FuseLink` keeps only `target_dir` for SemVer stability, callers
    /// handling explicit `|dir` links should use [`Self::parse_with_kind`].
    pub fn is_pack(&self) -> bool {
        self.target_dir.extension().and_then(|s| s.to_str()) == Some("pack")
    }
}

/// Tri-state result used internally by `OpfsProject` so misses inside a
/// known-clean `.pack` package short-circuit without redundant OPFS probes.
pub(crate) enum FuseOutcome<T> {
    Hit(T),
    DefiniteNotFound,
    NotManaged,
}

/// Physical destination for a project mutation.
pub(crate) enum MutationTarget {
    Direct,
    Routed(PathBuf),
}

struct CachedFuseLink {
    link: Arc<FuseLink>,
    is_pack: bool,
    root_has_extra: AtomicU64,
    extra_probe_lock: AsyncMutex<()>,
}

impl CachedFuseLink {
    fn new(link: Arc<FuseLink>, is_pack: bool, root_has_extra: Option<bool>) -> Self {
        let state = match root_has_extra {
            None => ROOT_EXTRA_UNKNOWN,
            Some(false) => ROOT_EXTRA_FALSE,
            Some(true) => ROOT_EXTRA_TRUE,
        };
        Self {
            link,
            is_pack,
            root_has_extra: AtomicU64::new(state),
            extra_probe_lock: AsyncMutex::new(()),
        }
    }

    // Mutations are serialized by the links lock. An async probe can only
    // change the hint, never the mutation counter.
    fn mark_extra_change(&self, hint: u64) {
        let version = self.root_has_extra.load(Ordering::Relaxed) & !ROOT_EXTRA_MASK;
        let next = version.wrapping_add(ROOT_EXTRA_MASK + 1);
        self.root_has_extra.store(next | hint, Ordering::Release);
    }

    fn publish_extra_probe(&self, before: u64, has_extra: bool) -> bool {
        let hint = if has_extra {
            ROOT_EXTRA_TRUE
        } else {
            ROOT_EXTRA_FALSE
        };
        match self.root_has_extra.compare_exchange(
            before,
            (before & !ROOT_EXTRA_MASK) | hint,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => has_extra,
            // A newer mutation wins. Unknown must allow a physical lookup.
            Err(current) => current & ROOT_EXTRA_MASK != ROOT_EXTRA_FALSE,
        }
    }
}

enum LinkState {
    Present(Arc<CachedFuseLink>),
    Absent,
}

type SharedLinkResult = Option<Arc<CachedFuseLink>>;
type LinkFlight = (u64, WeakShared<LocalBoxFuture<'static, SharedLinkResult>>);
type LinkFlightKey = (u64, PathBuf);

static NEXT_FUSE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Per-thread single-flight map for `fuse.link` disk probes (avoids cross-thread
    /// `spawn_local` deadlocks and duplicate concurrent probes on the same worker).
    /// Keyed by `(instance_id, fuse_link_path)` so multiple `FuseFs` instances on the
    /// same worker never share or clear each other's in-flight probes.
    static LINK_IN_FLIGHT: RefCell<HashMap<LinkFlightKey, LinkFlight>> = RefCell::new(HashMap::new());
}

struct FuseLinksState {
    instance_id: u64,
    links: Mutex<CountLru<PathBuf, LinkState>>,
    generation: AtomicU64,
    #[cfg(test)]
    link_disk_reads: AtomicUsize,
}

// ── FuseFs ───────────────────────────────────────────────────────────────

// Paths accepted by the most recent successful install at each project root.
// They survive cache eviction. A different target at the same mount point
// does not inherit workspace write routing.
struct InstallPaths {
    store: PathBuf,
    workspaces: HashMap<PathBuf, PathBuf>,
}

/// Fuse-link aware filesystem overlay.
pub struct FuseFs {
    state: Arc<FuseLinksState>,
    pack_cache: Arc<PackCache>,
    installs: Mutex<HashMap<PathBuf, InstallPaths>>,
    #[cfg(test)]
    extra_probe_count: AtomicUsize,
}

impl FuseFs {
    pub fn new(fuse_cache_max_entries: usize) -> Self {
        Self {
            state: Arc::new(FuseLinksState {
                instance_id: NEXT_FUSE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                links: Mutex::new(CountLru::new(fuse_cache_max_entries)),
                generation: AtomicU64::new(0),
                #[cfg(test)]
                link_disk_reads: AtomicUsize::new(0),
            }),
            pack_cache: Arc::new(PackCache::new(
                DEFAULT_PACK_INDEX_CACHE_MAX_BYTES,
                DEFAULT_SMALL_PACK_CACHE_MAX_BYTES,
            )),
            installs: Mutex::new(HashMap::new()),
            #[cfg(test)]
            extra_probe_count: AtomicUsize::new(0),
        }
    }

    pub(crate) fn set_pack_index_cache_max_bytes(&self, max_bytes: usize) {
        self.pack_cache.set_index_cache_max_bytes(max_bytes);
    }

    pub(crate) fn evict_pack(&self, pack_path: &Path) {
        self.pack_cache.evict_prefix(pack_path);
    }

    pub(crate) fn record_install(
        &self,
        root: &Path,
        store: &Path,
        workspaces: impl Iterator<Item = (PathBuf, PathBuf)>,
    ) {
        let paths = InstallPaths {
            store: store.to_owned(),
            workspaces: workspaces.collect(),
        };
        self.installs.lock().insert(root.to_owned(), paths);
    }

    /// Invalidate omitted `fuse.link` directories in one lock pass.
    ///
    /// - `absent_dirs`: directories confirmed absent on disk (updates existing
    ///   LRU entries in place to `LinkState::Absent` without inserting new keys).
    /// - `evict_dirs`: directories whose removal failed with a non-NotFound error
    ///   (drops existing entries so subsequent reads re-probe disk).
    /// - `did_disk_remove`: whether any OPFS file/dir entry was actually removed.
    pub(crate) fn invalidate_omitted_links(
        &self,
        absent_dirs: &[PathBuf],
        evict_dirs: &[PathBuf],
        did_disk_remove: bool,
    ) {
        self.state.generation.fetch_add(1, Ordering::Release);

        let absent_paths: Vec<PathBuf> = absent_dirs.iter().map(|d| d.join("fuse.link")).collect();
        let evict_paths: Vec<PathBuf> = evict_dirs.iter().map(|d| d.join("fuse.link")).collect();
        let mut had_present = false;

        {
            let mut links = self.state.links.lock();
            if links.is_empty() {
                drop(links);
                if did_disk_remove {
                    pack::opfs_io::bump_opfs_handle_epoch();
                }
                return;
            }

            let mut affected_ancestors: HashSet<PathBuf> = HashSet::new();
            for dir in absent_dirs.iter().chain(evict_dirs.iter()) {
                let mut cur = dir.parent();
                while let Some(ancestor) = cur {
                    if !affected_ancestors.insert(ancestor.to_path_buf()) {
                        break;
                    }
                    cur = ancestor.parent();
                }
            }

            for path in &absent_paths {
                if let Some(slot) = links.get_mut(path) {
                    if matches!(slot, LinkState::Present(_)) {
                        had_present = true;
                    }
                    *slot = LinkState::Absent;
                }
            }

            for path in &evict_paths {
                if let Some(prev) = links.remove(path)
                    && matches!(prev, LinkState::Present(_))
                {
                    had_present = true;
                }
            }

            if !affected_ancestors.is_empty() {
                links.retain(|fuse_link_path, state| {
                    if let LinkState::Present(entry) = state
                        && let Some(fuse_dir) = fuse_link_path.parent()
                        && affected_ancestors.contains(fuse_dir)
                    {
                        entry.mark_extra_change(ROOT_EXTRA_UNKNOWN);
                    }
                    true
                });
            }
        }

        if did_disk_remove || had_present {
            pack::opfs_io::bump_opfs_handle_epoch();
        }
    }

    /// Re-probe inactive links anywhere in this project, including physical
    /// workspace children that another instance has already removed from both
    /// disk and the inventory. This evicts cache entries only.
    pub(crate) fn invalidate_inactive_links(&self, cwd: &Path, active: &HashSet<PathBuf>) {
        let mut links = self.state.links.lock();
        self.state.generation.fetch_add(1, Ordering::Release);
        links.retain(|key, _| {
            !key.starts_with(cwd) || key.parent().is_some_and(|p| active.contains(p))
        });
    }

    /// Create a fuse link: write `fuse.link` under `dst` pointing to `target_dir`.
    pub async fn create_fuse_link(&self, target_dir: &Path, dst: &Path) -> Result<()> {
        let is_pack = target_dir.extension().and_then(|s| s.to_str()) == Some("pack");
        self.create_fuse_link_with_hint(target_dir, dst, false, None, is_pack)
            .await
    }

    /// Create a fuse link, optionally skipping the pre-write read on cold install
    /// and seeding the known `root_has_extra` bit.
    ///
    /// Single-ownership invariant: `fuse.link` never deletes non-`fuse.link` files
    /// inside `dst`, preserving user-created files and nested `node_modules/`.
    ///
    /// Note: does NOT bump global `generation` because `LinkState` unifies positive
    /// and negative entries under one lock — writes overwrite unconditionally while
    /// background loaders insert only if absent.
    pub(crate) async fn create_fuse_link_with_hint(
        &self,
        target_dir: &Path,
        dst: &Path,
        skip_existing_read: bool,
        root_has_extra: Option<bool>,
        is_pack: bool,
    ) -> Result<()> {
        let normalized_dst = normalize_with_cwd(dst);
        let fuse_link_path = normalized_dst.join("fuse.link");
        let link = Arc::new(FuseLink {
            target_dir: target_dir.to_path_buf(),
        });
        let link_content = format_fuse_link_content(target_dir, is_pack);

        let existing = if skip_existing_read {
            None
        } else {
            tokio_fs_ext::read(&fuse_link_path).await.ok()
        };
        if existing.as_deref() != Some(link_content.as_bytes()) {
            pack::opfs_io::write_with_parents(&fuse_link_path, link_content.as_bytes()).await?;
        }

        let cached = Arc::new(CachedFuseLink::new(link, is_pack, root_has_extra));
        let mut links = self.state.links.lock();
        // Adding a nested package link under an already-cached ancestor package marks
        // that ancestor as having extra OPFS entries so `DefiniteNotFound` stays sound.
        for ancestor_link in locate_fuse_link_files(&normalized_dst) {
            if ancestor_link != fuse_link_path
                && let Some(LinkState::Present(entry)) = links.get(&ancestor_link)
            {
                entry.mark_extra_change(ROOT_EXTRA_TRUE);
            }
        }
        links.insert(fuse_link_path, LinkState::Present(cached));
        Ok(())
    }

    /// Try to read a file through fuse-link indirection.
    pub async fn try_read(&self, path: &Path) -> Result<Option<Bytes>> {
        let prepared = normalize_with_cwd(path);
        match self.try_read_outcome_prepared(&prepared).await? {
            FuseOutcome::Hit(bytes) => Ok(Some(bytes)),
            FuseOutcome::DefiniteNotFound | FuseOutcome::NotManaged => Ok(None),
        }
    }

    /// Try to read a directory through fuse-link indirection.
    /// For virtual entries, use [`Self::try_metadata`] on the returned path.
    pub async fn try_read_dir(&self, path: &Path) -> Result<Option<Vec<DirEntry>>> {
        let prepared = normalize_with_cwd(path);
        match self.try_read_dir_outcome_prepared(&prepared).await? {
            FuseOutcome::Hit(entries) => Ok(Some(entries)),
            FuseOutcome::DefiniteNotFound | FuseOutcome::NotManaged => Ok(None),
        }
    }

    /// Try to get metadata through fuse-link indirection.
    pub async fn try_metadata(&self, path: &Path) -> Result<Option<Metadata>> {
        let prepared = normalize_with_cwd(path);
        match self.try_metadata_outcome_prepared(&prepared).await? {
            FuseOutcome::Hit(meta) => Ok(Some(meta)),
            FuseOutcome::DefiniteNotFound | FuseOutcome::NotManaged => Ok(None),
        }
    }

    /// Route descendants of workspace links through the same path for writes,
    /// directory creation and removal. Pack and legacy store entries stay read-only.
    pub(crate) async fn resolve_mutation_target(
        &self,
        prepared: &Path,
        cwd: &Path,
        store_root: &Path,
        kind: MutationKind,
    ) -> Result<MutationTarget> {
        if prepared.file_name().is_some_and(|name| name == "fuse.link") {
            return Ok(MutationTarget::Direct);
        }
        let target = self
            .resolve_mutation_target_inner(prepared, cwd, store_root, kind, 0)
            .await?;
        // A pre-existing local extra can still be visible through a workspace
        // alias when there is no corresponding file at the workspace target.
        if kind == MutationKind::Remove
            && let MutationTarget::Routed(path) = &target
            && matches!(tokio_fs_ext::metadata(path).await, Err(e) if e.kind() == ErrorKind::NotFound)
        {
            return Ok(MutationTarget::Direct);
        }
        Ok(target)
    }

    async fn resolve_mutation_target_inner(
        &self,
        prepared: &Path,
        cwd: &Path,
        store_root: &Path,
        kind: MutationKind,
        depth: usize,
    ) -> Result<MutationTarget> {
        let Some(resolved) = self.resolve(prepared).await? else {
            return Ok(MutationTarget::Direct);
        };

        let Some(rel_key) = normalize_rel_path(&resolved.relative) else {
            return Ok(MutationTarget::Direct);
        };
        // Creating or removing a mount acts on the mount point itself.
        // Never follow a recursive removal into the workspace root.
        if rel_key.is_empty() {
            if kind != MutationKind::Write {
                return Ok(MutationTarget::Direct);
            }
            return Err(Error::new(
                ErrorKind::IsADirectory,
                format!("is a directory: {}", prepared.display()),
            ));
        }

        if resolved.entry.is_pack {
            // Removing an overlay must remain possible without the archive.
            if kind == MutationKind::Remove {
                return Ok(MutationTarget::Direct);
            }
            let pack_path = &resolved.entry.link.target_dir;
            let index = self.pack_cache.get_or_load_index(pack_path).await?;
            // A virtual file cannot be used as a physical directory, even by
            // create_dir_all or when an overlay directory already exists.
            check_pack_parents(&index, &rel_key, prepared)?;
            if kind == MutationKind::Create && index.find_file(&rel_key).is_some() {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    format!("not a directory: {}", prepared.display()),
                ));
            }
            if kind == MutationKind::Create {
                return Ok(MutationTarget::Direct);
            }
            if index.has_dir(&rel_key) {
                return Err(Error::new(
                    ErrorKind::IsADirectory,
                    format!("is a directory: {}", prepared.display()),
                ));
            }
            if index.find_file(&rel_key).is_some() {
                return Err(Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "cannot overwrite immutable pack file: {}",
                        prepared.display()
                    ),
                ));
            }
            return Ok(MutationTarget::Direct);
        }

        if depth >= MAX_FUSE_LINK_DEPTH {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("fuse.link recursion limit exceeded: {}", prepared.display()),
            ));
        }

        let target_dir = crate::path_util::lexical_normalize(&resolved.entry.link.target_dir);
        let hop_target = target_dir.join(&rel_key);
        if self
            .is_workspace(&resolved.fuse_dir, &target_dir, cwd, store_root)
            .await?
        {
            return match Box::pin(self.resolve_mutation_target_inner(
                &hop_target,
                cwd,
                store_root,
                kind,
                depth + 1,
            ))
            .await?
            {
                MutationTarget::Direct => Ok(MutationTarget::Routed(hop_target)),
                MutationTarget::Routed(deeper) => Ok(MutationTarget::Routed(deeper)),
            };
        }

        if kind != MutationKind::Write {
            return Ok(MutationTarget::Direct);
        }

        // Non-workspace directory link (e.g. shared legacy store directory):
        // protect existing entries from silent shadowing or cross-project mutation,
        // while still allowing brand-new local extra files.
        match tokio_fs_ext::metadata(&hop_target).await {
            Ok(meta) if meta.is_dir() => Err(Error::new(
                ErrorKind::IsADirectory,
                format!("is a directory: {}", prepared.display()),
            )),
            Ok(_) => Err(Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "cannot overwrite read-only linked package file: {}",
                    prepared.display()
                ),
            )),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(MutationTarget::Direct),
            Err(e) => Err(e),
        }
    }

    async fn is_workspace(
        &self,
        dst: &Path,
        target: &Path,
        cwd: &Path,
        configured_store: &Path,
    ) -> Result<bool> {
        {
            let installs = self.installs.lock();
            if target.starts_with(absolutize(configured_store, cwd))
                || installs
                    .values()
                    .any(|paths| target.starts_with(&paths.store))
            {
                return Ok(false);
            }
            if installs
                .values()
                .any(|paths| paths.workspaces.get(dst).is_some_and(|path| path == target))
            {
                return Ok(true);
            }
        }
        // A legacy directory may be inside the *previous* cwd's relative
        // store even when both it and the alias are below today's cwd.
        if crate::mounts::in_relative_store(dst, target, configured_store) {
            return Ok(false);
        }
        if target.starts_with(cwd) && target != cwd {
            return Ok(true);
        }
        let Some((root, store)) =
            crate::mounts::workspace_owner(dst, target, configured_store).await?
        else {
            return Ok(false);
        };
        self.installs
            .lock()
            .entry(root)
            .or_insert_with(|| InstallPaths {
                store,
                workspaces: HashMap::new(),
            })
            .workspaces
            .insert(dst.to_owned(), target.to_owned());
        Ok(true)
    }

    /// A removed store must not hide local extras at the mount. Only a missing
    /// archive allows this fallback. Propagate corruption and other I/O errors.
    async fn index_for_read(&self, resolved: &Resolved) -> Result<Option<Arc<CompactPackIndex>>> {
        match self
            .pack_cache
            .get_or_load_index(&resolved.entry.link.target_dir)
            .await
        {
            Ok(index) => Ok(Some(index)),
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    && self
                        .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                        .await =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn try_read_outcome_prepared(
        &self,
        prepared: &Path,
    ) -> Result<FuseOutcome<Bytes>> {
        self.try_read_outcome_prepared_inner(prepared, 0).await
    }

    async fn try_read_outcome_prepared_inner(
        &self,
        prepared: &Path,
        depth: usize,
    ) -> Result<FuseOutcome<Bytes>> {
        let Some(resolved) = self.resolve(prepared).await? else {
            return Ok(FuseOutcome::NotManaged);
        };

        let Some(rel_key) = normalize_rel_path(&resolved.relative) else {
            return Ok(FuseOutcome::NotManaged);
        };
        if rel_key.is_empty() {
            return Err(Error::new(
                ErrorKind::IsADirectory,
                format!("is a directory: {}", prepared.display()),
            ));
        }

        if !resolved.entry.is_pack {
            if depth >= MAX_FUSE_LINK_DEPTH {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("fuse.link recursion limit exceeded: {}", prepared.display()),
                ));
            }
            let hop_target = resolved.entry.link.target_dir.join(&rel_key);
            let nested =
                Box::pin(self.try_read_outcome_prepared_inner(&hop_target, depth + 1)).await?;
            return match nested {
                FuseOutcome::Hit(bytes) => Ok(FuseOutcome::Hit(bytes)),
                FuseOutcome::DefiniteNotFound => {
                    if !self
                        .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                        .await
                    {
                        Ok(FuseOutcome::DefiniteNotFound)
                    } else {
                        Ok(FuseOutcome::NotManaged)
                    }
                }
                FuseOutcome::NotManaged => match tokio_fs_ext::read(&hop_target).await {
                    Ok(bytes) => Ok(FuseOutcome::Hit(Bytes::from(bytes))),
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        if !self
                            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                            .await
                        {
                            Ok(FuseOutcome::DefiniteNotFound)
                        } else {
                            Ok(FuseOutcome::NotManaged)
                        }
                    }
                    Err(e) => Err(e),
                },
            };
        }

        let pack_path = &resolved.entry.link.target_dir;
        let Some(index) = self.index_for_read(&resolved).await? else {
            return Ok(FuseOutcome::NotManaged);
        };
        if let Some(span) = index.find_file(&rel_key) {
            let bytes = self.pack_cache.read_entry(pack_path, span).await?;
            return Ok(FuseOutcome::Hit(bytes));
        }
        if index.has_dir(&rel_key) {
            return Err(Error::new(
                ErrorKind::IsADirectory,
                format!("is a directory: {}", prepared.display()),
            ));
        }
        check_pack_parents(&index, &rel_key, prepared)?;
        if !self
            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
            .await
        {
            return Ok(FuseOutcome::DefiniteNotFound);
        }
        Ok(FuseOutcome::NotManaged)
    }

    pub(crate) async fn try_read_dir_outcome_prepared(
        &self,
        prepared: &Path,
    ) -> Result<FuseOutcome<Vec<DirEntry>>> {
        self.try_read_dir_outcome_prepared_inner(prepared, 0).await
    }

    async fn try_read_dir_outcome_prepared_inner(
        &self,
        prepared: &Path,
        depth: usize,
    ) -> Result<FuseOutcome<Vec<DirEntry>>> {
        let Some(resolved) = self.resolve(prepared).await? else {
            return Ok(FuseOutcome::NotManaged);
        };

        let Some(rel_key) = normalize_rel_path(&resolved.relative) else {
            return Ok(FuseOutcome::NotManaged);
        };
        let target_entries: Vec<DirEntry> = if !resolved.entry.is_pack {
            if depth >= MAX_FUSE_LINK_DEPTH {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("fuse.link recursion limit exceeded: {}", prepared.display()),
                ));
            }
            let hop_dir = if rel_key.is_empty() {
                resolved.entry.link.target_dir.clone()
            } else {
                resolved.entry.link.target_dir.join(&rel_key)
            };
            let raw_entries =
                match Box::pin(self.try_read_dir_outcome_prepared_inner(&hop_dir, depth + 1))
                    .await?
                {
                    FuseOutcome::Hit(entries) => entries,
                    FuseOutcome::DefiniteNotFound => {
                        if !self
                            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                            .await
                        {
                            return Ok(FuseOutcome::DefiniteNotFound);
                        }
                        return Ok(FuseOutcome::NotManaged);
                    }
                    FuseOutcome::NotManaged => match read_dir_direct(&hop_dir).await {
                        Ok(entries) => entries,
                        Err(e) if e.kind() == ErrorKind::NotFound => {
                            if !self
                                .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                                .await
                            {
                                return Ok(FuseOutcome::DefiniteNotFound);
                            }
                            return Ok(FuseOutcome::NotManaged);
                        }
                        Err(e) => return Err(e),
                    },
                };
            raw_entries
                .into_iter()
                .filter_map(|e| {
                    let name = e.file_name();
                    let ft = e.file_type().ok()?;
                    // Remap entry paths back to the project's virtual location
                    // so callers never see target/store paths.
                    Some(DirEntry::new(prepared.join(&name), name, ft))
                })
                .collect()
        } else {
            let Some(index) = self.index_for_read(&resolved).await? else {
                let mut local = read_dir_direct(prepared).await?;
                if rel_key.is_empty() {
                    local.retain(|entry| entry.file_name() != "fuse.link");
                }
                return Ok(FuseOutcome::Hit(local));
            };

            if index.find_file(&rel_key).is_some() {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    format!("not a directory: {}", prepared.display()),
                ));
            }
            let Some(children) = index.dir_children(&rel_key) else {
                check_pack_parents(&index, &rel_key, prepared)?;
                if !self
                    .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                    .await
                {
                    return Ok(FuseOutcome::DefiniteNotFound);
                }
                return Ok(FuseOutcome::NotManaged);
            };
            children
                .into_iter()
                .map(|(name, is_dir)| {
                    let ft = if is_dir {
                        FileType::Directory
                    } else {
                        FileType::File
                    };
                    DirEntry::new(prepared.join(name), OsString::from(name), ft)
                })
                .collect()
        };

        if !self
            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
            .await
        {
            return Ok(FuseOutcome::Hit(target_entries));
        }

        let before = resolved.entry.root_has_extra.load(Ordering::Acquire);
        match read_dir_direct(prepared).await {
            Ok(original) => {
                let has_extra_files = original
                    .iter()
                    .any(|e| e.file_name().to_string_lossy() != "fuse.link");

                if !has_extra_files {
                    if resolved.relative.as_os_str().is_empty() {
                        resolved.entry.publish_extra_probe(before, false);
                    }
                    return Ok(FuseOutcome::Hit(target_entries));
                }

                let target_names: HashSet<_> =
                    target_entries.iter().map(|e| e.file_name()).collect();
                let mut combined: Vec<_> = original
                    .into_iter()
                    .filter(|e| {
                        e.file_name().to_string_lossy() != "fuse.link"
                            && !target_names.contains(&e.file_name())
                    })
                    .collect();
                combined.extend(target_entries);
                Ok(FuseOutcome::Hit(combined))
            }
            Err(_) => Ok(FuseOutcome::Hit(target_entries)),
        }
    }

    pub(crate) async fn try_metadata_outcome_prepared(
        &self,
        prepared: &Path,
    ) -> Result<FuseOutcome<Metadata>> {
        self.try_metadata_outcome_prepared_inner(prepared, 0).await
    }

    async fn try_metadata_outcome_prepared_inner(
        &self,
        prepared: &Path,
        depth: usize,
    ) -> Result<FuseOutcome<Metadata>> {
        let Some(resolved) = self.resolve(prepared).await? else {
            return Ok(FuseOutcome::NotManaged);
        };

        let Some(rel_key) = normalize_rel_path(&resolved.relative) else {
            return Ok(FuseOutcome::NotManaged);
        };
        if !resolved.entry.is_pack {
            if depth >= MAX_FUSE_LINK_DEPTH {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("fuse.link recursion limit exceeded: {}", prepared.display()),
                ));
            }
            let hop_target = if rel_key.is_empty() {
                resolved.entry.link.target_dir.clone()
            } else {
                resolved.entry.link.target_dir.join(&rel_key)
            };
            if !rel_key.is_empty() {
                match Box::pin(self.try_metadata_outcome_prepared_inner(&hop_target, depth + 1))
                    .await?
                {
                    FuseOutcome::Hit(meta) => return Ok(FuseOutcome::Hit(meta)),
                    FuseOutcome::DefiniteNotFound => {
                        return if self
                            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                            .await
                        {
                            Ok(FuseOutcome::NotManaged)
                        } else {
                            Ok(FuseOutcome::DefiniteNotFound)
                        };
                    }
                    FuseOutcome::NotManaged => {}
                }
            }
            return match tokio_fs_ext::metadata(&hop_target).await {
                Ok(meta) => Ok(FuseOutcome::Hit(meta)),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if rel_key.is_empty()
                        || self
                            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
                            .await
                    {
                        Ok(FuseOutcome::NotManaged)
                    } else {
                        Ok(FuseOutcome::DefiniteNotFound)
                    }
                }
                Err(e) => Err(e),
            };
        }

        if rel_key.is_empty() {
            return Ok(FuseOutcome::Hit(Metadata::new(
                FileType::Directory,
                0,
                None,
            )));
        }

        let Some(index) = self.index_for_read(&resolved).await? else {
            return Ok(FuseOutcome::NotManaged);
        };
        if index.has_dir(&rel_key) {
            return Ok(FuseOutcome::Hit(Metadata::new(
                FileType::Directory,
                0,
                None,
            )));
        }
        if let Some(span) = index.find_file(&rel_key) {
            return Ok(FuseOutcome::Hit(Metadata::new(
                FileType::File,
                span.len as u64,
                None,
            )));
        }
        check_pack_parents(&index, &rel_key, prepared)?;
        if !self
            .ensure_root_has_extra(&resolved.fuse_dir, &resolved.entry)
            .await
        {
            return Ok(FuseOutcome::DefiniteNotFound);
        }
        Ok(FuseOutcome::NotManaged)
    }

    /// Pre-populate the link cache for a known fuse link (normalized absolute key).
    pub fn warm_link_cache(&self, dst: &Path, target_dir: &Path) {
        let is_pack = target_dir.extension().and_then(|s| s.to_str()) == Some("pack");
        self.warm_link_cache_with_extra(dst, target_dir, None, is_pack);
    }

    pub(crate) fn warm_link_cache_with_extra(
        &self,
        dst: &Path,
        target_dir: &Path,
        root_has_extra: Option<bool>,
        is_pack: bool,
    ) {
        let normalized_dst = normalize_with_cwd(dst);
        let Some(fuse_link_path) = locate_fuse_link_file(&normalized_dst) else {
            return;
        };
        let cached = Arc::new(CachedFuseLink::new(
            Arc::new(FuseLink {
                target_dir: target_dir.to_path_buf(),
            }),
            is_pack,
            root_has_extra,
        ));
        self.state
            .links
            .lock()
            .insert(fuse_link_path, LinkState::Present(cached));
    }

    /// Invalidate fuse-link and pack caches affected by a mutation at `normalized_path`.
    pub(crate) fn invalidate_path(
        &self,
        normalized_path: &Path,
        store_root: &Path,
        kind: MutationKind,
    ) {
        let is_fuse_link_file = normalized_path
            .file_name()
            .is_some_and(|name| name == "fuse.link");
        // A relative store resolves at installation time. Once cwd moves, an
        // absolute deletion must still evict pack data under the previous root.
        let touches_store = normalized_path.starts_with(store_root)
            || store_root.starts_with(normalized_path)
            || self.installs.lock().values().any(|paths| {
                normalized_path.starts_with(&paths.store)
                    || paths.store.starts_with(normalized_path)
            })
            || self
                .pack_cache
                .tracks_path(normalized_path, kind == MutationKind::Remove);
        let mut bumped_generation = false;
        if kind == MutationKind::Remove || is_fuse_link_file {
            // Bump generation BEFORE locking caches to prevent stale loader writes.
            self.state.generation.fetch_add(1, Ordering::Release);
            bumped_generation = true;
        }

        if touches_store {
            self.pack_cache.evict_prefix(normalized_path);
        }

        let mut invalidated_link = false;
        {
            let mut links = self.state.links.lock();
            links.retain(|fuse_link_path, state| {
                let Some(fuse_dir) = fuse_link_path.parent() else {
                    return true;
                };
                if fuse_link_path == normalized_path || fuse_dir.starts_with(normalized_path) {
                    invalidated_link = true;
                    return false;
                }
                match state {
                    LinkState::Present(entry) => {
                        if normalized_path.starts_with(fuse_dir) {
                            entry.mark_extra_change(ROOT_EXTRA_TRUE);
                        }
                        true
                    }
                    LinkState::Absent => match kind {
                        // Deleting a file/dir cannot cause a previously absent fuse.link to appear.
                        MutationKind::Remove => true,
                        MutationKind::Write | MutationKind::Create => {
                            let keep = !fuse_link_path.starts_with(normalized_path);
                            if !keep {
                                invalidated_link = true;
                            }
                            keep
                        }
                    },
                }
            });
            if invalidated_link && !bumped_generation {
                // Bump while holding `links` so any in-flight `read_fuse_link` that
                // acquires `links` afterwards observes the newer generation.
                self.state.generation.fetch_add(1, Ordering::Release);
            }
        }

        // Only flush global OPFS handle caches when a removal actually touched
        // store artifacts or a fuse.link / managed package directory; deleting
        // unrelated build outputs (e.g. `dist/chunk.js`) preserves warm handles.
        if kind == MutationKind::Remove && !touches_store && (invalidated_link || is_fuse_link_file)
        {
            pack::opfs_io::bump_opfs_handle_epoch();
        }
    }

    /// Clear the fuse-link and pack caches (bumps generation and OPFS handle epoch).
    pub fn clear(&self) {
        self.state.generation.fetch_add(1, Ordering::Release);
        self.state.links.lock().clear();
        let instance_id = self.state.instance_id;
        LINK_IN_FLIGHT.with(|m| m.borrow_mut().retain(|(id, _), _| *id != instance_id));
        self.pack_cache.clear();
    }

    // ── private ──────────────────────────────────────────────────────

    async fn ensure_root_has_extra(&self, fuse_dir: &Path, entry: &CachedFuseLink) -> bool {
        match entry.root_has_extra.load(Ordering::Acquire) & ROOT_EXTRA_MASK {
            ROOT_EXTRA_FALSE => return false,
            ROOT_EXTRA_TRUE => return true,
            _ => {}
        }

        let _guard = entry.extra_probe_lock.lock().await;
        let before = entry.root_has_extra.load(Ordering::Acquire);
        match before & ROOT_EXTRA_MASK {
            ROOT_EXTRA_FALSE => return false,
            ROOT_EXTRA_TRUE => return true,
            _ => {}
        }

        #[cfg(test)]
        self.extra_probe_count.fetch_add(1, Ordering::Relaxed);

        let has_extra = match read_dir_direct(fuse_dir).await {
            Ok(entries) => entries
                .iter()
                .any(|e| e.file_name().to_string_lossy() != "fuse.link"),
            // A transient enumeration error does not prove the directory is empty.
            Err(_) => return true,
        };
        entry.publish_extra_probe(before, has_extra)
    }

    async fn resolve(&self, path: &Path) -> Result<Option<Resolved>> {
        for fuse_link_path in locate_fuse_link_files(path) {
            let Some(entry) = self.read_fuse_link(&fuse_link_path).await? else {
                continue;
            };

            let fuse_dir = fuse_link_path
                .parent()
                .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "invalid fuse.link path"))?
                .to_path_buf();

            let relative = path
                .strip_prefix(&fuse_dir)
                .map_err(|_| Error::new(ErrorKind::InvalidInput, "path not under fuse.link dir"))?
                .to_path_buf();

            return Ok(Some(Resolved {
                entry,
                fuse_dir,
                relative,
            }));
        }

        Ok(None)
    }

    async fn read_fuse_link(&self, fuse_link_path: &Path) -> Result<Option<Arc<CachedFuseLink>>> {
        {
            let mut links = self.state.links.lock();
            if let Some(state) = links.get(fuse_link_path) {
                return Ok(match state {
                    LinkState::Present(entry) => Some(Arc::clone(entry)),
                    LinkState::Absent => None,
                });
            }
        }

        let start_gen = self.state.generation.load(Ordering::Acquire);
        let instance_id = self.state.instance_id;
        let flight_key = (instance_id, fuse_link_path.to_path_buf());
        let shared = LINK_IN_FLIGHT.with(|map| {
            let mut m = map.borrow_mut();
            if let Some((flight_gen, existing)) = m.get(&flight_key)
                && *flight_gen == start_gen
                && let Some(shared) = existing.upgrade()
            {
                return shared;
            }

            let state_arc = Arc::clone(&self.state);
            let key = fuse_link_path.to_path_buf();
            let guard_key = flight_key.clone();
            let fut: LocalBoxFuture<'static, SharedLinkResult> = async move {
                struct LinkFlightGuard {
                    key: LinkFlightKey,
                    start_gen: u64,
                }
                impl Drop for LinkFlightGuard {
                    fn drop(&mut self) {
                        LINK_IN_FLIGHT.with(|flight| {
                            let mut fm = flight.borrow_mut();
                            if let Some((g, _)) = fm.get(&self.key)
                                && *g == self.start_gen
                            {
                                fm.remove(&self.key);
                            }
                        });
                    }
                }
                let _flight_guard = LinkFlightGuard {
                    key: guard_key,
                    start_gen,
                };

                #[cfg(test)]
                state_arc.link_disk_reads.fetch_add(1, Ordering::Relaxed);

                let resolved = match tokio_fs_ext::read_to_string(&key).await {
                    Ok(content) => parse_fuse_link_with_kind(&content).map(|(link, is_pack)| {
                        Arc::new(CachedFuseLink::new(Arc::new(link), is_pack, None))
                    }),
                    Err(e) => {
                        if e.kind() == ErrorKind::NotFound {
                            let mut links = state_arc.links.lock();
                            if state_arc.generation.load(Ordering::Acquire) == start_gen
                                && links.get(&key).is_none()
                            {
                                links.insert(key.clone(), LinkState::Absent);
                            }
                        }
                        None
                    }
                };

                let mut winning = resolved;
                if let Some(ref entry) = winning {
                    let mut links = state_arc.links.lock();
                    if state_arc.generation.load(Ordering::Acquire) == start_gen {
                        match links.get(&key) {
                            Some(LinkState::Present(existing)) => {
                                winning = Some(Arc::clone(existing));
                            }
                            Some(LinkState::Absent) | None => {
                                links.insert(key.clone(), LinkState::Present(Arc::clone(entry)));
                            }
                        }
                    }
                }

                winning
            }
            .boxed_local();

            let shared = fut.shared();
            // Only waiters own the future. Dropping the last one runs LinkFlightGuard
            // outside the map borrow, even if a later clear or insert replaces this entry.
            let weak = shared.downgrade().expect("new link lookup is not polled");
            m.insert(flight_key, (start_gen, weak));
            shared
        });

        Ok(shared.await)
    }
}

struct Resolved {
    entry: Arc<CachedFuseLink>,
    fuse_dir: PathBuf,
    relative: PathBuf,
}

fn normalize_with_cwd(path: &Path) -> PathBuf {
    if path.has_root() {
        crate::path_util::lexical_normalize(path)
    } else if let Ok(cwd) = tokio_fs_ext::current_dir() {
        absolutize(path, &cwd)
    } else {
        crate::path_util::lexical_normalize(path)
    }
}

fn locate_fuse_link_file(path: &Path) -> Option<PathBuf> {
    locate_fuse_link_files(path).into_iter().next()
}

fn locate_fuse_link_files(path: &Path) -> Vec<PathBuf> {
    use std::ffi::OsStr;
    use std::path::Component;

    let node_modules = OsStr::new("node_modules");

    if !path
        .components()
        .any(|c| matches!(c, Component::Normal(name) if name == node_modules))
    {
        return Vec::new();
    }

    let components: Vec<Component<'_>> = path.components().collect();
    let mut candidates = Vec::new();

    for (idx, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            continue;
        };
        if *name != node_modules {
            continue;
        }

        let Some(Component::Normal(pkg)) = components.get(idx + 1) else {
            continue;
        };

        let pkg_str = pkg.to_string_lossy();
        let package_end = if pkg_str.starts_with('@') {
            if matches!(components.get(idx + 2), Some(Component::Normal(_))) {
                idx + 2
            } else {
                continue;
            }
        } else if pkg_str != "fuse.link" {
            idx + 1
        } else {
            continue;
        };

        let mut candidate = PathBuf::new();
        for component in &components[..=package_end] {
            candidate.push(component.as_os_str());
        }
        candidate.push("fuse.link");
        candidates.push(candidate);
    }

    candidates.reverse();
    candidates
}

async fn read_dir_direct(path: &Path) -> Result<Vec<DirEntry>> {
    tokio_fs_ext::read_dir(path).await?.collect()
}

// ── tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_dedicated_worker);
    use super::*;
    use wasm_bindgen_test::*;

    #[wasm_bindgen_test]
    fn test_fuse_link_parse_and_roundtrip() {
        assert_eq!(
            FuseLink::parse("/stores/lodash/-/lodash-4.17.21")
                .unwrap()
                .target_dir,
            PathBuf::from("/stores/lodash/-/lodash-4.17.21")
        );
        assert_eq!(
            FuseLink::parse("/stores/lodash/-/lodash-4.17.21.tgz|package")
                .unwrap()
                .target_dir,
            PathBuf::from("/stores/lodash/-/lodash-4.17.21.tgz")
        );
        let (dir_link, is_pack) =
            parse_fuse_link_with_kind("/proj/packages/foo.pack|dir\n").unwrap();
        assert_eq!(
            dir_link.target_dir,
            PathBuf::from("/proj/packages/foo.pack")
        );
        assert!(!is_pack);
        let (pack_link, is_pack) =
            parse_fuse_link_with_kind("/stores/foo/-/foo-1.0.0.pack\n").unwrap();
        assert_eq!(
            pack_link.target_dir,
            PathBuf::from("/stores/foo/-/foo-1.0.0.pack")
        );
        assert!(is_pack);
        assert!(FuseLink::parse("  \n").is_none());
        let link = FuseLink {
            target_dir: PathBuf::from("/stores/foo/-/foo-1.0.0"),
        };
        assert_eq!(
            FuseLink::parse(&link.to_content()).unwrap().target_dir,
            link.target_dir
        );
        assert!(!FuseLink::parse_with_kind(&link.to_content()).unwrap().1);

        let dot_pack_dir = FuseLink {
            target_dir: PathBuf::from("/proj/packages/demo.pack"),
        };
        let (parsed_dir, is_pack) =
            FuseLink::parse_with_kind(&dot_pack_dir.to_dir_content()).unwrap();
        assert_eq!(parsed_dir.target_dir, dot_pack_dir.target_dir);
        assert!(!is_pack);
        let (parsed_pack, is_pack) =
            FuseLink::parse_with_kind(&dot_pack_dir.to_pack_content()).unwrap();
        assert_eq!(parsed_pack.target_dir, dot_pack_dir.target_dir);
        assert!(is_pack);
        let (archive, _) = FuseLink::parse_with_kind("/stores/demo.bin|pack\n").unwrap();
        let encoded = archive.to_pack_content();
        assert_eq!(encoded, "/stores/demo.bin|pack\n");
        assert!(FuseLink::parse_with_kind(&encoded).unwrap().1);
        assert_eq!(
            dot_pack_dir.to_pack_content(),
            format!("{}\n", dot_pack_dir.target_dir.display())
        );
    }

    #[wasm_bindgen_test]
    fn test_locate_fuse_link_variants() {
        assert_eq!(
            locate_fuse_link_file(Path::new("./node_modules/c/index.js")),
            Some(PathBuf::from("./node_modules/c/fuse.link"))
        );
        assert_eq!(
            locate_fuse_link_file(Path::new("./node_modules/@a/b/package.json")),
            Some(PathBuf::from("./node_modules/@a/b/fuse.link"))
        );
        assert_eq!(
            locate_fuse_link_file(Path::new("./node_modules/a/node_modules/b/lib/index.js")),
            Some(PathBuf::from("./node_modules/a/node_modules/b/fuse.link"))
        );
        assert_eq!(
            locate_fuse_link_files(Path::new(
                "./node_modules/ad-runtime/dist/esm/node_modules/tslib/tslib.es6.js"
            )),
            vec![
                PathBuf::from("./node_modules/ad-runtime/dist/esm/node_modules/tslib/fuse.link"),
                PathBuf::from("./node_modules/ad-runtime/fuse.link"),
            ]
        );
        assert_eq!(locate_fuse_link_file(Path::new("/src/App.tsx")), None);
    }

    #[wasm_bindgen_test]
    async fn test_single_ownership_preserves_extra_files_and_nested() {
        use crate::archive::{PackFile, gzip};

        let base = Path::new("/test_single_ownership_fuse");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let pack_path = base.join("stores/pkg-a/-/pkg-a-2.0.0-abc.pack");
        let pkg_a_dst = base.join("node_modules/pkg-a");
        let nested_link = pkg_a_dst.join("node_modules/pkg-b/fuse.link");

        let tgz = gzip(&[
            PackFile::new("package/package.json", br#"{"name":"pkg-a"}"#.to_vec()),
            PackFile::new("package/index.js", b"NEW_PACK_V2".to_vec()),
        ])
        .unwrap();
        pack::stream_tgz_to_pack(&tgz, &pack_path, "fp-a2")
            .await
            .unwrap();

        // Seed existing non-fuse.link files (e.g. user-note / preserved local files)
        // and a nested child package's fuse.link.
        tokio_fs_ext::create_dir_all(&pkg_a_dst.join("old-sub"))
            .await
            .unwrap();
        tokio_fs_ext::write(&pkg_a_dst.join("extra-local.txt"), b"KEEP_EXTRA")
            .await
            .unwrap();
        tokio_fs_ext::write(&pkg_a_dst.join("old-sub/legacy.js"), b"KEEP_SUB")
            .await
            .unwrap();
        tokio_fs_ext::create_dir_all(nested_link.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&nested_link, b"/stores/pkg-b/-/pkg-b-1.0.0.pack\n")
            .await
            .unwrap();

        let fs = FuseFs::new(100);
        fs.create_fuse_link_with_hint(&pack_path, &pkg_a_dst, false, None, true)
            .await
            .unwrap();

        // Single-ownership invariant: fuse.link never deletes non-fuse.link entries.
        assert_eq!(
            tokio_fs_ext::read(&pkg_a_dst.join("extra-local.txt"))
                .await
                .unwrap(),
            b"KEEP_EXTRA"
        );
        assert_eq!(
            tokio_fs_ext::read(&pkg_a_dst.join("old-sub/legacy.js"))
                .await
                .unwrap(),
            b"KEEP_SUB"
        );
        assert!(tokio_fs_ext::metadata(&nested_link).await.is_ok());
        // Pack entry wins for managed paths.
        assert_eq!(
            fs.try_read(&pkg_a_dst.join("index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NEW_PACK_V2"
        );

        fs.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    fn cached_target(fs: &FuseFs, path: &Path) -> Option<PathBuf> {
        let key = normalize_with_cwd(path);
        match fs.state.links.lock().get(&key)? {
            LinkState::Present(entry) => Some(entry.link.target_dir.clone()),
            LinkState::Absent => None,
        }
    }

    #[wasm_bindgen_test]
    async fn test_create_warm_and_invalidate_mutation_kinds() {
        use crate::archive::{PackFile, gzip};

        let base = Path::new("/test_fuse_pack_invalidate");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let pack_path = store_root.join("pkg/-/pkg-1.0.0-abc.pack");
        let pkg_dst = base.join("node_modules/pkg");

        let tgz = gzip(&[PackFile::new(
            "package/package.json",
            br#"{"name":"pkg"}"#.to_vec(),
        )])
        .unwrap();
        pack::stream_tgz_to_pack(&tgz, &pack_path, "fp-pkg")
            .await
            .unwrap();

        let fs = FuseFs::new(100);
        fs.create_fuse_link_with_hint(&pack_path, &pkg_dst, true, Some(false), true)
            .await
            .unwrap();
        assert!(
            fs.try_read(&pkg_dst.join("package.json"))
                .await
                .unwrap()
                .is_some()
        );
        assert!(fs.pack_cache.has_cached_index(&pack_path));

        // Write mutation MUST NOT bump global OPFS handle epoch.
        let epoch_before_write = pack::opfs_io::current_opfs_handle_epoch();
        let patch_path = pkg_dst.join("patch.js");
        tokio_fs_ext::write(&patch_path, b"patched").await.unwrap();
        fs.invalidate_path(&patch_path, &store_root, MutationKind::Write);
        assert_eq!(
            pack::opfs_io::current_opfs_handle_epoch(),
            epoch_before_write
        );
        assert!(matches!(
            fs.try_metadata_outcome_prepared(&patch_path).await.unwrap(),
            FuseOutcome::NotManaged
        ));

        // Unrelated Remove (e.g. deleting dist/chunk.js) MUST NOT bump global handle epoch
        // or drop cached Absent link entries.
        let absent_pkg = base.join("node_modules/absent-pkg/index.js");
        assert!(fs.try_read(&absent_pkg).await.unwrap().is_none());
        let absent_reads_before = fs.state.link_disk_reads.load(Ordering::Relaxed);
        let epoch_before_unrelated_rm = pack::opfs_io::current_opfs_handle_epoch();
        fs.invalidate_path(
            &base.join("dist/chunk.js"),
            &store_root,
            MutationKind::Remove,
        );
        assert_eq!(
            pack::opfs_io::current_opfs_handle_epoch(),
            epoch_before_unrelated_rm,
            "unrelated Remove must not flush OPFS handle epoch"
        );
        assert!(fs.try_read(&absent_pkg).await.unwrap().is_none());
        assert_eq!(
            fs.state.link_disk_reads.load(Ordering::Relaxed),
            absent_reads_before,
            "unrelated Remove must preserve Absent fuse.link cache"
        );

        // Creating a nested link under a cached parent with root_has_extra=false must
        // mark the parent as having extra entries.
        let nested_dst = pkg_dst.join("node_modules/nested-child");
        fs.create_fuse_link_with_hint(&pack_path, &nested_dst, true, Some(false), true)
            .await
            .unwrap();
        let parent_link = pkg_dst.join("fuse.link");
        {
            let mut links = fs.state.links.lock();
            let Some(LinkState::Present(entry)) = links.get(&parent_link) else {
                panic!("parent link missing from cache");
            };
            assert_eq!(
                entry.root_has_extra.load(Ordering::Acquire) & ROOT_EXTRA_MASK,
                ROOT_EXTRA_TRUE,
                "nested create_fuse_link_with_hint must mark cached ancestor root_has_extra"
            );
        }

        // Direct fuse.link file mutation MUST drop the cached link.
        let link_file = pkg_dst.join("fuse.link");
        fs.invalidate_path(&link_file, &store_root, MutationKind::Remove);
        assert_eq!(cached_target(&fs, &link_file), None);

        // Remove on ancestor of store_root MUST prefix-evict pack_cache.
        assert!(fs.pack_cache.has_cached_index(&pack_path));
        fs.invalidate_path(base, &store_root, MutationKind::Remove);
        assert!(!fs.pack_cache.has_cached_index(&pack_path));
        assert!(
            pack::opfs_io::current_opfs_handle_epoch() > epoch_before_write,
            "Remove affecting store/links must bump global OPFS handle epoch"
        );

        fs.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    fn test_stale_extra_probes_cannot_hide_new_files() {
        let link = Arc::new(FuseLink {
            target_dir: PathBuf::from("/stores/test.pack"),
        });
        for hint in [None, Some(true)] {
            let entry = CachedFuseLink::new(Arc::clone(&link), true, hint);
            let snapshot = entry.root_has_extra.load(Ordering::Acquire);
            entry.mark_extra_change(ROOT_EXTRA_TRUE);
            assert!(entry.publish_extra_probe(snapshot, false));
            let current = entry.root_has_extra.load(Ordering::Acquire);
            assert_eq!(current & ROOT_EXTRA_MASK, ROOT_EXTRA_TRUE);
            assert!(!entry.publish_extra_probe(current, false));
        }
    }

    #[wasm_bindgen_test]
    async fn test_fuse_link_and_extra_probe_single_flight() {
        use crate::archive::{PackFile, gzip};

        let base = Path::new("/test_fuse_pack_sf");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let pack_path = base.join("stores/sf/-/sf-1.0.0-abc.pack");
        let pkg_dst = base.join("node_modules/sf");

        let mut files = vec![PackFile::new(
            "package/package.json",
            br#"{"name":"sf"}"#.to_vec(),
        )];
        for i in 0..16 {
            files.push(PackFile::new(
                format!("package/sub_{i}/index.js"),
                format!("export const n = {i};").into_bytes(),
            ));
        }
        let tgz = gzip(&files).unwrap();
        pack::stream_tgz_to_pack(&tgz, &pack_path, "fp-sf")
            .await
            .unwrap();

        tokio_fs_ext::create_dir_all(&pkg_dst).await.unwrap();
        tokio_fs_ext::write(
            &pkg_dst.join("fuse.link"),
            format!("{}\n", pack_path.display()),
        )
        .await
        .unwrap();

        let fs = FuseFs::new(100);
        let results = futures::future::try_join_all((0..16).map(|i| {
            let dir = pkg_dst.join(format!("sub_{i}"));
            let fs = &fs;
            async move { fs.try_read_dir(&dir).await }
        }))
        .await
        .unwrap();

        assert_eq!(results.len(), 16);
        assert!(
            results
                .iter()
                .all(|r| r.as_ref().is_some_and(|v| v.len() == 1))
        );
        assert_eq!(fs.state.link_disk_reads.load(Ordering::Relaxed), 1);
        assert_eq!(fs.extra_probe_count.load(Ordering::Relaxed), 1);

        // Verify error kinds: IsADirectory for read(dir), NotADirectory for read_dir(file).
        let dir_err = fs.try_read(&pkg_dst.join("sub_0")).await.unwrap_err();
        assert_eq!(dir_err.kind(), ErrorKind::IsADirectory);
        let file_err = fs
            .try_read_dir(&pkg_dst.join("package.json"))
            .await
            .unwrap_err();
        assert_eq!(file_err.kind(), ErrorKind::NotADirectory);

        fs.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_cancel_pending_link_read() {
        let project = crate::OpfsProject::default();
        let base = Path::new("/test_cancel_pending_link_read");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let src = base.join("packages/demo");
        let dst = base.join("node_modules/demo");
        let link = dst.join("fuse.link");
        let file = dst.join("index.js");
        project.create_dir_all(&src).await.unwrap();
        project.write(src.join("index.js"), b"ok").await.unwrap();
        project
            .fuse_fs()
            .create_fuse_link(&src, &dst)
            .await
            .unwrap();
        let fs = project.fuse_fs();
        fs.clear();
        let key = (fs.state.instance_id, link.clone());
        let mut a = Box::pin(project.read(&file));
        let mut b = Box::pin(project.read(&file));
        assert!(futures::poll!(&mut a).is_pending());
        assert!(futures::poll!(&mut b).is_pending());
        drop(a);
        assert!(LINK_IN_FLIGHT.with(|m| m.borrow().contains_key(&key)));
        drop(b);
        assert!(!LINK_IN_FLIGHT.with(|m| m.borrow().contains_key(&key)));
        fs.clear();

        // A cancelled older generation must not remove a replacement in progress.
        let mut old = Box::pin(project.read(&file));
        assert!(futures::poll!(&mut old).is_pending());
        project.invalidate_path(&link, MutationKind::Write);
        let mut new = Box::pin(project.read(&file));
        assert!(futures::poll!(&mut new).is_pending());
        drop(old);
        assert!(LINK_IN_FLIGHT.with(|m| m.borrow().contains_key(&key)));
        assert_eq!(new.await.unwrap().as_ref(), b"ok");
        assert!(!LINK_IN_FLIGHT.with(|m| m.borrow().contains_key(&key)));
        project.remove_dir_all(base).await.unwrap();
    }

    #[wasm_bindgen_test]
    async fn test_read_fuse_link_interleaving_does_not_leak_in_flight_on_rewrite() {
        use crate::config::Config;
        use crate::project::OpfsProject;
        use std::task::Poll;

        let base = Path::new("/test_fuse_link_flight_leak");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let cwd = base.join("proj");
        let old_dir = cwd.join("packages/old");
        let new_dir = cwd.join("packages/new");
        let demo_dir = cwd.join("node_modules/demo");
        let link_path = demo_dir.join("fuse.link");

        tokio_fs_ext::create_dir_all(&old_dir).await.unwrap();
        tokio_fs_ext::create_dir_all(&new_dir).await.unwrap();
        tokio_fs_ext::create_dir_all(&demo_dir).await.unwrap();
        tokio_fs_ext::write(old_dir.join("index.js"), b"old")
            .await
            .unwrap();
        tokio_fs_ext::write(new_dir.join("index.js"), b"new")
            .await
            .unwrap();
        tokio_fs_ext::write(&link_path, format!("{}|dir\n", old_dir.display()))
            .await
            .unwrap();

        let project = OpfsProject::new(Config {
            store_root: base.join("stores"),
            ..Config::default()
        });
        let prev_cwd = project.cwd();
        project.set_cwd(&cwd);

        // 1. Start reading while link cache is cold, poll once to enter LINK_IN_FLIGHT.
        let mut read_fut = Box::pin(project.read("node_modules/demo/index.js"));
        assert!(matches!(futures::poll!(read_fut.as_mut()), Poll::Pending));

        // 2. Warm the link cache for the same target at the same generation, then finish read.
        project.fuse_fs().warm_link_cache(&demo_dir, &old_dir);
        let first = read_fut.await.unwrap();
        assert_eq!(&first[..], b"old");

        // 3. Rewrite fuse.link to point at `new_dir`. Next read must immediately observe `new`
        // without needing a manual `clear()`.
        project
            .write(
                "node_modules/demo/fuse.link",
                format!("{}|dir\n", new_dir.display()),
            )
            .await
            .unwrap();
        let second = project.read("node_modules/demo/index.js").await.unwrap();
        assert_eq!(&second[..], b"new");

        // 4. Verify an in-flight probe racing with a fuse.link write invalidation
        // cannot populate stale cache state, and concurrent read + write converges.
        project.fuse_fs().clear();
        let mut racing_fut = Box::pin(project.read("node_modules/demo/index.js"));
        assert!(matches!(futures::poll!(racing_fut.as_mut()), Poll::Pending));
        project.invalidate_path("node_modules/demo/fuse.link", MutationKind::Write);
        let _ = racing_fut.await;
        assert_eq!(
            cached_target(project.fuse_fs(), &link_path),
            None,
            "stale in-flight fuse.link probe must not repopulate cache after generation bump"
        );

        let (_r, w) = futures::future::join(
            project.read("node_modules/demo/index.js"),
            project.write(
                "node_modules/demo/fuse.link",
                format!("{}|dir\n", old_dir.display()),
            ),
        )
        .await;
        w.unwrap();
        let after_race = project.read("node_modules/demo/index.js").await.unwrap();
        assert_eq!(&after_race[..], b"old");

        // 5. Clearing a second independent FuseFs instance must NOT clear or interfere
        // with the first instance's in-flight probes.
        let other = FuseFs::new(100);
        project.fuse_fs().clear();
        let mut isolated_fut = Box::pin(project.read("node_modules/demo/index.js"));
        assert!(matches!(
            futures::poll!(isolated_fut.as_mut()),
            Poll::Pending
        ));
        other.clear();
        LINK_IN_FLIGHT.with(|m| {
            let map = m.borrow();
            assert!(
                map.contains_key(&(project.fuse_fs().state.instance_id, link_path.clone())),
                "other FuseFs::clear must not remove this instance's LINK_IN_FLIGHT entry"
            );
        });
        assert_eq!(&isolated_fut.await.unwrap()[..], b"old");

        project.set_cwd(&prev_cwd);
        project.fuse_fs().clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn republish_after_another_worker_unlinks_cached_parent_directories() {
        use wasm_bindgen_futures::JsFuture;

        let cwd = Path::new("/test-cross-worker-republish");
        let nm = cwd.join("node_modules");
        let dst = nm.join("pkg");
        let file = dst.join("fuse.link");
        let target = cwd.join("one.pack");
        let fs = FuseFs::new(8);
        let _ = tokio_fs_ext::remove_dir_all(cwd).await;
        fs.create_fuse_link(&target, &dst).await.unwrap();
        // Direct browser calls leave tokio-fs-ext's cached handles intact,
        // exactly as when a second worker retires the last package.
        for cold in [true, false] {
            for path in [&file, &dst, &nm] {
                let dir = pack::opfs_io::open_dir_handle(path.parent().unwrap(), false, false)
                    .await
                    .unwrap();
                JsFuture::from(dir.remove_entry(path.file_name().unwrap().to_str().unwrap()))
                    .await
                    .unwrap();
            }
            fs.create_fuse_link_with_hint(&target, &dst, cold, None, true)
                .await
                .unwrap();
            assert_eq!(
                tokio_fs_ext::read_to_string(&file).await.unwrap(),
                format!("{}\n", target.display())
            );
        }
        let _ = tokio_fs_ext::remove_dir_all(cwd).await;
    }
}
