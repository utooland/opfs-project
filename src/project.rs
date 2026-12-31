//! Central project struct that owns all state.

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use tokio_fs_ext::DirEntry;

use crate::config::Config;
use crate::error::OpfsError;
use crate::fuse_fs::{FuseFs, FuseOutcome, MutationKind, WriteTarget};
use crate::package_lock::PackageLock;
use crate::package_manager::{self, InstallContext, InstallOptions};
use crate::path_util::absolutize;
use crate::store::Store;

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

    // ── cache invalidation ───────────────────────────────────────────

    fn invalidate_prepared(&self, prepared: &Path, kind: MutationKind) {
        let store_root = self.prepare_path(self.store.root());
        self.fuse_fs.invalidate_path(prepared, &store_root, kind);
    }

    /// Notify `OpfsProject` that an external mutation occurred at `path`
    /// so fuse-link, negative, pack, and handle caches stay coherent.
    pub fn invalidate_path(&self, path: impl AsRef<Path>, kind: MutationKind) {
        let prepared = self.prepare_path(path.as_ref());
        self.invalidate_prepared(&prepared, kind);
    }

    // ── fuse-aware mutations ─────────────────────────────────────────

    /// Write file content and invalidate affected caches.
    ///
    /// Writes targeting files through validated workspace `fuse.link` aliases are
    /// routed to the underlying workspace target; attempts to overwrite existing
    /// entries inside immutable `.pack` archives or shared legacy store directories
    /// are rejected with `PermissionDenied` (or `IsADirectory`).
    pub async fn write(&self, path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> Result<()> {
        let prepared = self.prepare_path(path.as_ref());
        let cwd = crate::path_util::lexical_normalize(&self.cwd());
        let store_root = self.prepare_path(self.store.root());
        match self
            .fuse_fs
            .resolve_write_target(&prepared, &cwd, &store_root)
            .await?
        {
            WriteTarget::Direct => {
                tokio_fs_ext::write(&prepared, content).await?;
                self.invalidate_prepared(&prepared, MutationKind::Write);
            }
            WriteTarget::Routed(target_path) => {
                tokio_fs_ext::write(&target_path, content).await?;
                self.invalidate_prepared(&target_path, MutationKind::Write);
                self.invalidate_prepared(&prepared, MutationKind::Write);
            }
        }
        Ok(())
    }

    /// Create a directory and invalidate affected caches.
    pub async fn create_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        let prepared = self.prepare_path(path.as_ref());
        tokio_fs_ext::create_dir(&prepared).await?;
        self.invalidate_prepared(&prepared, MutationKind::Create);
        Ok(())
    }

    /// Recursively create directories and invalidate affected caches.
    pub async fn create_dir_all(&self, path: impl AsRef<Path>) -> Result<()> {
        let prepared = self.prepare_path(path.as_ref());
        tokio_fs_ext::create_dir_all(&prepared).await?;
        self.invalidate_prepared(&prepared, MutationKind::Create);
        Ok(())
    }

    /// Copy a file, reading the source transparently through fuse links / `.pack`
    /// archives and invalidating caches for the destination.
    pub async fn copy(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<u64> {
        let bytes = self.read(from).await?;
        self.write(to, &bytes).await?;
        Ok(bytes.len() as u64)
    }

    /// Remove a file and invalidate affected caches.
    ///
    /// Rejects directories with `ErrorKind::IsADirectory` instead of removing them.
    pub async fn remove_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let prepared = self.prepare_path(path.as_ref());
        if let Ok(meta) = tokio_fs_ext::metadata(&prepared).await
            && meta.is_dir()
        {
            return Err(Error::new(
                ErrorKind::IsADirectory,
                format!("is a directory: {}", prepared.display()),
            ));
        }
        tokio_fs_ext::remove_file(&prepared).await?;
        self.invalidate_prepared(&prepared, MutationKind::Remove);
        Ok(())
    }

    /// Remove an empty directory and invalidate affected caches.
    ///
    /// Rejects non-directories with `ErrorKind::NotADirectory` instead of removing files.
    pub async fn remove_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        let prepared = self.prepare_path(path.as_ref());
        if let Ok(meta) = tokio_fs_ext::metadata(&prepared).await
            && !meta.is_dir()
        {
            return Err(Error::new(
                ErrorKind::NotADirectory,
                format!("not a directory: {}", prepared.display()),
            ));
        }
        tokio_fs_ext::remove_dir(&prepared).await?;
        self.invalidate_prepared(&prepared, MutationKind::Remove);
        Ok(())
    }

    /// Recursively remove a directory tree and invalidate affected caches.
    ///
    /// Rejects non-directories with `ErrorKind::NotADirectory` instead of removing files.
    pub async fn remove_dir_all(&self, path: impl AsRef<Path>) -> Result<()> {
        let prepared = self.prepare_path(path.as_ref());
        if let Ok(meta) = tokio_fs_ext::metadata(&prepared).await
            && !meta.is_dir()
        {
            return Err(Error::new(
                ErrorKind::NotADirectory,
                format!("not a directory: {}", prepared.display()),
            ));
        }
        tokio_fs_ext::remove_dir_all(&prepared).await?;
        self.invalidate_prepared(&prepared, MutationKind::Remove);
        Ok(())
    }

    // ── fuse-aware reads ─────────────────────────────────────────────

    /// Read file content, transparently resolving fuse links.
    pub async fn read(&self, path: impl AsRef<Path>) -> Result<Bytes> {
        let prepared = self.prepare_path(path.as_ref());

        match self.fuse_fs.try_read_outcome_prepared(&prepared).await? {
            FuseOutcome::Hit(content) => Ok(content),
            FuseOutcome::DefiniteNotFound => Err(Error::new(
                ErrorKind::NotFound,
                format!("file not found: {}", prepared.display()),
            )),
            FuseOutcome::NotManaged => {
                let raw = tokio_fs_ext::read(&prepared).await?;
                Ok(Bytes::from(raw))
            }
        }
    }

    /// Read directory contents, transparently merging fuse-link entries.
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

        project.remove_dir_all(base).await.unwrap();
        assert!(project.metadata(&pkg_link).await.is_err());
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

        project.set_cwd(&prev_cwd);
        project.fuse_fs().clear();
        let _ = tokio_fs_ext::remove_dir_all(base).await;
    }
}
