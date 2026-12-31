//! Package install orchestration.
//!
//! Uses `tokio::sync::Semaphore` for concurrency limits and a custom iterative
//! `ByteBudgetSemaphore` (zero `mem::forget` Arc leak, zero recursive WASM drop
//! stack overflow) to soft-bound in-flight downloaded `.tgz` + staging memory.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::channel::oneshot;
use futures::stream::{self, StreamExt};
use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::archive;
use crate::error::OpfsError;
use crate::fuse_fs::{FuseFs, FuseLink};
use crate::pack::{self, PackWriteError};
use crate::package_lock::{LockPackage, PackageLock};
use crate::path_util::{
    absolutize, is_valid_lockfile_target, is_valid_package_name, lexical_normalize,
    normalize_workspace_entry_key, resolve_workspace_link_target,
};
use crate::store::Store;

pub(crate) const DEFAULT_MAX_CONCURRENT_EXTRACTS: usize = 4;
/// Default soft byte budget for in-flight downloaded `.tgz` + staging buffers.
pub(crate) const DEFAULT_MAX_IN_FLIGHT_BYTES: usize = 16 * 1024 * 1024;
const INITIAL_DOWNLOAD_RESERVE_BYTES: usize = 512 * 1024;

/// Types of dependencies that can be omitted during install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmitType {
    Dev,
    Optional,
}

/// Options for [`OpfsProject::install`].
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub max_concurrent_downloads: Option<usize>,
    pub omit: Vec<OmitType>,
}

/// Context passed from `OpfsProject` so `package_manager` stays decoupled from the facade.
pub(crate) struct InstallContext {
    pub cwd: PathBuf,
    pub max_concurrent_downloads: usize,
    pub max_concurrent_extracts: usize,
    pub max_in_flight_bytes: usize,
}

struct PackageGroup {
    name: String,
    version: String,
    tgz_url: String,
    integrity: Option<String>,
    shasum: Option<String>,
    target_paths: Vec<String>,
}

struct WorkspaceLink {
    target_path: String,
    dst: PathBuf,
    target_abs: PathBuf,
}

struct LockInstallPlan {
    groups: HashMap<String, PackageGroup>,
    workspace_links: Vec<WorkspaceLink>,
    nested_parent_abs: HashSet<PathBuf>,
    omitted_targets: Vec<String>,
    active_abs_targets: HashSet<PathBuf>,
}

// ── iterative, cancel-safe, soft-bounded byte budget semaphore ───────────

struct ByteBudgetState {
    used_bytes: usize,
    waiters: VecDeque<(usize, oneshot::Sender<OwnedBytePermit>)>,
}

struct ByteBudgetInner {
    max_bytes: usize,
    state: Mutex<ByteBudgetState>,
}

struct ByteBudgetSemaphore {
    inner: Arc<ByteBudgetInner>,
}

struct OwnedBytePermit {
    inner: Arc<ByteBudgetInner>,
    granted: usize,
}

impl OwnedBytePermit {
    /// Adjust the accounted bytes in place without ever blocking (allows temporary
    /// overshoot so holders never deadlock). Decreasing wakes queued FIFO waiters.
    fn adjust_bytes(&mut self, new_bytes: usize) {
        let old = self.granted;
        if new_bytes == old {
            return;
        }
        self.granted = new_bytes;
        if new_bytes > old {
            let delta = new_bytes - old;
            let mut state = self.inner.state.lock();
            state.used_bytes = state.used_bytes.saturating_add(delta);
        } else {
            let delta = old - new_bytes;
            ByteBudgetInner::release_iterative(&self.inner, delta);
        }
    }
}

impl Drop for OwnedBytePermit {
    fn drop(&mut self) {
        let amount = std::mem::take(&mut self.granted);
        if amount > 0 {
            ByteBudgetInner::release_iterative(&self.inner, amount);
        }
    }
}

impl ByteBudgetInner {
    fn release_iterative(inner: &Arc<Self>, initial_release: usize) {
        let mut to_release = initial_release;
        loop {
            let to_wake: Vec<(usize, oneshot::Sender<OwnedBytePermit>)> = {
                let mut state = inner.state.lock();
                state.used_bytes = state.used_bytes.saturating_sub(to_release);
                let mut batch = Vec::new();
                while let Some((cost, tx)) = state.waiters.front() {
                    if tx.is_canceled() {
                        state.waiters.pop_front();
                        continue;
                    }
                    let cost = *cost;
                    if state.used_bytes + cost > inner.max_bytes {
                        break;
                    }
                    let (cost, tx) = state.waiters.pop_front().expect("checked front");
                    state.used_bytes = state.used_bytes.saturating_add(cost);
                    batch.push((cost, tx));
                }
                batch
            };

            let mut failed_release = 0usize;
            for (cost, tx) in to_wake {
                let permit = OwnedBytePermit {
                    inner: Arc::clone(inner),
                    granted: cost,
                };
                if let Err(mut returned) = tx.send(permit) {
                    // Neutralize `granted` before drop so we NEVER leak Arc refcount
                    // and NEVER recurse synchronously on WASM's small stack.
                    failed_release =
                        failed_release.saturating_add(std::mem::take(&mut returned.granted));
                }
            }

            if failed_release == 0 {
                break;
            }
            to_release = failed_release;
        }
    }
}

impl ByteBudgetSemaphore {
    fn new(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(ByteBudgetInner {
                max_bytes: max_bytes.max(1),
                state: Mutex::new(ByteBudgetState {
                    used_bytes: 0,
                    waiters: VecDeque::new(),
                }),
            }),
        }
    }

    async fn acquire(&self, requested: usize) -> OwnedBytePermit {
        let effective = requested.min(self.inner.max_bytes).max(1);
        let rx = {
            let mut state = self.inner.state.lock();
            if state.waiters.is_empty() && state.used_bytes + effective <= self.inner.max_bytes {
                state.used_bytes = state.used_bytes.saturating_add(effective);
                return OwnedBytePermit {
                    inner: Arc::clone(&self.inner),
                    granted: effective,
                };
            }
            let (tx, rx) = oneshot::channel();
            state.waiters.push_back((effective, tx));
            rx
        };

        rx.await
            .expect("byte budget waiter sender dropped unexpectedly")
    }

    #[cfg(test)]
    fn used_bytes(&self) -> usize {
        self.inner.state.lock().used_bytes
    }
}

// ── grouping helpers ─────────────────────────────────────────────────────

fn should_omit(pkg: &LockPackage, omit: &[OmitType]) -> bool {
    if pkg.dev_optional == Some(true) {
        return omit.contains(&OmitType::Dev) && omit.contains(&OmitType::Optional);
    }

    omit.iter().any(|o| match o {
        OmitType::Dev => pkg.dev == Some(true),
        OmitType::Optional => pkg.optional == Some(true),
    })
}

fn should_skip_platform_binary(pkg: &LockPackage) -> bool {
    pkg.is_optional() && (pkg.os.is_some() || pkg.cpu.is_some())
}

fn record_nested_parents(path: &str, cwd: &Path, nested_parent_abs: &mut HashSet<PathBuf>) {
    let mut search = path;
    while let Some((parent, _)) = search.rsplit_once("/node_modules/") {
        nested_parent_abs.insert(absolutize(Path::new(parent), cwd));
        search = parent;
    }
}

fn build_install_plan(
    lock: &PackageLock,
    omit: &[OmitType],
    cwd: &Path,
) -> Result<LockInstallPlan, OpfsError> {
    let mut groups: HashMap<String, PackageGroup> = HashMap::new();
    let mut workspace_links: Vec<WorkspaceLink> = Vec::new();
    let mut nested_parent_abs: HashSet<PathBuf> = HashSet::new();
    let mut omitted_targets: Vec<String> = Vec::new();
    let mut active_abs_targets: HashSet<PathBuf> = HashSet::new();

    for (path, pkg) in lock.packages.iter().filter(|(p, _)| !p.is_empty()) {
        if !is_valid_lockfile_target(path) {
            tracing::warn!("skipping non-dependency lockfile target: {path}");
            continue;
        }
        let dst = absolutize(Path::new(path), cwd);

        if pkg.link == Some(true) {
            let linked_pkg = pkg
                .resolved
                .as_deref()
                .and_then(normalize_workspace_entry_key)
                .and_then(|key| lock.packages.get(&key));
            let omitted = should_omit(pkg, omit)
                || should_skip_platform_binary(pkg)
                || linked_pkg
                    .is_some_and(|lp| should_omit(lp, omit) || should_skip_platform_binary(lp));
            if omitted {
                omitted_targets.push(path.clone());
                continue;
            }
            let Some(raw_resolved) = pkg.resolved.as_deref() else {
                return Err(OpfsError::Other(format!(
                    "workspace link {path} is missing resolved target"
                )));
            };
            let target_abs =
                resolve_workspace_link_target(raw_resolved, cwd, &dst).map_err(|reason| {
                    OpfsError::Other(format!("invalid workspace link {path}: {reason}"))
                })?;
            record_nested_parents(path, cwd, &mut nested_parent_abs);
            active_abs_targets.insert(dst.clone());
            workspace_links.push(WorkspaceLink {
                target_path: path.clone(),
                dst,
                target_abs,
            });
            continue;
        }

        if should_omit(pkg, omit) || should_skip_platform_binary(pkg) {
            omitted_targets.push(path.clone());
            continue;
        }

        let name = pkg.get_name(path).into_owned();
        if !is_valid_package_name(&name) {
            return Err(OpfsError::Other(format!(
                "invalid package name {name:?} for lockfile target {path}"
            )));
        }
        let version = pkg.get_version().into_owned();
        let tgz_url = match &pkg.resolved {
            Some(u) => u.clone(),
            None => {
                tracing::warn!("{name}@{version}: no resolved URL, pruning stale link if present");
                omitted_targets.push(path.clone());
                continue;
            }
        };

        record_nested_parents(path, cwd, &mut nested_parent_abs);
        active_abs_targets.insert(dst);
        groups
            .entry(tgz_url.clone())
            .or_insert_with(|| PackageGroup {
                name,
                version,
                tgz_url,
                integrity: pkg.integrity.clone(),
                shasum: pkg.shasum.clone(),
                target_paths: Vec::new(),
            })
            .target_paths
            .push(path.clone());
    }

    let mut seen_omitted: HashSet<String> = HashSet::new();
    omitted_targets.retain(|p| {
        let dst = absolutize(Path::new(p), cwd);
        !active_abs_targets.contains(&dst) && seen_omitted.insert(p.clone())
    });

    Ok(LockInstallPlan {
        groups,
        workspace_links,
        nested_parent_abs,
        omitted_targets,
        active_abs_targets,
    })
}

async fn try_remove_empty_parent_dirs(cwd: &Path, start: &Path) {
    let mut current = start.parent().map(Path::to_path_buf);
    while let Some(dir) = current {
        if dir == cwd || !dir.starts_with(cwd) {
            break;
        }
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.starts_with('@') && name != "node_modules" {
            break;
        }
        if tokio_fs_ext::remove_dir(&dir).await.is_err() {
            break;
        }
        current = dir.parent().map(Path::to_path_buf);
    }
}

async fn collect_obsolete_nested_link_dirs(
    nested_roots: HashSet<PathBuf>,
    active: &HashSet<PathBuf>,
    cwd: &Path,
    store_root: &Path,
    workspaces: &[WorkspaceLink],
) -> Result<Vec<PathBuf>, OpfsError> {
    use std::io::ErrorKind;

    let mut out = Vec::new();
    let mut stack: Vec<_> = nested_roots.into_iter().collect();
    let mut visited = HashSet::new();
    while let Some(dir) = stack.pop() {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let entries = match tokio_fs_ext::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name == "fuse.link" || name == "node_modules" {
                continue;
            }
            let package = dir.join(&name);
            if dir.ends_with("node_modules") && name.to_string_lossy().starts_with('@') {
                stack.push(package);
                continue;
            }
            if !active.contains(&package) {
                // In a real workspace there can be other stores and ordinary
                // user directories. Never remove an unrelated link or follow it.
                match tokio_fs_ext::read_to_string(package.join("fuse.link")).await {
                    Ok(content) => {
                        let Some((link, is_pack)) = FuseLink::parse_with_kind(&content) else {
                            continue;
                        };
                        let target = absolutize(&link.target_dir, cwd);
                        // Old stores can hold extracted directories inside this
                        // project. A path prefix alone does not establish ownership.
                        let workspace = !is_pack
                            && content.trim_end().ends_with("|dir")
                            && workspaces.iter().any(|ws| ws.target_abs == target);
                        if !target.starts_with(store_root) && !workspace {
                            continue;
                        }
                        out.push(package.clone());
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) if e.kind() == ErrorKind::InvalidData => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            stack.push(package.join("node_modules"));
        }
    }
    Ok(out)
}

async fn prune_link_dirs(
    fuse: &FuseFs,
    cwd: &Path,
    target_dirs: Vec<PathBuf>,
    is_cold_root_nm: bool,
) -> Result<(), OpfsError> {
    if target_dirs.is_empty() {
        return Ok(());
    }

    let root_nm = cwd.join("node_modules");
    let mut absent_dirs: Vec<PathBuf> = Vec::new();
    let mut evict_dirs: Vec<PathBuf> = Vec::new();
    let mut did_disk_remove = false;
    let mut first_err: Option<OpfsError> = None;

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut candidates: Vec<(usize, PathBuf)> = target_dirs
        .into_iter()
        .filter_map(|dst| {
            if !seen.insert(dst.clone()) {
                return None;
            }
            if is_cold_root_nm && dst.starts_with(&root_nm) {
                absent_dirs.push(dst);
                return None;
            }
            let depth = dst.components().count();
            Some((depth, dst))
        })
        .collect();

    // Remove deeper nested dependencies before their parent package directories.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    const BACKOFF_MS: [u64; 3] = [20, 40, 80];
    for (_, dst) in candidates {
        let fuse_link_path = dst.join("fuse.link");
        let mut outcome: Result<bool, std::io::Error> = Ok(false);

        for attempt in 0..=BACKOFF_MS.len() {
            if attempt > 0 {
                wasmtimer::tokio::sleep(std::time::Duration::from_millis(BACKOFF_MS[attempt - 1]))
                    .await;
            }

            match tokio_fs_ext::remove_file(&fuse_link_path).await {
                Ok(()) => {
                    outcome = Ok(true);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    outcome = Ok(false);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                    match pack::opfs_io::remove_file_direct(&fuse_link_path).await {
                        Ok(()) => {
                            outcome = Ok(true);
                            break;
                        }
                        Err(de) if de.kind() == std::io::ErrorKind::NotFound => {
                            outcome = Ok(false);
                            break;
                        }
                        Err(de) => {
                            outcome = Err(de);
                        }
                    }
                }
                Err(e) => {
                    outcome = Err(e);
                }
            }
        }

        match outcome {
            Ok(removed) => {
                absent_dirs.push(dst.clone());
                if removed {
                    did_disk_remove = true;
                    // Non-recursive remove: keeps any user-created files or nested deps intact.
                    if tokio_fs_ext::remove_dir(&dst).await.is_ok() {
                        try_remove_empty_parent_dirs(cwd, &dst).await;
                    }
                }
            }
            Err(e) => {
                evict_dirs.push(dst.clone());
                if first_err.is_none() {
                    first_err = Some(OpfsError::Io(std::io::Error::new(
                        e.kind(),
                        format!("failed to remove omitted {}: {e}", fuse_link_path.display()),
                    )));
                }
            }
        }
    }

    fuse.invalidate_omitted_links(&absent_dirs, &evict_dirs, did_disk_remove);

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

async fn prune_omitted_targets(
    fuse: &FuseFs,
    cwd: &Path,
    omitted_targets: &[String],
    active_abs_targets: &HashSet<PathBuf>,
    is_cold_root_nm: bool,
) -> Result<(), OpfsError> {
    if omitted_targets.is_empty() {
        return Ok(());
    }
    let dirs: Vec<PathBuf> = omitted_targets
        .iter()
        .filter_map(|target| {
            let dst = absolutize(Path::new(target), cwd);
            (!active_abs_targets.contains(&dst)).then_some(dst)
        })
        .collect();
    prune_link_dirs(fuse, cwd, dirs, is_cold_root_nm).await
}

// Only retain registry links published by this project and store. A lockfile
// can drop or hoist a dependency without changing the parent pack at all.
type RegistryMounts = BTreeMap<String, PathBuf>;

fn mounts_path(store: &Path, cwd: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let id = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
    store
        .join(".opfs-project")
        .join(format!("{id:x}.mounts-v1.json"))
}

async fn load_mounts(path: &Path) -> std::io::Result<Option<RegistryMounts>> {
    match tokio_fs_ext::read(path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

async fn retired_mounts(
    previous: &RegistryMounts,
    active: &HashSet<PathBuf>,
    store: &Path,
    cwd: &Path,
) -> std::io::Result<Vec<PathBuf>> {
    let mut retired = Vec::new();
    for (name, old_target) in previous {
        if !is_valid_lockfile_target(name) || !lexical_normalize(old_target).starts_with(store) {
            continue;
        }
        let dst = absolutize(Path::new(name), cwd);
        if active.contains(&dst) {
            continue;
        }
        // A user or another project may have reassigned this location.
        match tokio_fs_ext::read_to_string(dst.join("fuse.link")).await {
            Ok(content) => {
                if matches!(FuseLink::parse_with_kind(&content), Some((link,true)) if &link.target_dir == old_target)
                {
                    retired.push(dst);
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(retired)
}

// ── public entry point ───────────────────────────────────────────────────

/// Install all packages from a lock file into immutable `.pack` archives.
pub(crate) async fn install(
    store: &Store,
    fuse: &FuseFs,
    lock: &PackageLock,
    opts: &InstallOptions,
    ctx: &InstallContext,
) -> Result<(), OpfsError> {
    let cwd = lexical_normalize(&ctx.cwd);
    let store = &store.at_cwd(&cwd);
    let plan = build_install_plan(lock, &opts.omit, &cwd)?;

    // Fail fast on missing or non-directory workspace link targets before pruning
    // existing packages or starting downloads.
    for link in &plan.workspace_links {
        let meta = tokio_fs_ext::metadata(&link.target_abs)
            .await
            .map_err(|e| {
                OpfsError::Other(format!(
                    "workspace link target missing for {} -> {}: {e}",
                    link.target_path,
                    link.target_abs.display()
                ))
            })?;
        if !meta.is_dir() {
            return Err(OpfsError::Other(format!(
                "workspace link target is not a directory for {} -> {}",
                link.target_path,
                link.target_abs.display()
            )));
        }
    }

    let max_downloads = ctx.max_concurrent_downloads.max(1);
    let max_extracts = ctx.max_concurrent_extracts.max(1);
    let pipeline_concurrency = max_downloads.max(max_extracts);
    let root_nm = cwd.join("node_modules");
    let is_cold_node_modules = matches!(
        tokio_fs_ext::metadata(&root_nm).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    let is_cold_store = matches!(
        tokio_fs_ext::metadata(store.root()).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );

    let download_sem = Semaphore::new(max_downloads);
    let extract_sem = Semaphore::new(max_extracts);
    let byte_budget = ByteBudgetSemaphore::new(ctx.max_in_flight_bytes);

    let results: Vec<_> = stream::iter(plan.groups.into_values().map(|group| {
        let download_sem = &download_sem;
        let extract_sem = &extract_sem;
        let byte_budget = &byte_budget;
        let cwd = &cwd;
        async move {
            prepare_package_group(
                store,
                fuse,
                cwd,
                download_sem,
                extract_sem,
                byte_budget,
                is_cold_store,
                group,
            )
            .await
        }
    }))
    .buffer_unordered(pipeline_concurrency)
    .collect()
    .await;

    // Wait for every download, migration and pack write to succeed before
    // publishing any new mounts. A failed install must keep the previous
    // workspace children and leave replacements detectable on the next retry.
    let ready = results.into_iter().collect::<Result<Vec<_>, _>>()?;
    let record_path = mounts_path(store.root(), &cwd);
    let previous = if is_cold_store {
        None
    } else {
        load_mounts(&record_path).await?
    };
    let current: RegistryMounts = ready
        .iter()
        .flat_map(|(group, path)| {
            group
                .target_paths
                .iter()
                .map(move |dst| (dst.clone(), path.clone()))
        })
        .collect();

    prune_omitted_targets(
        fuse,
        &cwd,
        &plan.omitted_targets,
        &plan.active_abs_targets,
        is_cold_node_modules,
    )
    .await?;

    let mut nested_roots = HashSet::new();
    for link in &plan.workspace_links {
        // A dependency can leave either side when switching to a workspace
        // or hoisting a previously nested dependency to the project root.
        nested_roots.insert(link.dst.join("node_modules"));
        nested_roots.insert(link.target_abs.join("node_modules"));
        let under_root_nm = link.dst.starts_with(&root_nm);
        let skip_read = is_cold_node_modules && under_root_nm;
        let root_has_extra = if plan.nested_parent_abs.contains(&link.dst) {
            Some(true)
        } else if is_cold_node_modules && under_root_nm {
            Some(false)
        } else {
            None
        };
        fuse.create_fuse_link_with_hint(
            &link.target_abs,
            &link.dst,
            skip_read,
            root_has_extra,
            false,
        )
        .await
        .map_err(|e| OpfsError::Other(format!("workspace link for {}: {e}", link.target_path)))?;
    }

    let linked: Vec<_> = stream::iter(ready.iter().map(|(group, path)| {
        create_fuse_links(
            fuse,
            &cwd,
            group,
            path,
            is_cold_node_modules,
            &plan.nested_parent_abs,
        )
    }))
    .buffer_unordered(pipeline_concurrency)
    .collect()
    .await;

    for result in linked {
        nested_roots.extend(result?);
    }

    // Drop cached mounts even if a different worker already removed the files.
    fuse.invalidate_obsolete_children(&HashSet::from([root_nm.clone()]), &plan.active_abs_targets);
    if let Some(prior) = &previous {
        let retired = retired_mounts(prior, &plan.active_abs_targets, store.root(), &cwd).await?;
        prune_link_dirs(fuse, &cwd, retired, is_cold_node_modules).await?;
    } else if !is_cold_node_modules {
        // First upgrade from an installation without a record. Inspect only
        // descendants of active registry packages, never unknown root packages.
        nested_roots.extend(
            current
                .keys()
                .map(|name| cwd.join(name).join("node_modules")),
        );
    }

    // A replacement can bundle a dependency that used to have its own mount.
    if !nested_roots.is_empty() {
        fuse.invalidate_obsolete_children(&nested_roots, &plan.active_abs_targets);
        if is_cold_node_modules {
            nested_roots.retain(|root| !root.starts_with(&root_nm));
        }
        let obsolete = collect_obsolete_nested_link_dirs(
            nested_roots,
            &plan.active_abs_targets,
            &cwd,
            store.root(),
            &plan.workspace_links,
        )
        .await?;
        prune_link_dirs(fuse, &cwd, obsolete, false).await?;
    }

    if !current.is_empty() && previous.as_ref() != Some(&current) {
        let bytes = serde_json::to_vec(&current).map_err(std::io::Error::other)?;
        tokio_fs_ext::create_dir_all(store.root().join(".opfs-project")).await?;
        tokio_fs_ext::write(&record_path, &bytes).await?;
    } else if current.is_empty() && previous.is_some() {
        match tokio_fs_ext::remove_file(&record_path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    fuse.record_install(
        &cwd,
        store.root(),
        plan.workspace_links
            .into_iter()
            .map(|ws| (ws.dst, ws.target_abs)),
    );
    Ok(())
}

async fn resolve_existing_pack_ref(
    ref_path: &Path,
    expected_fp: &str,
    cwd: &Path,
) -> Option<PathBuf> {
    let content = tokio_fs_ext::read_to_string(ref_path).await.ok()?;
    let line = content.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    // Older references can contain a relative path. The cache and its
    // invalidation prefixes must use the same normalized absolute key.
    let candidate = absolutize(Path::new(line), cwd);
    if pack::has_valid_pack(&candidate, expected_fp).await {
        Some(candidate)
    } else {
        None
    }
}

/// Classify whether a download error is transient and worth retrying.
///
/// Permanent HTTP 4xx errors (other than 408 Request Timeout and 429 Too Many
/// Requests) fail fast without backoff sleep or wasted requests.
pub(crate) fn is_retryable_download_error(err: &OpfsError) -> bool {
    match err {
        OpfsError::Http { status, .. } => matches!(*status, 408 | 429) || *status >= 500,
        OpfsError::Network(_) | OpfsError::IntegrityFailed { .. } | OpfsError::Other(_) => true,
        OpfsError::Io(_)
        | OpfsError::LockPoisoned
        | OpfsError::NotFound(_)
        | OpfsError::IsADirectory(_) => false,
    }
}

async fn cleanup_legacy_store_artifacts(legacy_tgz: &Path) {
    // Only delete the legacy `.tgz` archive; keep shared extracted directories and
    // `._resolved` sentinels intact so other projects on the same origin that have
    // not reinstalled yet can continue reading through legacy directory fuse links.
    let _ = tokio_fs_ext::remove_file(legacy_tgz).await;
}

async fn try_migrate_legacy_tgz(
    store: &Store,
    fuse: &FuseFs,
    extract_sem: &Semaphore,
    byte_budget: &ByteBudgetSemaphore,
    group: &PackageGroup,
    expected_fp: &str,
    has_hash: bool,
) -> Result<Option<PathBuf>, OpfsError> {
    // Legacy `.tgz` files are keyed only by `(name, filename)` without registry origin.
    // Never bind an unverified legacy archive to a new registry's `.pack.ref`.
    if !has_hash {
        return Ok(None);
    }

    let legacy_tgz = store.tgz_path(&group.name, &group.tgz_url);
    let meta = match tokio_fs_ext::metadata(&legacy_tgz).await {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let expected_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if expected_len == 0 {
        let _ = tokio_fs_ext::remove_file(&legacy_tgz).await;
        return Ok(None);
    }

    let reserved_budget = expected_len.saturating_add(pack::adaptive_staging_bytes(expected_len));
    let mut mem_permit = byte_budget.acquire(reserved_budget).await;

    let bytes = match tokio_fs_ext::read(&legacy_tgz).await {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    if bytes.is_empty() {
        let _ = tokio_fs_ext::remove_file(&legacy_tgz).await;
        return Ok(None);
    }

    let bytes_len = bytes.len();
    mem_permit.adjust_bytes(bytes_len.saturating_add(pack::adaptive_staging_bytes(bytes_len)));

    if !archive::verify_integrity(&bytes, group.integrity.as_deref(), group.shasum.as_deref())
        .is_verified()
    {
        tracing::warn!(
            "{}@{}: legacy tgz failed integrity during .pack migration, removing",
            group.name,
            group.version
        );
        let _ = tokio_fs_ext::remove_file(&legacy_tgz).await;
        return Ok(None);
    }

    let hash_source = archive::sig_md5(expected_fp.as_bytes());
    let pack_path = pack::pack_path_for_hash(
        store.root(),
        &group.name,
        &group.tgz_url,
        &hash_source[..16],
    )?;

    let write_res = {
        let _ex = extract_sem
            .acquire()
            .await
            .expect("extract semaphore closed");
        pack::stream_tgz_to_pack(&bytes, &pack_path, expected_fp).await
    };

    drop(bytes);
    drop(mem_permit);

    match write_res {
        Ok(()) => {
            fuse.evict_pack(&pack_path);
            cleanup_legacy_store_artifacts(&legacy_tgz).await;
            Ok(Some(pack_path))
        }
        Err(PackWriteError::Io(source)) => {
            tracing::warn!(
                "{}@{}: transient I/O error during legacy .tgz migration ({source}), preserving legacy .tgz",
                group.name,
                group.version
            );
            Err(OpfsError::Io(source))
        }
        Err(err @ (PackWriteError::InvalidArchive(_) | PackWriteError::RejectedArchive(_))) => {
            tracing::warn!(
                "{}@{}: legacy tgz failed .pack conversion ({err:?}), removing and falling back to download",
                group.name,
                group.version
            );
            let _ = tokio_fs_ext::remove_file(&legacy_tgz).await;
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_package_group(
    store: &Store,
    fuse: &FuseFs,
    cwd: &Path,
    download_sem: &Semaphore,
    extract_sem: &Semaphore,
    byte_budget: &ByteBudgetSemaphore,
    is_cold_store: bool,
    group: PackageGroup,
) -> Result<(PackageGroup, PathBuf), OpfsError> {
    let expected_fp =
        archive::integrity_fingerprint(group.integrity.as_deref(), group.shasum.as_deref());
    let has_hash = expected_fp != "none";
    let ref_path = pack::pack_ref_path(store.root(), &group.name, &group.tgz_url)?;

    let cached_pack = if has_hash {
        let hash = archive::sig_md5(expected_fp.as_bytes());
        let pack_path =
            pack::pack_path_for_hash(store.root(), &group.name, &group.tgz_url, &hash[..16])?;
        if pack::has_valid_pack(&pack_path, &expected_fp).await {
            Some(pack_path)
        } else {
            None
        }
    } else {
        resolve_existing_pack_ref(&ref_path, &expected_fp, cwd).await
    };

    let cached_or_migrated = if let Some(pack_path) = cached_pack {
        Some(pack_path)
    } else if !is_cold_store {
        try_migrate_legacy_tgz(
            store,
            fuse,
            extract_sem,
            byte_budget,
            &group,
            &expected_fp,
            has_hash,
        )
        .await?
    } else {
        None
    };

    let final_pack_path = if let Some(pack_path) = cached_or_migrated {
        pack_path
    } else {
        // Single outer retry loop (eliminates 3x3=9 amplification).
        let max_attempts = store.download_retries().max(1);
        let mut last_err: Option<OpfsError> = None;
        let mut written_path: Option<PathBuf> = None;

        for attempt in 0..max_attempts {
            if attempt > 0 {
                let delay = store
                    .retry_base_delay_ms()
                    .saturating_mul(1u64 << (attempt - 1).min(63));
                wasmtimer::tokio::sleep(std::time::Duration::from_millis(delay)).await;
            }

            // Strict lock order: byte_budget -> download_sem -> (release) -> extract_sem.
            let mut mem_permit = byte_budget.acquire(INITIAL_DOWNLOAD_RESERVE_BYTES).await;
            let bytes = {
                let _dl = download_sem
                    .acquire()
                    .await
                    .expect("download semaphore closed");
                match store
                    .download_tgz_once(
                        &group.name,
                        &group.version,
                        &group.tgz_url,
                        group.integrity.as_deref(),
                        group.shasum.as_deref(),
                    )
                    .await
                {
                    Ok(b) => b,
                    Err(err) => {
                        drop(_dl);
                        drop(mem_permit);
                        if !is_retryable_download_error(&err) {
                            tracing::warn!(
                                "non-retryable download error for {}@{}: {err}",
                                group.name,
                                group.version
                            );
                            return Err(err);
                        }
                        tracing::warn!(
                            "download {}/{max_attempts} for {}@{} failed: {err}",
                            attempt + 1,
                            group.name,
                            group.version
                        );
                        last_err = Some(err);
                        continue;
                    }
                }
            };

            let bytes_len = bytes.len();
            let actual_budget = bytes_len.saturating_add(pack::adaptive_staging_bytes(bytes_len));
            mem_permit.adjust_bytes(actual_budget);

            let hash_source = if has_hash {
                archive::sig_md5(expected_fp.as_bytes())
            } else {
                archive::sig_md5(&bytes)
            };
            let pack_path = pack::pack_path_for_hash(
                store.root(),
                &group.name,
                &group.tgz_url,
                &hash_source[..16],
            )?;

            let write_res = {
                let _ex = extract_sem
                    .acquire()
                    .await
                    .expect("extract semaphore closed");
                pack::stream_tgz_to_pack(&bytes, &pack_path, &expected_fp).await
            };

            // Explicit drop order: free tgz buffer BEFORE releasing byte budget permit.
            drop(bytes);
            drop(mem_permit);

            match write_res {
                Ok(()) => {
                    fuse.evict_pack(&pack_path);
                    if !has_hash {
                        // The pack writer already created the shared parent directory.
                        // Without a reference a no-hash install cannot reuse this pack.
                        tokio_fs_ext::write(&ref_path, format!("{}\n", pack_path.display()))
                            .await
                            .map_err(|e| {
                                OpfsError::Io(std::io::Error::new(
                                    e.kind(),
                                    format!("failed to publish {}: {e}", ref_path.display()),
                                ))
                            })?;
                    }
                    written_path = Some(pack_path);
                    break;
                }
                Err(PackWriteError::RejectedArchive(source)) => {
                    let err = OpfsError::Other(format!(
                        "rejected archive for {}@{} (url={}, path={}, current_bytes=Some({bytes_len}), targets={}, was_fresh=true): {source}",
                        group.name,
                        group.version,
                        group.tgz_url,
                        pack_path.display(),
                        group.target_paths.len(),
                    ));
                    tracing::warn!(
                        "non-retryable rejected archive for {}@{}: {source}",
                        group.name,
                        group.version
                    );
                    return Err(err);
                }
                Err(PackWriteError::InvalidArchive(source)) => {
                    let err = OpfsError::Other(format!(
                        "extract tgz failed for {}@{} (url={}, path={}, current_bytes=Some({bytes_len}), targets={}, was_fresh=true): {source}",
                        group.name,
                        group.version,
                        group.tgz_url,
                        pack_path.display(),
                        group.target_paths.len(),
                    ));
                    tracing::warn!(
                        "invalid archive attempt {}/{max_attempts} for {}@{}: {source}",
                        attempt + 1,
                        group.name,
                        group.version
                    );
                    last_err = Some(err);
                }
                Err(PackWriteError::Io(source)) => {
                    return Err(OpfsError::Other(format!(
                        "write pack failed for {}@{} (url={}, path={}, current_bytes=Some({bytes_len}), targets={}, was_fresh=true): {source}",
                        group.name,
                        group.version,
                        group.tgz_url,
                        pack_path.display(),
                        group.target_paths.len(),
                    )));
                }
            }
        }

        match written_path {
            Some(p) => p,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    OpfsError::Other(format!(
                        "failed to install pack for {}@{}",
                        group.name, group.version
                    ))
                }));
            }
        }
    };

    Ok((group, final_pack_path))
}

async fn create_fuse_links(
    fuse: &FuseFs,
    cwd: &Path,
    group: &PackageGroup,
    target_path: &Path,
    is_cold_node_modules: bool,
    nested_parents: &HashSet<PathBuf>,
) -> Result<Vec<PathBuf>, OpfsError> {
    let root_nm = cwd.join("node_modules");
    let roots = futures::future::try_join_all(group.target_paths.iter().map(|target| {
        let root_nm = &root_nm;
        async move {
            let dst = absolutize(Path::new(target), cwd);
            let under_root_nm = dst.starts_with(root_nm);
            let skip_read = is_cold_node_modules && under_root_nm;
            let root_has_extra = if nested_parents.contains(&dst) {
                Some(true)
            } else if is_cold_node_modules && under_root_nm {
                Some(false)
            } else {
                None
            };
            let replaced = fuse
                .create_fuse_link_with_hint(target_path, &dst, skip_read, root_has_extra, true)
                .await
                .map_err(|e| OpfsError::Other(format!("fuse link for {target}: {e}")))?;
            Ok::<_, OpfsError>(replaced.then(|| dst.join("node_modules")))
        }
    }))
    .await?;

    Ok(roots.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_dedicated_worker);

    use super::*;
    use sha1::{Digest, Sha1};
    use wasm_bindgen_test::*;

    fn sha1_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha1::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    #[wasm_bindgen_test]
    async fn test_byte_budget_adjust_cancel_and_no_leak() {
        let sem = ByteBudgetSemaphore::new(100);

        // Oversized single request clamps without deadlocking.
        {
            let p = sem.acquire(500).await;
            assert_eq!(sem.used_bytes(), 100);
            drop(p);
        }
        assert_eq!(sem.used_bytes(), 0);

        // adjust_bytes downward wakes queued FIFO waiters immediately.
        let mut p0 = sem.acquire(90).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let o1 = Arc::clone(&order);
        let o2 = Arc::clone(&order);
        let s = &sem;

        let ((), (), ()) = futures::future::join3(
            async move {
                wasmtimer::tokio::sleep(std::time::Duration::from_millis(5)).await;
                p0.adjust_bytes(30); // frees 60 bytes -> wakes waiter 1 (50) immediately
                wasmtimer::tokio::sleep(std::time::Duration::from_millis(5)).await;
                drop(p0);
            },
            async move {
                let p = s.acquire(50).await;
                o1.lock().push(1);
                drop(p);
            },
            async move {
                let p = s.acquire(50).await;
                o2.lock().push(2);
                drop(p);
            },
        )
        .await;
        assert_eq!(*order.lock(), vec![1, 2]);
        assert_eq!(sem.used_bytes(), 0);

        // 50 queued waiters dropped before completion must leak ZERO bytes and ZERO Arc refs.
        let hold = sem.acquire(100).await;
        let mut futs: Vec<_> = (0..50).map(|_| Box::pin(sem.acquire(50))).collect();
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        for f in &mut futs {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        drop(futs);
        drop(hold);
        assert_eq!(sem.used_bytes(), 0);
        assert_eq!(Arc::strong_count(&sem.inner), 1);
    }

    #[wasm_bindgen_test]
    fn test_build_install_plan_and_omit_matrix() {
        let json = r#"{
            "name": "pack-lock",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": { "name": "pack-lock", "version": "1.0.0" },
                "node_modules/outer": { "version": "1.0.0", "resolved": "https://r/outer.tgz" },
                "node_modules/outer/node_modules/inner": { "version": "1.0.0", "resolved": "https://r/inner.tgz" },
                "node_modules/dev-opt-native": { "version": "1.0.0", "devOptional": true, "os": ["darwin"], "resolved": "https://r/native.tgz" },
                "node_modules/shared-prod": { "version": "1.0.0", "resolved": "https://r/shared.tgz" },
                "node_modules/shared-dev": { "version": "1.0.0", "dev": true, "resolved": "https://r/shared.tgz" },
                "packages/ws-dev": { "version": "1.0.0", "dev": true },
                "node_modules/ws-dev": { "link": true, "resolved": "file:./packages/ws-dev/" },
                "node_modules/no-resolved": { "version": "1.0.0" }
            }
        }"#;
        let cwd = Path::new("/proj");
        let lock = PackageLock::from_json(json).unwrap();
        let all = build_install_plan(&lock, &[], cwd).unwrap();
        assert!(
            all.nested_parent_abs
                .contains(&PathBuf::from("/proj/node_modules/outer"))
        );
        assert!(!all.groups.contains_key("https://r/native.tgz"));
        assert_eq!(all.groups.len(), 3);
        assert_eq!(all.workspace_links.len(), 1);
        assert_eq!(
            all.workspace_links[0].target_abs,
            PathBuf::from("/proj/packages/ws-dev")
        );
        assert!(
            all.omitted_targets
                .contains(&"node_modules/no-resolved".to_string())
        );

        let no_dev = build_install_plan(&lock, &[OmitType::Dev], cwd).unwrap();
        assert_eq!(
            no_dev.groups["https://r/shared.tgz"].target_paths,
            vec!["node_modules/shared-prod"]
        );
        assert!(no_dev.workspace_links.is_empty());
        assert!(
            no_dev
                .omitted_targets
                .contains(&"node_modules/ws-dev".to_string())
        );
        assert!(
            no_dev
                .omitted_targets
                .contains(&"node_modules/shared-dev".to_string())
        );
        assert!(
            no_dev
                .omitted_targets
                .contains(&"node_modules/dev-opt-native".to_string())
        );

        // Adversarial pkg.name values must be rejected during install planning.
        for bad_name in ["../../escape", "/abs", "@scope/../evil", "a\\\\b", "a/b/c"] {
            let bad_json = format!(
                r#"{{
                    "name": "pack-lock",
                    "version": "1.0.0",
                    "lockfileVersion": 3,
                    "requires": true,
                    "packages": {{
                        "": {{ "name": "pack-lock", "version": "1.0.0" }},
                        "node_modules/victim": {{
                            "name": "{bad_name}",
                            "version": "1.0.0",
                            "resolved": "https://r/victim.tgz"
                        }}
                    }}
                }}"#
            );
            let bad_lock = PackageLock::from_json(&bad_json).unwrap();
            assert!(
                build_install_plan(&bad_lock, &[], cwd).is_err(),
                "expected invalid package name to be rejected: {bad_name}"
            );
        }
    }

    #[wasm_bindgen_test]
    fn test_retryable_error_classification() {
        for status in [400, 401, 403, 404, 410] {
            let err = OpfsError::Http {
                status,
                url: "https://r/a.tgz".to_string(),
            };
            assert!(
                !is_retryable_download_error(&err),
                "expected HTTP {status} to fail fast"
            );
        }
        for status in [408, 429, 500, 502, 503, 504] {
            let err = OpfsError::Http {
                status,
                url: "https://r/a.tgz".to_string(),
            };
            assert!(
                is_retryable_download_error(&err),
                "expected HTTP {status} to be retryable"
            );
        }
        assert!(is_retryable_download_error(&OpfsError::IntegrityFailed {
            package: "p".into(),
            version: "1.0.0".into(),
        }));
        assert!(is_retryable_download_error(&OpfsError::Other(
            "empty".into()
        )));
    }

    #[wasm_bindgen_test]
    async fn test_legacy_tgz_migration_zero_network_and_cleanup() {
        use crate::archive::{PackFile, gzip};
        use crate::config::Config;

        let base = Path::new("/test_legacy_tgz_migrate");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let cwd = base.join("proj");
        let store = Store::new(&Config {
            store_root: store_root.clone(),
            download_retries: 1,
            retry_base_delay_ms: 1,
            ..Config::default()
        });
        let fuse = FuseFs::new(100);

        let tgz_url = "http://127.0.0.1:1/pkg-legacy/-/pkg-legacy-1.0.0.tgz";
        let legacy_tgz = store.tgz_path("pkg-legacy", tgz_url);
        let legacy_dir = legacy_tgz.with_extension("");
        let legacy_sentinel = PathBuf::from(format!("{}._resolved", legacy_dir.display()));

        let tgz = gzip(&[
            PackFile::new(
                "package/package.json",
                br#"{"name":"pkg-legacy","version":"1.0.0"}"#.to_vec(),
            ),
            PackFile::new("package/index.js", b"MIGRATED_FROM_TGZ".to_vec()),
        ])
        .unwrap();
        let tgz_sha1 = sha1_hex(&tgz);
        tokio_fs_ext::create_dir_all(&legacy_dir).await.unwrap();
        tokio_fs_ext::write(&legacy_tgz, &tgz).await.unwrap();
        tokio_fs_ext::write(&legacy_dir.join("index.js"), b"OLD_EXTRACTED")
            .await
            .unwrap();
        tokio_fs_ext::write(&legacy_sentinel, b"").await.unwrap();

        let lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/pkg-legacy": {{
                        "version": "1.0.0",
                        "resolved": "{tgz_url}",
                        "shasum": "{tgz_sha1}"
                    }}
                }}
            }}"#
        ))
        .unwrap();

        let ctx = InstallContext {
            cwd: cwd.clone(),
            max_concurrent_downloads: 2,
            max_concurrent_extracts: 2,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        };
        install(&store, &fuse, &lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();

        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/pkg-legacy/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"MIGRATED_FROM_TGZ"
        );
        // Only the legacy `.tgz` archive is removed; shared extracted directory &
        // `._resolved` sentinel stay intact for unmigrated projects on the same origin.
        assert!(tokio_fs_ext::metadata(&legacy_tgz).await.is_err());
        assert!(tokio_fs_ext::metadata(&legacy_dir).await.is_ok());
        assert!(tokio_fs_ext::metadata(&legacy_sentinel).await.is_ok());

        // Project A still using a 0.2.12 directory fuse.link can keep reading the shared
        // extracted directory without reinstalling, and readdir must not leak `/stores`.
        let proj_a_cwd = base.join("proj-a");
        let proj_a_pkg = proj_a_cwd.join("node_modules/pkg-legacy");
        tokio_fs_ext::create_dir_all(&proj_a_pkg).await.unwrap();
        tokio_fs_ext::write(
            proj_a_pkg.join("fuse.link"),
            format!("{}\n", legacy_dir.display()),
        )
        .await
        .unwrap();
        let fuse_a = FuseFs::new(100);
        assert_eq!(
            fuse_a
                .try_read(&proj_a_pkg.join("index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"OLD_EXTRACTED"
        );
        let dir_entries = fuse_a.try_read_dir(&proj_a_pkg).await.unwrap().unwrap();
        assert!(
            dir_entries
                .iter()
                .all(|e| !e.path().starts_with(&store_root)),
            "legacy readdir must remap paths to project virtual dir"
        );
        assert!(dir_entries.iter().any(|e| e.file_name() == "index.js"));
        assert!(
            fuse_a
                .try_metadata(&proj_a_pkg.join("index.js"))
                .await
                .unwrap()
                .unwrap()
                .is_file()
        );
        fuse_a.clear();

        // Workspace source directory protection: lockfile entry targeting `packages/demo`
        // must NOT delete workspace files or write `fuse.link`.
        let ws_demo = cwd.join("packages/demo");
        tokio_fs_ext::create_dir_all(ws_demo.join("src"))
            .await
            .unwrap();
        tokio_fs_ext::write(ws_demo.join("src/index.ts"), b"export const ws = 1;")
            .await
            .unwrap();
        tokio_fs_ext::write(ws_demo.join("package.json"), br#"{"name":"demo"}"#)
            .await
            .unwrap();
        let ws_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "packages/demo": {{ "version": "1.0.0", "resolved": "{tgz_url}" }}
                }}
            }}"#
        ))
        .unwrap();
        install(&store, &fuse, &ws_lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            tokio_fs_ext::read(ws_demo.join("src/index.ts"))
                .await
                .unwrap(),
            b"export const ws = 1;"
        );
        assert!(
            tokio_fs_ext::metadata(ws_demo.join("fuse.link"))
                .await
                .is_err()
        );

        // Warm omit with ONLY dev deps (groups.is_empty() after omit) must still prune `fuse.link`.
        let dev_tgz_url = "https://example.invalid/dev-only/-/dev-only-1.0.0.tgz";
        let dev_legacy_tgz = store.tgz_path("@s/dev-only", dev_tgz_url);
        let dev_bytes = gzip(&[PackFile::new("package/index.js", b"DEV_ONLY".to_vec())]).unwrap();
        let dev_sha1 = sha1_hex(&dev_bytes);
        tokio_fs_ext::create_dir_all(dev_legacy_tgz.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&dev_legacy_tgz, &dev_bytes)
            .await
            .unwrap();
        let nested_legacy_tgz = store.tgz_path("nested-dev", dev_tgz_url);
        tokio_fs_ext::create_dir_all(nested_legacy_tgz.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&nested_legacy_tgz, &dev_bytes)
            .await
            .unwrap();
        let dev_only_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/@s/dev-only": {{
                        "version": "1.0.0",
                        "dev": true,
                        "resolved": "{dev_tgz_url}",
                        "shasum": "{dev_sha1}"
                    }},
                    "node_modules/@s/dev-only/node_modules/nested-dev": {{
                        "version": "1.0.0",
                        "dev": true,
                        "resolved": "{dev_tgz_url}",
                        "shasum": "{dev_sha1}"
                    }}
                }}
            }}"#
        ))
        .unwrap();
        install(
            &store,
            &fuse,
            &dev_only_lock,
            &InstallOptions::default(),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            fuse.try_read(&cwd.join("node_modules/@s/dev-only/index.js"))
                .await
                .unwrap()
                .is_some()
        );
        install(
            &store,
            &fuse,
            &dev_only_lock,
            &InstallOptions {
                omit: vec![OmitType::Dev],
                ..InstallOptions::default()
            },
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            fuse.try_read(&cwd.join("node_modules/@s/dev-only/index.js"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            tokio_fs_ext::metadata(cwd.join("node_modules/@s/dev-only"))
                .await
                .is_err()
        );
        assert!(
            tokio_fs_ext::metadata(cwd.join("node_modules/@s"))
                .await
                .is_err()
        );

        fuse.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_corrupt_legacy_tgz_is_removed_and_falls_back() {
        use crate::config::Config;

        let base = Path::new("/test_corrupt_legacy_tgz");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let cwd = base.join("proj");
        let store = Store::new(&Config {
            store_root: store_root.clone(),
            download_retries: 1,
            retry_base_delay_ms: 1,
            ..Config::default()
        });
        let fuse = FuseFs::new(100);

        let tgz_url = "http://127.0.0.1:1/pkg-bad/-/pkg-bad-1.0.0.tgz";
        let legacy_tgz = store.tgz_path("pkg-bad", tgz_url);
        let bad_payload = b"not-a-valid-gzip-payload-33-bytes";
        let bad_sha1 = sha1_hex(bad_payload);
        tokio_fs_ext::create_dir_all(legacy_tgz.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&legacy_tgz, bad_payload).await.unwrap();

        let lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/pkg-bad": {{
                        "version": "1.0.0",
                        "resolved": "{tgz_url}",
                        "shasum": "{bad_sha1}"
                    }}
                }}
            }}"#
        ))
        .unwrap();

        let ctx = InstallContext {
            cwd,
            max_concurrent_downloads: 1,
            max_concurrent_extracts: 1,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        };
        let err = install(&store, &fuse, &lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap_err();
        // Fell back from corrupt legacy tgz to network fetch (which fails on port 1).
        assert!(
            matches!(err, OpfsError::Network(_)),
            "unexpected err: {err}"
        );
        assert!(tokio_fs_ext::metadata(&legacy_tgz).await.is_err());

        fuse.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_legacy_dir_fallback_subdir_missing_and_extra_local() {
        use crate::config::Config;
        use crate::project::OpfsProject;

        let base = Path::new("/test_legacy_dir_fallback_deep");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let legacy_dir = store_root.join("pkg-legacy/-/pkg-legacy-1.0.0");
        let proj_cwd = base.join("proj-a");
        let pkg_dir = proj_cwd.join("node_modules/pkg-legacy");

        tokio_fs_ext::create_dir_all(legacy_dir.join("lib"))
            .await
            .unwrap();
        tokio_fs_ext::write(legacy_dir.join("index.js"), b"OLD_EXTRACTED")
            .await
            .unwrap();
        tokio_fs_ext::write(legacy_dir.join("lib/sub.js"), b"LEGACY_SUB")
            .await
            .unwrap();

        tokio_fs_ext::create_dir_all(&pkg_dir).await.unwrap();
        tokio_fs_ext::write(
            pkg_dir.join("fuse.link"),
            format!("{}\n", legacy_dir.display()),
        )
        .await
        .unwrap();

        let proj = OpfsProject::new(Config {
            store_root: store_root.clone(),
            ..Config::default()
        });
        let prev_cwd = proj.cwd();
        proj.set_cwd(&proj_cwd);

        assert_eq!(
            proj.read("node_modules/pkg-legacy/lib/sub.js")
                .await
                .unwrap()
                .as_ref(),
            b"LEGACY_SUB"
        );
        let expected_lib_dir = proj_cwd.join("node_modules/pkg-legacy/lib");
        let lib_entries = proj.read_dir("node_modules/pkg-legacy/lib").await.unwrap();
        assert!(lib_entries.iter().any(|e| e.file_name() == "sub.js"));
        assert!(
            lib_entries
                .iter()
                .all(|e| e.path().starts_with(&expected_lib_dir)
                    && !e.path().starts_with(&store_root)),
            "legacy subdir readdir must remap paths to project virtual dir"
        );
        assert!(
            proj.metadata("node_modules/pkg-legacy/lib")
                .await
                .unwrap()
                .is_dir()
        );
        assert!(
            proj.metadata("node_modules/pkg-legacy/lib/sub.js")
                .await
                .unwrap()
                .is_file()
        );
        let missing_err = proj
            .read("node_modules/pkg-legacy/missing.js")
            .await
            .unwrap_err();
        assert_eq!(missing_err.kind(), std::io::ErrorKind::NotFound);

        // Extra local file inside the managed package root falls back to OPFS, while
        // existing files inside the legacy directory continue to read from the link.
        proj.write("node_modules/pkg-legacy/local-extra.js", b"LOCAL_EXTRA")
            .await
            .unwrap();
        assert_eq!(
            proj.read("node_modules/pkg-legacy/local-extra.js")
                .await
                .unwrap()
                .as_ref(),
            b"LOCAL_EXTRA"
        );
        assert_eq!(
            proj.read("node_modules/pkg-legacy/index.js")
                .await
                .unwrap()
                .as_ref(),
            b"OLD_EXTRACTED"
        );

        proj.set_cwd(&prev_cwd);
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_warm_omit_mixed_tree_and_user_files() {
        use crate::archive::{PackFile, gzip};
        use crate::config::Config;

        let base = Path::new("/test_warm_omit_mixed_tree");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let cwd = base.join("proj");
        let store = Store::new(&Config {
            store_root: store_root.clone(),
            download_retries: 1,
            retry_base_delay_ms: 1,
            ..Config::default()
        });
        let fuse = FuseFs::new(100);

        let seed_legacy = async |name: &str, url: &str, content: &[u8]| -> String {
            let tgz = gzip(&[PackFile::new("package/index.js", content.to_vec())]).unwrap();
            let sha = sha1_hex(&tgz);
            let path = store.tgz_path(name, url);
            tokio_fs_ext::create_dir_all(path.parent().unwrap())
                .await
                .unwrap();
            tokio_fs_ext::write(&path, &tgz).await.unwrap();
            sha
        };

        let prod_parent_url = "https://example.invalid/prod-parent/-/prod-parent-1.0.0.tgz";
        let dev_child_url = "https://example.invalid/dev-child/-/dev-child-1.0.0.tgz";
        let dev_parent_url = "https://example.invalid/dev-parent/-/dev-parent-1.0.0.tgz";
        let prod_child_url = "https://example.invalid/prod-child/-/prod-child-1.0.0.tgz";
        let dev_extra_url = "https://example.invalid/dev-with-extra/-/dev-with-extra-1.0.0.tgz";

        let prod_parent_sha = seed_legacy("prod-parent", prod_parent_url, b"PROD_PARENT").await;
        let dev_child_sha = seed_legacy("dev-child", dev_child_url, b"DEV_CHILD").await;
        let dev_parent_sha = seed_legacy("dev-parent", dev_parent_url, b"DEV_PARENT").await;
        let prod_child_sha = seed_legacy("prod-child", prod_child_url, b"PROD_CHILD").await;
        let dev_extra_sha = seed_legacy("dev-with-extra", dev_extra_url, b"DEV_EXTRA").await;

        let lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/prod-parent": {{
                        "version": "1.0.0",
                        "resolved": "{prod_parent_url}",
                        "shasum": "{prod_parent_sha}"
                    }},
                    "node_modules/prod-parent/node_modules/dev-child": {{
                        "version": "1.0.0",
                        "dev": true,
                        "resolved": "{dev_child_url}",
                        "shasum": "{dev_child_sha}"
                    }},
                    "node_modules/dev-parent": {{
                        "version": "1.0.0",
                        "dev": true,
                        "resolved": "{dev_parent_url}",
                        "shasum": "{dev_parent_sha}"
                    }},
                    "node_modules/dev-parent/node_modules/prod-child": {{
                        "version": "1.0.0",
                        "resolved": "{prod_child_url}",
                        "shasum": "{prod_child_sha}"
                    }},
                    "node_modules/dev-with-extra": {{
                        "version": "1.0.0",
                        "dev": true,
                        "resolved": "{dev_extra_url}",
                        "shasum": "{dev_extra_sha}"
                    }}
                }}
            }}"#
        ))
        .unwrap();

        let ctx = InstallContext {
            cwd: cwd.clone(),
            max_concurrent_downloads: 2,
            max_concurrent_extracts: 2,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        };
        install(&store, &fuse, &lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();

        for rel in [
            "node_modules/prod-parent/index.js",
            "node_modules/prod-parent/node_modules/dev-child/index.js",
            "node_modules/dev-parent/index.js",
            "node_modules/dev-parent/node_modules/prod-child/index.js",
            "node_modules/dev-with-extra/index.js",
        ] {
            assert!(
                fuse.try_read(&cwd.join(rel)).await.unwrap().is_some(),
                "expected readable after full install: {rel}"
            );
        }

        let user_note = cwd.join("node_modules/dev-with-extra/user-note.txt");
        tokio_fs_ext::write(&user_note, b"KEEP_ME").await.unwrap();

        install(
            &store,
            &fuse,
            &lock,
            &InstallOptions {
                omit: vec![OmitType::Dev],
                ..InstallOptions::default()
            },
            &ctx,
        )
        .await
        .unwrap();

        // 1. prod parent survives; nested dev child and its empty node_modules are removed.
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/prod-parent/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"PROD_PARENT"
        );
        assert!(
            fuse.try_read(&cwd.join("node_modules/prod-parent/node_modules/dev-child/index.js"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            tokio_fs_ext::metadata(cwd.join("node_modules/prod-parent/node_modules"))
                .await
                .is_err()
        );

        // 2. dev parent fuse.link removed while nested prod child stays readable.
        assert!(
            fuse.try_read(&cwd.join("node_modules/dev-parent/index.js"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/dev-parent/node_modules/prod-child/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"PROD_CHILD"
        );

        // 3. dev package with user file removes only fuse.link and preserves the user file.
        assert!(
            fuse.try_read(&cwd.join("node_modules/dev-with-extra/index.js"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(tokio_fs_ext::read(&user_note).await.unwrap(), b"KEEP_ME");

        // 4. Reinstalling full dependencies after omit restores dev-with-extra AND keeps user-note.txt.
        install(&store, &fuse, &lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/dev-with-extra/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"DEV_EXTRA"
        );
        assert_eq!(tokio_fs_ext::read(&user_note).await.unwrap(), b"KEEP_ME");

        fuse.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_workspace_link_replaces_registry_supports_nested_pack_and_edits() {
        use crate::archive::{PackFile, gzip};
        use crate::config::Config;

        let base = Path::new("/test_ws_link_switch");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let cwd = base.join("proj");
        let store = Store::new(&Config {
            store_root: store_root.clone(),
            download_retries: 1,
            retry_base_delay_ms: 1,
            ..Config::default()
        });
        let fuse = FuseFs::new(100);

        let demo_v1_url = "https://example.invalid/demo/-/demo-1.0.0.tgz";
        let helper_v1_url = "https://example.invalid/helper/-/helper-1.0.0.tgz";
        let helper_v2_url = "https://example.invalid/helper/-/helper-2.0.0.tgz";
        let scoped_v1_url = "https://example.invalid/util/-/util-1.0.0.tgz";
        let seed_legacy = async |name: &str, url: &str, content: &[u8]| -> String {
            let tgz = gzip(&[PackFile::new("package/index.js", content.to_vec())]).unwrap();
            let sha = sha1_hex(&tgz);
            let path = store.tgz_path(name, url);
            tokio_fs_ext::create_dir_all(path.parent().unwrap())
                .await
                .unwrap();
            tokio_fs_ext::write(&path, &tgz).await.unwrap();
            sha
        };
        let demo_v1_sha = seed_legacy("demo", demo_v1_url, b"REGISTRY_DEMO_V1").await;
        let helper_v1_sha = seed_legacy("helper", helper_v1_url, b"NESTED_HELPER_V1").await;
        let helper_v2_sha = seed_legacy("helper", helper_v2_url, b"NESTED_HELPER_V2").await;
        let scoped_v1_sha = seed_legacy("@s/util", scoped_v1_url, b"SCOPED_UTIL_V1").await;

        let ctx = InstallContext {
            cwd: cwd.clone(),
            max_concurrent_downloads: 1,
            max_concurrent_extracts: 1,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        };

        // Step 1: Install registry demo@1.0.0 with nested dependencies under
        // node_modules/demo/node_modules/{helper,@s/util} and warm FuseFs caches.
        let v1_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/demo": {{
                        "version": "1.0.0",
                        "resolved": "{demo_v1_url}",
                        "shasum": "{demo_v1_sha}"
                    }},
                    "node_modules/demo/node_modules/helper": {{
                        "version": "1.0.0",
                        "resolved": "{helper_v1_url}",
                        "shasum": "{helper_v1_sha}"
                    }},
                    "node_modules/demo/node_modules/@s/util": {{
                        "version": "1.0.0",
                        "resolved": "{scoped_v1_url}",
                        "shasum": "{scoped_v1_sha}"
                    }}
                }}
            }}"#
        ))
        .unwrap();
        install(&store, &fuse, &v1_lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"REGISTRY_DEMO_V1"
        );
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/node_modules/helper/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NESTED_HELPER_V1"
        );
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/node_modules/@s/util/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"SCOPED_UTIL_V1"
        );
        // Preserve user files under stale nested package dirs while pruning fuse.link.
        let nested_user_note = cwd.join("node_modules/demo/node_modules/@s/util/keep.txt");
        tokio_fs_ext::write(&nested_user_note, b"KEEP_NESTED_USER")
            .await
            .unwrap();
        let peer = FuseFs::new(100);
        let nested_helper = cwd.join("node_modules/demo/node_modules/helper/index.js");
        assert_eq!(
            peer.try_read(&nested_helper)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NESTED_HELPER_V1"
        );

        // Step 2: Switch to workspace packages/demo@2.0.0 (even with `.pack` suffix dir name!)
        // and nested `.pack` dependency inside packages/demo/node_modules/helper.
        let ws_dir = cwd.join("packages/demo.pack");
        tokio_fs_ext::create_dir_all(&ws_dir).await.unwrap();
        tokio_fs_ext::write(ws_dir.join("index.js"), b"WORKSPACE_DEMO_V2")
            .await
            .unwrap();
        let v2_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "packages/demo.pack": {{ "version": "2.0.0" }},
                    "node_modules/demo": {{
                        "link": true,
                        "resolved": "packages/demo.pack"
                    }},
                    "packages/demo.pack/node_modules/helper": {{
                        "version": "2.0.0",
                        "resolved": "{helper_v2_url}",
                        "shasum": "{helper_v2_sha}"
                    }}
                }}
            }}"#
        ))
        .unwrap();
        install(&store, &fuse, &v2_lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();

        // The first instance already deleted the old mount. The second install
        // must retire its cached helper even though disk enumeration misses it.
        install(&store, &peer, &v2_lock, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            peer.try_read(&nested_helper)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NESTED_HELPER_V2"
        );

        // Must immediately read workspace v2 instead of stale registry v1,
        // and `.pack` dir name must NOT be misclassified as a pack archive.
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"WORKSPACE_DEMO_V2"
        );
        // Recursive FuseFs hop resolves nested `.pack` inside workspace target
        // (and stale nested `node_modules/demo/node_modules/helper` v1 link was pruned)!
        assert_eq!(
            fuse.try_read(&cwd.join("packages/demo.pack/node_modules/helper/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NESTED_HELPER_V2"
        );
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/node_modules/helper/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NESTED_HELPER_V2"
        );
        // Obsolete scoped nested link was pruned while preserving user files.
        assert!(
            fuse.try_read(&cwd.join("node_modules/demo/node_modules/@s/util/index.js"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            tokio_fs_ext::read(&nested_user_note).await.unwrap(),
            b"KEEP_NESTED_USER"
        );
        let dir_entries = fuse
            .try_read_dir(&cwd.join("node_modules/demo/node_modules/helper"))
            .await
            .unwrap()
            .unwrap();
        assert!(
            dir_entries.iter().all(|e| e
                .path()
                .starts_with(cwd.join("node_modules/demo/node_modules/helper"))),
            "recursive readdir must remap paths to caller virtual location"
        );
        assert!(
            fuse.try_metadata(&cwd.join("node_modules/demo/node_modules/helper/index.js"))
                .await
                .unwrap()
                .unwrap()
                .is_file()
        );

        // Live edit inside workspace directory is visible immediately.
        tokio_fs_ext::write(ws_dir.join("index.js"), b"WORKSPACE_DEMO_V2_EDITED")
            .await
            .unwrap();
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"WORKSPACE_DEMO_V2_EDITED"
        );

        // Fresh FuseFs instance (simulating another tab / clean read) reads `|dir` marker properly.
        let fresh_fuse = FuseFs::new(100);
        assert_eq!(
            fresh_fuse
                .try_read(&cwd.join("node_modules/demo/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"WORKSPACE_DEMO_V2_EDITED"
        );
        fresh_fuse.clear();

        // Hoisting must retire the real workspace child even with a cold cache.
        let mut hoisted = v2_lock.clone();
        let child = hoisted
            .packages
            .remove("packages/demo.pack/node_modules/helper")
            .unwrap();
        hoisted.packages.insert("node_modules/helper".into(), child);
        let extra = ws_dir.join("node_modules/helper/note.txt");
        tokio_fs_ext::write(&extra, b"keep").await.unwrap();
        let other_link = ws_dir.join("node_modules/@other/tool/fuse.link");
        tokio_fs_ext::create_dir_all(other_link.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&other_link, b"/other/store/tool.pack\n")
            .await
            .unwrap();
        fuse.clear();
        install(&store, &fuse, &hoisted, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        fuse.clear();
        assert!(fuse.try_read(&nested_helper).await.unwrap().is_none());
        assert!(
            tokio_fs_ext::metadata(ws_dir.join("node_modules/helper/fuse.link"))
                .await
                .is_err()
        );
        assert_eq!(tokio_fs_ext::read(&extra).await.unwrap(), b"keep");
        assert_eq!(
            tokio_fs_ext::read(&other_link).await.unwrap(),
            b"/other/store/tool.pack\n"
        );
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/helper/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"NESTED_HELPER_V2"
        );

        // Missing workspace link target fails fast WITHOUT pruning existing dev deps.
        let dev_url = "https://example.invalid/dev-keep/-/dev-keep-1.0.0.tgz";
        let dev_sha = seed_legacy("dev-keep", dev_url, b"DEV_KEEP").await;
        let bad_ws_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/dev-keep": {{ "version": "1.0.0", "dev": true, "resolved": "{dev_url}", "shasum": "{dev_sha}" }}
                }}
            }}"#
        ))
        .unwrap();
        install(
            &store,
            &fuse,
            &bad_ws_lock,
            &InstallOptions::default(),
            &ctx,
        )
        .await
        .unwrap();
        let bad_ws_omit = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/demo": {{ "link": true, "resolved": "packages/missing-dir" }},
                    "node_modules/dev-keep": {{ "version": "1.0.0", "dev": true, "resolved": "{dev_url}", "shasum": "{dev_sha}" }}
                }}
            }}"#
        ))
        .unwrap();
        assert!(
            install(
                &store,
                &fuse,
                &bad_ws_omit,
                &InstallOptions {
                    omit: vec![OmitType::Dev],
                    ..InstallOptions::default()
                },
                &ctx
            )
            .await
            .is_err()
        );
        assert!(
            fuse.try_read(&cwd.join("node_modules/dev-keep/index.js"))
                .await
                .unwrap()
                .is_some(),
            "failed workspace target validation must happen before pruning"
        );

        fuse.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_new_pack_with_bundled_child_replaces_old_nested_mount() {
        use crate::archive::{PackFile, gzip};
        use crate::config::Config;
        use serde_json::json;

        let cwd = Path::new("/test_registry_bundled_replacement");
        let _ = tokio_fs_ext::remove_dir_all(cwd).await;
        let store = Store::new(&Config {
            store_root: cwd.join("stores"),
            download_retries: 1,
            ..Default::default()
        });
        let ctx = InstallContext {
            cwd: cwd.to_owned(),
            max_concurrent_downloads: 2,
            max_concurrent_extracts: 2,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        };
        let seed = async |name: &str, version: u8, files: &[PackFile]| {
            let url = format!("https://example.invalid/{name}-{version}.tgz");
            let data = gzip(files).unwrap();
            let path = store.tgz_path(name, &url);
            tokio_fs_ext::create_dir_all(path.parent().unwrap())
                .await
                .unwrap();
            tokio_fs_ext::write(&path, &data).await.unwrap();
            json!({"resolved": url, "shasum": sha1_hex(&data)})
        };
        let first = seed(
            "demo",
            1,
            &[PackFile::new("package/index.js", b"v1".to_vec())],
        )
        .await;
        let helper = seed(
            "helper",
            1,
            &[PackFile::new("package/index.js", b"old".to_vec())],
        )
        .await;
        let second = seed(
            "demo",
            2,
            &[PackFile::new(
                "package/node_modules/helper/index.js",
                b"bundled".to_vec(),
            )],
        )
        .await;
        let lock = |entries| {
            let data = json!({
                "name": "project",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": entries,
            });
            PackageLock::from_json(&data.to_string()).unwrap()
        };
        let v1 = lock(
            json!({"node_modules/demo":first, "node_modules/demo/node_modules/helper":helper}),
        );
        let v2 = lock(json!({"node_modules/demo":second}));
        let fs = FuseFs::new(100);
        let child = cwd.join("node_modules/demo/node_modules/helper");
        install(&store, &fs, &v1, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            fs.try_read(&child.join("index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"old"
        );
        tokio_fs_ext::write(child.join("keep.txt"), b"keep")
            .await
            .unwrap();
        fs.clear();
        install(&store, &fs, &v2, &InstallOptions::default(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            fs.try_read(&child.join("index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"bundled"
        );
        assert_eq!(
            tokio_fs_ext::read(child.join("keep.txt")).await.unwrap(),
            b"keep"
        );
        let _ = tokio_fs_ext::remove_dir_all(cwd).await;
    }

    #[wasm_bindgen_test]
    async fn test_cross_tab_omit_invalidates_memory_cache_and_propagates_lock_error() {
        use crate::archive::{PackFile, gzip};
        use crate::config::Config;
        use crate::project::OpfsProject;
        use wasm_bindgen::JsCast;
        use wasm_bindgen_futures::JsFuture;
        use web_sys::{
            FileSystemDirectoryHandle, FileSystemFileHandle, FileSystemSyncAccessHandle,
        };

        let base = Path::new("/test_cross_tab_omit");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let cwd = base.join("proj");
        let cfg = Config {
            store_root: store_root.clone(),
            download_retries: 1,
            retry_base_delay_ms: 1,
            ..Config::default()
        };

        let proj_a = OpfsProject::new(cfg.clone());
        let proj_b = OpfsProject::new(cfg);
        let prev_a = proj_a.cwd();
        let prev_b = proj_b.cwd();
        proj_a.set_cwd(&cwd);
        proj_b.set_cwd(&cwd);

        let dev_a_url = "https://example.invalid/dev-a/-/dev-a-1.0.0.tgz";
        let dev_b_url = "https://example.invalid/dev-b/-/dev-b-1.0.0.tgz";
        let seed_store = Store::new(&Config {
            store_root: store_root.clone(),
            ..Config::default()
        });
        let mut shas = Vec::new();
        for (name, url, body) in [
            ("dev-a", dev_a_url, b"DEV_A" as &[u8]),
            ("dev-b", dev_b_url, b"DEV_B" as &[u8]),
        ] {
            let tgz = gzip(&[PackFile::new("package/index.js", body.to_vec())]).unwrap();
            shas.push(sha1_hex(&tgz));
            let path = seed_store.tgz_path(name, url);
            tokio_fs_ext::create_dir_all(path.parent().unwrap())
                .await
                .unwrap();
            tokio_fs_ext::write(&path, &tgz).await.unwrap();
        }
        let (dev_a_sha, dev_b_sha) = (&shas[0], &shas[1]);

        let lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/dev-a": {{ "version": "1.0.0", "dev": true, "resolved": "{dev_a_url}", "shasum": "{dev_a_sha}" }},
                    "node_modules/dev-b": {{ "version": "1.0.0", "dev": true, "resolved": "{dev_b_url}", "shasum": "{dev_b_sha}" }}
                }}
            }}"#
        ))
        .unwrap();

        // Full install on A, warm read caches on both A and B.
        proj_a
            .install(&lock, &InstallOptions::default())
            .await
            .unwrap();
        assert_eq!(
            proj_a
                .read("node_modules/dev-a/index.js")
                .await
                .unwrap()
                .as_ref(),
            b"DEV_A"
        );
        assert_eq!(
            proj_b
                .read("node_modules/dev-a/index.js")
                .await
                .unwrap()
                .as_ref(),
            b"DEV_A"
        );
        assert_eq!(
            proj_b
                .read("node_modules/dev-b/index.js")
                .await
                .unwrap()
                .as_ref(),
            b"DEV_B"
        );

        // Lock dev-a/fuse.link with SyncAccessHandle -> omit must fail AND still remove dev-b,
        // while keeping cache coherence (dev-b unreadable, dev-a readable after re-probe).
        let dev_a_dir: FileSystemDirectoryHandle =
            pack::opfs_io::open_dir_handle(&cwd.join("node_modules/dev-a"), false, false)
                .await
                .unwrap();
        let dev_a_file: FileSystemFileHandle =
            JsFuture::from(dev_a_dir.get_file_handle("fuse.link"))
                .await
                .unwrap()
                .unchecked_into();
        let sync_handle: FileSystemSyncAccessHandle =
            JsFuture::from(dev_a_file.create_sync_access_handle())
                .await
                .unwrap()
                .unchecked_into();

        let lock_err = proj_a
            .install(
                &lock,
                &InstallOptions {
                    omit: vec![OmitType::Dev],
                    ..InstallOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(lock_err, OpfsError::Io(_)),
            "expected Io error when fuse.link is locked, got: {lock_err}"
        );
        assert!(
            proj_a.read("node_modules/dev-b/index.js").await.is_err(),
            "partial omit must still invalidate removed dev-b"
        );
        assert_eq!(
            proj_a
                .read("node_modules/dev-a/index.js")
                .await
                .unwrap()
                .as_ref(),
            b"DEV_A",
            "locked dev-a must remain readable after cache eviction"
        );

        sync_handle.close();

        // Retry omit on A now succeeds and removes dev-a.
        proj_a
            .install(
                &lock,
                &InstallOptions {
                    omit: vec![OmitType::Dev],
                    ..InstallOptions::default()
                },
            )
            .await
            .unwrap();
        assert!(proj_a.read("node_modules/dev-a/index.js").await.is_err());

        // B simulates another tab whose memory cache is still warm even though node_modules
        // on disk is now completely removed (is_cold_root_nm == true).
        let omit_err_check = proj_b
            .install(
                &lock,
                &InstallOptions {
                    omit: vec![OmitType::Dev],
                    ..InstallOptions::default()
                },
            )
            .await;
        assert!(omit_err_check.is_ok());
        assert_eq!(
            proj_b
                .read("node_modules/dev-a/index.js")
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound,
            "second tab omit with cold node_modules must still invalidate warm memory cache"
        );
        assert_eq!(
            proj_b
                .read("node_modules/dev-b/index.js")
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        proj_a.set_cwd(&prev_a);
        proj_b.set_cwd(&prev_b);
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_relative_store_and_no_hash_reference_publication() {
        use crate::archive::{PackFile, gzip};
        use crate::{Config, OpfsProject};
        use serde_json::json;

        let root = Path::new("/test_relative_store_ref");
        let project = OpfsProject::new(Config {
            store_root: PathBuf::from("stores"),
            download_retries: 1,
            ..Default::default()
        });
        let previous = project.cwd();
        let _ = project.remove_dir_all(root).await;
        project.create_dir_all(root).await.unwrap();
        project.set_cwd(root);
        let bytes = gzip(&[PackFile::new("package/index.js", b"demo".to_vec())]).unwrap();
        let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes.as_slice()));
        let blob = web_sys::Blob::new_with_u8_array_sequence(&parts).unwrap();
        let url = web_sys::Url::create_object_url_with_blob(&blob).unwrap();
        let data = json!({
            "name": "project", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
            "packages": { "node_modules/demo": { "resolved": url } }
        });
        let lock = PackageLock::from_json(&data.to_string()).unwrap();
        let reference = pack::pack_ref_path(&root.join("stores"), "demo", &url).unwrap();
        let link = root.join("node_modules/demo/fuse.link");
        let file = root.join("node_modules/demo/index.js");
        project.create_dir_all(&reference).await.unwrap();
        let err = project
            .install(&lock, &InstallOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, OpfsError::Io(_)), "{err}");
        assert!(err.to_string().contains(".pack.ref"));
        assert!(tokio_fs_ext::metadata(&link).await.is_err());

        project.remove_dir(&reference).await.unwrap();
        project
            .install(&lock, &InstallOptions::default())
            .await
            .unwrap();
        let target = tokio_fs_ext::read_to_string(&link).await.unwrap();
        let path = Path::new(target.trim());
        assert!(path.starts_with(root.join("stores")));
        assert_eq!(
            tokio_fs_ext::read_to_string(&reference).await.unwrap(),
            target
        );
        // Revoke the download so a cache miss on reinstall is observable.
        web_sys::Url::revoke_object_url(&url).unwrap();
        // Reinstall from a legacy relative reference and check warm eviction.
        project
            .write(
                &reference,
                path.strip_prefix(root).unwrap().to_str().unwrap(),
            )
            .await
            .unwrap();
        project
            .install(&lock, &InstallOptions::default())
            .await
            .unwrap();
        assert_eq!(tokio_fs_ext::read_to_string(&link).await.unwrap(), target);
        assert_eq!(project.read(&file).await.unwrap().as_ref(), b"demo");
        project.remove_file(path).await.unwrap();
        assert_eq!(
            project.read(&file).await.unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        project.set_cwd(previous);
        project.remove_dir_all(root).await.unwrap();
    }

    #[wasm_bindgen_test]
    async fn test_legacy_tgz_migration_requires_hash_and_preserves_tgz_on_io_error() {
        use crate::archive::{PackFile, gzip};
        use crate::config::Config;

        let base = Path::new("/test_legacy_migration_hardening");
        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let store_root = base.join("stores");
        let cwd = base.join("proj");
        let store = Store::new(&Config {
            store_root: store_root.clone(),
            download_retries: 1,
            retry_base_delay_ms: 1,
            ..Config::default()
        });
        let fuse = FuseFs::new(100);
        let ctx = InstallContext {
            cwd: cwd.clone(),
            max_concurrent_downloads: 1,
            max_concurrent_extracts: 1,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        };

        let tgz = gzip(&[PackFile::new("package/index.js", b"FROM_REG_A".to_vec())]).unwrap();
        let tgz_sha1 = sha1_hex(&tgz);
        let url_a = "http://127.0.0.1:1/reg-a/demo/-/demo-1.0.0.tgz";
        let url_b = "http://127.0.0.1:1/reg-b/demo/-/demo-1.0.0.tgz";
        let legacy_tgz = store.tgz_path("demo", url_a);
        assert_eq!(legacy_tgz, store.tgz_path("demo", url_b));

        tokio_fs_ext::create_dir_all(legacy_tgz.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&legacy_tgz, &tgz).await.unwrap();

        // 1. Without integrity/shasum, legacy .tgz from registry A must NOT be bound to registry B.
        let no_hash_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/demo": {{
                        "version": "1.0.0",
                        "resolved": "{url_b}"
                    }}
                }}
            }}"#
        ))
        .unwrap();
        let err = install(
            &store,
            &fuse,
            &no_hash_lock,
            &InstallOptions::default(),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, OpfsError::Network(_)),
            "unverified legacy .tgz must fall back to network instead of cross-registry reuse, got: {err}"
        );
        assert!(
            store.is_cached("demo", url_a).await,
            "legacy .tgz must stay intact when skipped due to missing hash"
        );
        let ref_b = pack::pack_ref_path(&store_root, "demo", url_b).unwrap();
        assert!(
            tokio_fs_ext::metadata(&ref_b).await.is_err(),
            "registry B must not receive a .pack.ref bound to registry A's unverified archive"
        );

        // 2. With a valid hash, a transient OPFS I/O error during pack write must propagate
        //    OpfsError::Io and preserve legacy .tgz (not delete it or fall back to download).
        let expected_fp = archive::integrity_fingerprint(None, Some(&tgz_sha1));
        let hash = archive::sig_md5(expected_fp.as_bytes());
        let target_pack =
            pack::pack_path_for_hash(&store_root, "demo", url_a, &hash[..16]).unwrap();
        tokio_fs_ext::create_dir_all(&target_pack).await.unwrap();

        let verified_lock = PackageLock::from_json(&format!(
            r#"{{
                "name": "proj",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {{
                    "": {{ "name": "proj", "version": "1.0.0" }},
                    "node_modules/demo": {{
                        "version": "1.0.0",
                        "resolved": "{url_a}",
                        "shasum": "{tgz_sha1}"
                    }}
                }}
            }}"#
        ))
        .unwrap();
        let io_err = install(
            &store,
            &fuse,
            &verified_lock,
            &InstallOptions::default(),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(io_err, OpfsError::Io(_)),
            "transient pack write I/O error must propagate without falling back to network, got: {io_err}"
        );
        assert!(
            store.is_cached("demo", url_a).await,
            "legacy .tgz must be preserved on transient PackWriteError::Io"
        );

        // 3. Removing the obstruction lets offline migration succeed immediately and clean up .tgz.
        tokio_fs_ext::remove_dir_all(&target_pack).await.unwrap();
        install(
            &store,
            &fuse,
            &verified_lock,
            &InstallOptions::default(),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            fuse.try_read(&cwd.join("node_modules/demo/index.js"))
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"FROM_REG_A"
        );
        assert!(!store.is_cached("demo", url_a).await);

        fuse.clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }
}
