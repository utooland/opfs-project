//! Central project struct that owns all state.

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use tokio_fs_ext::DirEntry;

use crate::config::Config;
use crate::error::OpfsError;
use crate::fuse_fs::{FuseFs, FuseOutcome, MutationKind, MutationTarget};
use crate::package_lock::PackageLock;
use crate::package_manager::{self, InstallContext, InstallOptions};
use crate::path_util::{absolutize, lexical_normalize};
use crate::store::Store;

/// A directory entry that resolves metadata through its originating project.
///
/// The entry keeps its virtual path. Metadata is fetched on demand, so listing
/// a directory does not require opening every file.
pub struct ProjectDirEntry<'a> {
    project: &'a OpfsProject,
    entry: DirEntry,
}

impl ProjectDirEntry<'_> {
    pub fn path(&self) -> PathBuf {
        self.entry.path()
    }

    pub fn file_name(&self) -> std::ffi::OsString {
        self.entry.file_name()
    }

    pub fn file_type(&self) -> Result<tokio_fs_ext::FileType> {
        self.entry.file_type()
    }

    pub async fn metadata(&self) -> Result<tokio_fs_ext::Metadata> {
        self.project.metadata(self.path()).await
    }
}

impl std::fmt::Debug for ProjectDirEntry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.entry, f)
    }
}

/// The main API entry point for opfs-project.
///
/// Owns all state: caches, config, store, and the current working directory.
/// Instances are typically created once and shared behind an `Arc` or `RwLock`.
pub struct OpfsProject {
    config: Config,
    fuse_fs: FuseFs,
    store: Store,
    max_concurrent_extracts: usize,
    max_in_flight_bytes: usize,
}

impl Default for OpfsProject {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl OpfsProject {
    /// Create a new project with the given config.
    pub fn new(config: Config) -> Self {
        let fuse_fs = FuseFs::new(config.fuse_cache_max_entries);
        let store = Store::new(&config);
        Self {
            config,
            fuse_fs,
            store,
            max_concurrent_extracts: package_manager::DEFAULT_MAX_CONCURRENT_EXTRACTS,
            max_in_flight_bytes: package_manager::DEFAULT_MAX_IN_FLIGHT_BYTES,
        }
    }

    /// Override the maximum number of concurrent package extractions.
    pub fn with_max_concurrent_extracts(mut self, max: usize) -> Self {
        self.max_concurrent_extracts = max.max(1);
        self
    }

    /// Get the maximum number of concurrent package extractions.
    pub fn max_concurrent_extracts(&self) -> usize {
        self.max_concurrent_extracts
    }

    /// Override the soft byte budget shared by downloaded `.tgz` payloads and
    /// active writer staging buffers during install.
    pub fn with_max_in_flight_bytes(mut self, max_bytes: usize) -> Self {
        self.max_in_flight_bytes = max_bytes.max(512 * 1024);
        self
    }

    /// Get the configured in-flight byte budget for install.
    pub fn max_in_flight_bytes(&self) -> usize {
        self.max_in_flight_bytes
    }

    /// Override the maximum byte budget for the compact `.pack` index LRU cache.
    pub fn with_pack_index_cache_max_bytes(self, max_bytes: usize) -> Self {
        self.fuse_fs.set_pack_index_cache_max_bytes(max_bytes);
        self
    }

    // ── cwd ──────────────────────────────────────────────────────────

    /// Set the current working directory.
    pub fn set_cwd(&self, path: impl AsRef<Path>) {
        tokio_fs_ext::set_current_dir(path).expect("failed to set current directory");
    }

    /// Get the current working directory.
    pub fn cwd(&self) -> PathBuf {
        tokio_fs_ext::current_dir().expect("failed to get current directory")
    }

    // ── path preparation ─────────────────────────────────────────────

    fn prepare_path(&self, path: &Path) -> PathBuf {
        absolutize(path, &self.cwd())
    }

    /// Notify the project about an external change to a physical path.
    pub fn invalidate_path(&self, path: impl AsRef<Path>, kind: MutationKind) {
        let cwd = self.cwd();
        let prepared = absolutize(path.as_ref(), &cwd);
        let store_root = absolutize(self.store.root(), &cwd);
        self.fuse_fs.invalidate_path(&prepared, &store_root, kind);
    }

    // ── fuse-aware mutations ─────────────────────────────────────────

    async fn mutate(
        &self,
        path: &Path,
        kind: MutationKind,
        apply: impl AsyncFnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let cwd = lexical_normalize(&self.cwd());
        let prepared = absolutize(path, &cwd);
        self.mutate_prepared(&prepared, &cwd, kind, apply).await
    }

    async fn mutate_prepared(
        &self,
        prepared: &Path,
        cwd: &Path,
        kind: MutationKind,
        apply: impl AsyncFnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let store_root = absolutize(self.store.root(), cwd);
        let target = self
            .fuse_fs
            .resolve_mutation_target(prepared, cwd, self.store.root(), kind)
            .await?;
        match target {
            MutationTarget::Direct => apply(prepared).await?,
            MutationTarget::Routed(path) => {
                apply(&path).await?;
                self.fuse_fs.invalidate_path(&path, &store_root, kind);
            }
        }
        self.fuse_fs.invalidate_path(prepared, &store_root, kind);
        Ok(())
    }

    /// Write file content and invalidate affected caches.
    ///
    /// Writes targeting files through validated workspace `fuse.link` aliases are
    /// routed to the underlying workspace target; attempts to overwrite existing
    /// entries inside immutable `.pack` archives or shared legacy store directories
    /// are rejected with `PermissionDenied` (or `IsADirectory`).
    pub async fn write(&self, path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> Result<()> {
        self.mutate(path.as_ref(), MutationKind::Write, async |path| {
            tokio_fs_ext::write(path, content).await
        })
        .await
    }

    /// Create a directory and invalidate affected caches.
    pub async fn create_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        self.mutate(path.as_ref(), MutationKind::Create, async |path| {
            tokio_fs_ext::create_dir(path).await
        })
        .await
    }

    /// Recursively create directories and invalidate affected caches.
    pub async fn create_dir_all(&self, path: impl AsRef<Path>) -> Result<()> {
        self.mutate(path.as_ref(), MutationKind::Create, async |path| {
            tokio_fs_ext::create_dir_all(path).await
        })
        .await
    }

    /// Copy a file through fuse links using a single working directory snapshot.
    pub async fn copy(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<u64> {
        let cwd = lexical_normalize(&self.cwd());
        let from = absolutize(from.as_ref(), &cwd);
        let to = absolutize(to.as_ref(), &cwd);
        let bytes = self.read_prepared(&from).await?;
        self.mutate_prepared(&to, &cwd, MutationKind::Write, async |path| {
            tokio_fs_ext::write(path, &bytes).await
        })
        .await?;
        Ok(bytes.len() as u64)
    }

    /// Remove a file, rejecting directories with `ErrorKind::IsADirectory`.
    pub async fn remove_file(&self, path: impl AsRef<Path>) -> Result<()> {
        self.mutate(path.as_ref(), MutationKind::Remove, async |path| {
            if tokio_fs_ext::metadata(path).await?.is_dir() {
                return Err(Error::new(
                    ErrorKind::IsADirectory,
                    format!("is a directory: {}", path.display()),
                ));
            }
            tokio_fs_ext::remove_file(path).await
        })
        .await
    }

    /// Remove an empty directory, rejecting files with `ErrorKind::NotADirectory`.
    pub async fn remove_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_directory(path.as_ref(), false).await
    }

    /// Recursively remove a directory tree. Removing a workspace mount leaves its source intact.
    pub async fn remove_dir_all(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_directory(path.as_ref(), true).await
    }

    async fn remove_directory(&self, path: &Path, recursive: bool) -> Result<()> {
        self.mutate(path, MutationKind::Remove, async |path| {
            if !tokio_fs_ext::metadata(path).await?.is_dir() {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    format!("not a directory: {}", path.display()),
                ));
            }
            if recursive {
                tokio_fs_ext::remove_dir_all(path).await
            } else {
                tokio_fs_ext::remove_dir(path).await
            }
        })
        .await
    }

    // ── fuse-aware reads ─────────────────────────────────────────────

    /// Read file content, transparently resolving fuse links.
    pub async fn read(&self, path: impl AsRef<Path>) -> Result<Bytes> {
        self.read_prepared(&self.prepare_path(path.as_ref())).await
    }

    async fn read_prepared(&self, prepared: &Path) -> Result<Bytes> {
        match self.fuse_fs.try_read_outcome_prepared(prepared).await? {
            FuseOutcome::Hit(content) => Ok(content),
            FuseOutcome::DefiniteNotFound => Err(Error::new(
                ErrorKind::NotFound,
                format!("file not found: {}", prepared.display()),
            )),
            FuseOutcome::NotManaged => {
                let raw = tokio_fs_ext::read(prepared).await?;
                Ok(Bytes::from(raw))
            }
        }
    }

    /// Read directory contents, transparently merging fuse-link entries.
    ///
    /// Returns raw `tokio_fs_ext` entries for compatibility. Their own `metadata()`
    /// looks up physical paths. Use `project.metadata(entry.path())` or
    /// [`Self::read_dir_with_metadata`] for virtual files.
    pub async fn read_dir(&self, path: impl AsRef<Path>) -> Result<Vec<DirEntry>> {
        let prepared = self.prepare_path(path.as_ref());

        match self
            .fuse_fs
            .try_read_dir_outcome_prepared(&prepared)
            .await?
        {
            FuseOutcome::Hit(entries) => Ok(entries),
            FuseOutcome::DefiniteNotFound => Err(Error::new(
                ErrorKind::NotFound,
                format!("directory not found: {}", prepared.display()),
            )),
            FuseOutcome::NotManaged => tokio_fs_ext::read_dir(&prepared).await?.collect(),
        }
    }

    /// List entries whose `metadata().await` follows pack and workspace links.
    pub async fn read_dir_with_metadata(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<Vec<ProjectDirEntry<'_>>> {
        Ok(self
            .read_dir(path)
            .await?
            .into_iter()
            .map(|entry| ProjectDirEntry {
                project: self,
                entry,
            })
            .collect())
    }

    /// Get file/directory metadata, transparently resolving fuse links.
    pub async fn metadata(&self, path: impl AsRef<Path>) -> Result<tokio_fs_ext::Metadata> {
        let prepared = self.prepare_path(path.as_ref());

        match self
            .fuse_fs
            .try_metadata_outcome_prepared(&prepared)
            .await?
        {
            FuseOutcome::Hit(meta) => Ok(meta),
            FuseOutcome::DefiniteNotFound => Err(Error::new(
                ErrorKind::NotFound,
                format!("path not found: {}", prepared.display()),
            )),
            FuseOutcome::NotManaged => tokio_fs_ext::metadata(&prepared).await,
        }
    }

    // ── package management ───────────────────────────────────────────

    /// Install packages from a parsed `PackageLock`.
    pub async fn install(
        &self,
        lock: &PackageLock,
        opts: &InstallOptions,
    ) -> std::result::Result<(), OpfsError> {
        let ctx = InstallContext {
            cwd: self.cwd(),
            max_concurrent_downloads: opts
                .max_concurrent_downloads
                .unwrap_or(self.config.max_concurrent_downloads)
                .max(1),
            max_concurrent_extracts: self.max_concurrent_extracts.max(1),
            max_in_flight_bytes: self.max_in_flight_bytes,
        };
        package_manager::install(&self.store, &self.fuse_fs, lock, opts, &ctx).await
    }

    // ── accessors for internal subsystems ─────────────────────────────

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn fuse_fs(&self) -> &FuseFs {
        &self.fuse_fs
    }
}

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_dedicated_worker);
    use super::*;
    use wasm_bindgen_test::*;

    #[wasm_bindgen_test]
    async fn test_read_bundled_node_modules_via_parent_relative_import() {
        use crate::archive::{PackFile, gzip};

        let base = Path::new("/test_read_bundled_node_modules");
        let package_dir = base.join("node_modules/ad-runtime-integration-h5ap");
        let pack_path = base.join("stores/ad-runtime-integration-h5ap-4.26.12.pack");
        let tslib_import_path = package_dir.join(
            "dist/esm/packages/runtime/es/common/request/middleware/../../../../../../node_modules/tslib/tslib.es6.js",
        );
        let eventemitter_import_path = package_dir.join(
            "dist/esm/packages/runtime/es/common/request/middleware/../../../../runtime-shared/node_modules/eventemitter3/index.js",
        );

        let _ = tokio_fs_ext::remove_dir_all(base).await;
        let tgz = gzip(&[
            PackFile::new(
                "package/dist/esm/node_modules/tslib/tslib.es6.js",
                b"export var __awaiter = 1;".to_vec(),
            ),
            PackFile::new(
                "package/dist/esm/packages/runtime/runtime-shared/node_modules/eventemitter3/index.js",
                b"export default EventEmitter;".to_vec(),
            ),
        ])
        .unwrap();
        crate::pack::stream_tgz_to_pack(&tgz, &pack_path, "fp-ad")
            .await
            .unwrap();

        let project = OpfsProject::default();
        project
            .fuse_fs()
            .create_fuse_link(&pack_path, &package_dir)
            .await
            .unwrap();

        let tslib_content = project.read(&tslib_import_path).await.unwrap();
        assert_eq!(&tslib_content[..], b"export var __awaiter = 1;");

        let eventemitter_content = project.read(&eventemitter_import_path).await.unwrap();
        assert_eq!(&eventemitter_content[..], b"export default EventEmitter;");

        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }

    #[wasm_bindgen_test]
    async fn test_project_fs_mutations_and_pack_coherence() {
        let base = Path::new("/test_project_fs_mutations_and_pack_coherence");
        let store_root = base.join("stores");
        let pkg_link = base.join("node_modules/demo-pkg");
        let pack_path = store_root.join("demo-pkg-1.0.0.pack");

        let _ = tokio_fs_ext::remove_dir_all(base).await;
        tokio_fs_ext::create_dir_all(&store_root).await.unwrap();

        let tgz = crate::archive::gzip(&[
            crate::archive::PackFile::new(
                "package/package.json".to_string(),
                br#"{"name":"demo-pkg","version":"1.0.0"}"#.to_vec(),
            ),
            crate::archive::PackFile::new(
                "package/lib/index.js".to_string(),
                b"export const v = 1;".to_vec(),
            ),
        ])
        .unwrap();
        crate::pack::stream_tgz_to_pack(&tgz, &pack_path, "fp-v1")
            .await
            .unwrap();

        let project = OpfsProject::new(Config {
            store_root: store_root.clone(),
            ..Config::default()
        });
        project.set_cwd(base);
        project
            .fuse_fs()
            .create_fuse_link(&pack_path, &pkg_link)
            .await
            .unwrap();

        // metadata succeeds on pack-backed file & subdir
        let file_in_pack = pkg_link.join("lib/index.js");
        let dir_in_pack = pkg_link.join("lib");
        // The link is warm, but the index is still cold. Clear after cancelling
        // the last waiter, then verify the next lookup can load the same pack.
        let mut pending = Box::pin(project.read(&file_in_pack));
        assert!(futures::poll!(&mut pending).is_pending());
        drop(pending);
        project.fuse_fs().clear();
        let file_meta = project.metadata(&file_in_pack).await.unwrap();
        assert!(file_meta.is_file());
        assert_eq!(file_meta.len(), b"export const v = 1;".len() as u64);
        assert!(project.metadata(&dir_in_pack).await.unwrap().is_dir());
        let entries = project.read_dir_with_metadata(&dir_in_pack).await.unwrap();
        let entry = entries
            .iter()
            .find(|e| e.file_name() == "index.js")
            .unwrap();
        assert_eq!(entry.path(), file_in_pack);
        assert!(entry.file_type().unwrap().is_file());
        assert_eq!(entry.metadata().await.unwrap().len(), file_meta.len());

        // copy from pack-backed file to new destination & overwrite destination
        let dst = base.join("copied.js");
        let n = project.copy(&file_in_pack, &dst).await.unwrap();
        assert_eq!(n, b"export const v = 1;".len() as u64);
        assert_eq!(
            &project.read(&dst).await.unwrap()[..],
            b"export const v = 1;"
        );

        // extra file under a pack-backed package dir invalidates negative/extra cache immediately
        // (note: `.pack` entries themselves are pack-first by design)
        let extra_file = pkg_link.join("extra/patch.js");
        let extra_bytes = b"export const extra = 42;";
        assert!(project.metadata(&extra_file).await.is_err());
        project
            .create_dir_all(extra_file.parent().unwrap())
            .await
            .unwrap();
        project.write(&extra_file, extra_bytes).await.unwrap();
        assert_eq!(&project.read(&extra_file).await.unwrap()[..], extra_bytes);
        assert_eq!(
            project.metadata(&extra_file).await.unwrap().len(),
            extra_bytes.len() as u64
        );

        // overwrite copy from extra file updates destination cleanly
        let n2 = project.copy(&extra_file, &dst).await.unwrap();
        assert_eq!(n2, extra_bytes.len() as u64);
        assert_eq!(&project.read(&dst).await.unwrap()[..], extra_bytes);

        // negative cache invalidated by create_dir / create_dir_all / write
        let missing_dir = base.join("sub");
        let nested_dir = missing_dir.join("a/b");
        assert!(project.metadata(&missing_dir).await.is_err());
        project.create_dir(&missing_dir).await.unwrap();
        assert!(project.metadata(&missing_dir).await.unwrap().is_dir());
        assert!(project.metadata(&nested_dir).await.is_err());
        project.create_dir_all(&nested_dir).await.unwrap();
        assert!(project.metadata(&nested_dir).await.unwrap().is_dir());

        let nested_file = nested_dir.join("note.txt");
        assert!(project.read(&nested_file).await.is_err());
        project.write(&nested_file, b"hello").await.unwrap();
        assert_eq!(&project.read(&nested_file).await.unwrap()[..], b"hello");

        // remove_file / remove_dir / remove_dir_all invalidate positive cache
        project.remove_file(&nested_file).await.unwrap();
        assert!(project.metadata(&nested_file).await.is_err());
        project.remove_dir(&nested_dir).await.unwrap();
        assert!(project.metadata(&nested_dir).await.is_err());
        project.remove_dir_all(&missing_dir).await.unwrap();
        assert!(project.metadata(&missing_dir).await.is_err());

        // removing extra file invalidates its visibility while pack entry remains intact
        project.remove_file(&extra_file).await.unwrap();
        assert!(project.metadata(&extra_file).await.is_err());
        assert_eq!(
            &project.read(&file_in_pack).await.unwrap()[..],
            b"export const v = 1;"
        );

        // A missing archive leaves local extras readable. A corrupt archive
        // must still report the integrity error even if extras exist.
        project.write(&extra_file, extra_bytes).await.unwrap();
        project.write(&pack_path, b"broken").await.unwrap();
        assert_eq!(
            project.read(&extra_file).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        project.remove_dir_all(&store_root).await.unwrap();
        project.fuse_fs().clear();
        assert_eq!(
            project.read(&extra_file).await.unwrap().as_ref(),
            extra_bytes
        );
        assert_eq!(
            project.metadata(&extra_file).await.unwrap().len(),
            extra_bytes.len() as u64
        );
        let local = project.read_dir(&pkg_link).await.unwrap();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].file_name(), "extra");
        assert_eq!(
            project.read(&file_in_pack).await.unwrap_err().kind(),
            ErrorKind::NotFound
        );
        project.remove_dir_all(base).await.unwrap();
        assert!(project.metadata(&pkg_link).await.is_err());
    }

    #[wasm_bindgen_test]
    async fn test_copy_uses_initial_cwd_for_destination_and_alias_routing() {
        let project = OpfsProject::default();
        let prev = project.cwd();
        let root = Path::new("/test_copy_cwd");
        let _ = project.remove_dir_all(root).await;
        let other = root.join("other");
        let source = root.join("packages/demo");
        let alias = root.join("node_modules/demo");
        project.create_dir_all(&other).await.unwrap();
        project.create_dir_all(&source).await.unwrap();
        project
            .fuse_fs()
            .create_fuse_link(&source, &alias)
            .await
            .unwrap();
        project.write(root.join("src"), b"copied").await.unwrap();
        for dst in ["dest", "node_modules/demo/index.js"] {
            project.set_cwd(root);
            let unrelated = other.join(dst);
            project
                .create_dir_all(unrelated.parent().unwrap())
                .await
                .unwrap();
            project.write(&unrelated, b"keep").await.unwrap();
            let mut copy = Box::pin(project.copy("src", dst));
            assert!(futures::poll!(&mut copy).is_pending());
            project.set_cwd(&other);
            assert_eq!(copy.await.unwrap(), 6);
            assert_eq!(project.read(unrelated).await.unwrap().as_ref(), b"keep");
            assert_eq!(
                project.read(root.join(dst)).await.unwrap().as_ref(),
                b"copied"
            );
        }
        assert_eq!(
            project
                .read(source.join("index.js"))
                .await
                .unwrap()
                .as_ref(),
            b"copied"
        );
        project.set_cwd(prev);
        project.remove_dir_all(root).await.unwrap();
    }

    #[wasm_bindgen_test]
    async fn test_workspace_alias_write_routing_readonly_guards_and_remove_entry_kinds() {
        let base = Path::new("/test_ws_alias_write_and_remove_kinds");
        let _ = tokio_fs_ext::remove_dir_all(base).await;

        let cwd = base.join("proj");
        let store_root = base.join("stores");
        let ws_dir = cwd.join("packages/demo");
        let ws_link = cwd.join("node_modules/demo");
        let pack_path = store_root.join("ro/-/ro-1.0.0.pack");
        let pack_link = cwd.join("node_modules/ro");
        let legacy_dir = store_root.join("legacy/-/legacy-1.0.0");
        let legacy_link = cwd.join("node_modules/legacy");

        tokio_fs_ext::create_dir_all(&ws_dir).await.unwrap();
        tokio_fs_ext::write(ws_dir.join("index.js"), b"old")
            .await
            .unwrap();
        tokio_fs_ext::create_dir_all(&ws_link).await.unwrap();
        tokio_fs_ext::write(
            ws_link.join("fuse.link"),
            format!("{}|dir\n", ws_dir.display()),
        )
        .await
        .unwrap();

        let tgz = crate::archive::gzip(&[crate::archive::PackFile::new(
            "package/index.js",
            b"PACK_RO".to_vec(),
        )])
        .unwrap();
        crate::pack::stream_tgz_to_pack(&tgz, &pack_path, "fp-ro")
            .await
            .unwrap();
        tokio_fs_ext::create_dir_all(&pack_link).await.unwrap();
        tokio_fs_ext::write(
            pack_link.join("fuse.link"),
            format!("{}\n", pack_path.display()),
        )
        .await
        .unwrap();

        tokio_fs_ext::create_dir_all(&legacy_dir).await.unwrap();
        tokio_fs_ext::write(legacy_dir.join("index.js"), b"LEGACY_RO")
            .await
            .unwrap();
        tokio_fs_ext::create_dir_all(&legacy_link).await.unwrap();
        tokio_fs_ext::write(
            legacy_link.join("fuse.link"),
            format!("{}|dir\n", legacy_dir.display()),
        )
        .await
        .unwrap();

        let project = OpfsProject::new(Config {
            store_root: store_root.clone(),
            ..Config::default()
        });
        let prev_cwd = project.cwd();
        project.set_cwd(&cwd);

        // 1. Writing through workspace alias updates underlying workspace file so both paths see "new".
        assert_eq!(
            &project.read("node_modules/demo/index.js").await.unwrap()[..],
            b"old"
        );
        project
            .write("node_modules/demo/index.js", b"new")
            .await
            .unwrap();
        assert_eq!(
            &project.read("node_modules/demo/index.js").await.unwrap()[..],
            b"new"
        );
        assert_eq!(
            &project.read("packages/demo/index.js").await.unwrap()[..],
            b"new"
        );
        let entries = project.read_dir_with_metadata(&ws_link).await.unwrap();
        let entry = entries
            .iter()
            .find(|e| e.file_name() == "index.js")
            .unwrap();
        assert_eq!(entry.path(), ws_link.join("index.js"));
        assert_eq!(entry.metadata().await.unwrap().len(), 3);
        // No shadowed duplicate should exist inside physical `node_modules/demo/index.js`.
        assert!(
            tokio_fs_ext::metadata(ws_link.join("index.js"))
                .await
                .is_err()
        );

        // copy() through workspace alias also routes coherently.
        project.write("src.txt", b"copied-into-ws").await.unwrap();
        project
            .copy("src.txt", "node_modules/demo/index.js")
            .await
            .unwrap();
        assert_eq!(
            &project.read("packages/demo/index.js").await.unwrap()[..],
            b"copied-into-ws"
        );
        assert_eq!(
            &project.read("node_modules/demo/index.js").await.unwrap()[..],
            b"copied-into-ws"
        );

        // 2. Overwriting existing entries inside immutable `.pack` or shared legacy store is rejected.
        let pack_err = project
            .write("node_modules/ro/index.js", b"hijack")
            .await
            .unwrap_err();
        assert_eq!(pack_err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            &project.read("node_modules/ro/index.js").await.unwrap()[..],
            b"PACK_RO"
        );

        let legacy_err = project
            .write("node_modules/legacy/index.js", b"hijack")
            .await
            .unwrap_err();
        assert_eq!(legacy_err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            tokio_fs_ext::read(legacy_dir.join("index.js"))
                .await
                .unwrap(),
            b"LEGACY_RO"
        );

        // 3. Removal entry-kind validation: remove_dir* rejects regular files; remove_file rejects dirs.
        project.write("a.txt", b"a").await.unwrap();
        project.write("b.txt", b"b").await.unwrap();
        project.create_dir("dir").await.unwrap();
        project.write("dir/keep.txt", b"k").await.unwrap();

        assert_eq!(
            project.remove_dir("a.txt").await.unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            project.remove_dir_all("b.txt").await.unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            project.remove_file("dir").await.unwrap_err().kind(),
            ErrorKind::IsADirectory
        );

        // Original files and directory contents must remain completely intact.
        assert_eq!(&project.read("a.txt").await.unwrap()[..], b"a");
        assert_eq!(&project.read("b.txt").await.unwrap()[..], b"b");
        assert_eq!(&project.read("dir/keep.txt").await.unwrap()[..], b"k");

        // All descendant mutations reach the same workspace path. The mount
        // point and its fuse.link still belong to the physical projection.
        let sub = ws_link.join("src");
        project.create_dir(&sub).await.unwrap();
        project.create_dir_all(sub.join("lib/deep")).await.unwrap();
        let file = sub.join("lib/deep/new.js");
        project.write(&file, b"new").await.unwrap();
        assert_eq!(
            project
                .read(ws_dir.join("src/lib/deep/new.js"))
                .await
                .unwrap()
                .as_ref(),
            b"new"
        );
        assert!(tokio_fs_ext::metadata(&sub).await.is_err());
        project.remove_file(&file).await.unwrap();
        assert!(project.read(&file).await.is_err());
        project.remove_dir(sub.join("lib/deep")).await.unwrap();
        project.remove_dir_all(&sub).await.unwrap();
        assert!(tokio_fs_ext::metadata(ws_dir.join("src")).await.is_err());
        let note = ws_link.join("local-note.txt");
        tokio_fs_ext::write(&note, b"local").await.unwrap();
        project.invalidate_path(&note, MutationKind::Create);
        assert_eq!(project.read(&note).await.unwrap().as_ref(), b"local");
        project.remove_file(&note).await.unwrap();
        assert!(project.read(&note).await.is_err());
        project.remove_dir_all(&ws_link).await.unwrap();
        assert_eq!(
            project
                .read(ws_dir.join("index.js"))
                .await
                .unwrap()
                .as_ref(),
            b"copied-into-ws"
        );
        assert!(project.read(ws_link.join("index.js")).await.is_err());

        project.set_cwd(&prev_cwd);
        project.fuse_fs().clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }
}
