//! Per-project ownership of fuse links. Keep the last published targets until
//! the replacement set is complete, including when a worker exits mid-install.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use futures::channel::oneshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, future_to_promise, spawn_local};

use crate::fuse_fs::FuseLink;
use crate::pack::PackStamp;
use crate::pack::opfs_io::{opfs_err, write_with_parents};
use crate::path_util::{absolutize, is_valid_lockfile_target, lexical_normalize};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_namespace = ["navigator", "locks"], js_name = request)]
    fn request_lock(
        name: &str,
        options: &js_sys::Object,
        callback: &js_sys::Function,
    ) -> Result<js_sys::Promise, JsValue>;
}

fn project_id(cwd: &Path) -> String {
    format!("{:x}", Sha256::digest(cwd.as_os_str().as_encoded_bytes()))
}

/// Installs in a workspace and its parent can publish the same physical
/// link. Take shared locks on ancestors and an exclusive one at cwd, always
/// from the root down. Siblings can still install concurrently.
pub(crate) async fn lock_project(cwd: &Path) -> io::Result<Vec<oneshot::Sender<()>>> {
    let roots: Vec<_> = cwd.ancestors().collect();
    let mut guards = Vec::with_capacity(roots.len());
    for root in roots.into_iter().rev() {
        let mode = if root == cwd { "exclusive" } else { "shared" };
        guards.push(lock_root(root, mode).await?);
    }
    Ok(guards)
}

// Dropping the sender resolves the callback's promise, even on cancellation.
async fn lock_root(cwd: &Path, mode: &str) -> io::Result<oneshot::Sender<()>> {
    let (grant, acquired) = oneshot::channel();
    let callback = Closure::once(move || {
        let (guard, released) = oneshot::channel::<()>();
        let _ = grant.send(guard);
        future_to_promise(async move {
            let _ = released.await;
            Ok(JsValue::UNDEFINED)
        })
    });
    let name = format!("opfs-project:install:{}", project_id(cwd));
    let options = js_sys::Object::new();
    js_sys::Reflect::set(&options, &"mode".into(), &mode.into()).map_err(opfs_err)?;
    let request =
        request_lock(&name, &options, callback.as_ref().unchecked_ref()).map_err(opfs_err)?;
    // The browser may still call us after the queued Rust future is dropped.
    spawn_local(async move {
        let _ = JsFuture::from(request).await;
        drop(callback);
    });
    acquired
        .await
        .map_err(|_| io::Error::other("project install lock request rejected"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Mount {
    Pack(PathBuf),
    Workspace(PathBuf),
}

impl Mount {
    pub(crate) async fn read(dst: &Path) -> io::Result<Option<Self>> {
        let content = match tokio_fs_ext::read_to_string(dst.join("fuse.link")).await {
            Ok(content) => content,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let Some((link, pack)) = FuseLink::parse_with_kind(&content) else {
            return Ok(None);
        };
        if pack {
            Ok(Some(Self::Pack(link.target_dir)))
        } else if content
            .lines()
            .next()
            .is_some_and(|line| line.trim_end().ends_with("|dir"))
        {
            Ok(Some(Self::Workspace(link.target_dir)))
        } else {
            // Untagged extracted store directories are legacy read-only links.
            Ok(None)
        }
    }

    pub(crate) async fn matches(&self, dst: &Path) -> io::Result<bool> {
        Ok(Self::read(dst).await?.as_ref() == Some(self))
    }

    fn valid(&self, store: &Path, cwd: &Path, dst: &Path) -> bool {
        match self {
            Self::Pack(path) => lexical_normalize(path).starts_with(store),
            Self::Workspace(path) => {
                let target = lexical_normalize(path);
                target == *path
                    && target.starts_with(cwd)
                    && target != cwd
                    && !target.starts_with(dst)
                    && !dst.starts_with(&target)
            }
        }
    }
}

pub(crate) type Mounts = BTreeMap<String, Mount>;
pub(crate) type PackStamps = BTreeMap<PathBuf, PackStamp>;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Inventory {
    pub(crate) installed: Mounts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) verified: PackStamps,
    #[serde(skip)]
    pub(crate) registry_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<Mounts>,
}

fn record_path(store: &Path, cwd: &Path, version: u8) -> PathBuf {
    store
        .join(".opfs-project")
        .join(format!("{}.mounts-v{version}.json", project_id(cwd)))
}

async fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match tokio_fs_ext::read(path).await {
        // A failed first createWritable may have created an empty file.
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid mount record {}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl Inventory {
    pub(crate) async fn load(store: &Path, cwd: &Path) -> io::Result<Option<Self>> {
        if let Some(record) = read_record(&record_path(store, cwd, 2)).await? {
            return Ok(Some(record));
        }
        let legacy = read_record::<BTreeMap<String, PathBuf>>(&record_path(store, cwd, 1)).await?;
        Ok(legacy.map(|packs| Self {
            registry_only: true,
            verified: PackStamps::new(),
            installed: packs
                .into_iter()
                .map(|(key, path)| (key, Mount::Pack(path)))
                .collect(),
            pending: None,
        }))
    }

    pub(crate) fn desired(&self) -> &Mounts {
        self.pending.as_ref().unwrap_or(&self.installed)
    }

    async fn save(&self, store: &Path, cwd: &Path) -> io::Result<()> {
        let path = record_path(store, cwd, 2);
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        write_with_parents(&path, &bytes).await
    }

    /// Reconcile an interrupted publish against disk before replacing its
    /// intent. A failed replacement can leave either version at a given path.
    pub(crate) async fn begin(&mut self, store: &Path, cwd: &Path, next: Mounts) -> io::Result<()> {
        if let Some(pending) = self.pending.take() {
            for (name, mount) in pending {
                if !is_valid_lockfile_target(&name) || self.installed.get(&name) == Some(&mount) {
                    continue;
                }
                let dst = cwd.join(&name);
                if mount.valid(store, cwd, &dst) && mount.matches(&dst).await? {
                    self.installed.insert(name, mount);
                }
            }
        } else if self.installed == next {
            return Ok(());
        }
        self.pending = Some(next);
        self.save(store, cwd).await
    }

    pub(crate) async fn commit(
        mut self,
        store: &Path,
        cwd: &Path,
        verified: PackStamps,
    ) -> io::Result<()> {
        if let Some(next) = self.pending.take() {
            self.installed = next;
            self.verified = verified;
            return self.save(store, cwd).await;
        }
        // The mounts are already committed. A failed hint refresh should
        // only cost a full scan on the next install.
        if self.verified != verified {
            self.verified = verified;
            let _ = self.save(store, cwd).await;
        }
        Ok(())
    }

    fn claims(&self, name: &str, mount: &Mount) -> bool {
        self.installed.get(name) == Some(mount)
            || self.pending.as_ref().and_then(|next| next.get(name)) == Some(mount)
    }

    /// A shared store can have more than one project claiming the very same
    /// physical link. Cache other records for this reconciliation pass only.
    pub(crate) async fn retired(
        &self,
        store: &Path,
        cwd: &Path,
        active: &HashSet<PathBuf>,
    ) -> io::Result<Vec<(PathBuf, &Mount)>> {
        if self.pending.is_none() {
            return Ok(Vec::new());
        }
        let mut retired = Vec::new();
        let mut others = HashMap::new();
        'links: for (name, mount) in &self.installed {
            if !is_valid_lockfile_target(name) {
                continue;
            }
            let dst = cwd.join(name);
            if active.contains(&dst) || !mount.valid(store, cwd, &dst) {
                continue;
            }
            for (root, key) in project_candidates(&dst) {
                if root == cwd {
                    continue;
                }
                if !others.contains_key(root) {
                    others.insert(root.to_owned(), Self::load(store, root).await?);
                }
                if others[root]
                    .as_ref()
                    .is_some_and(|record| record.claims(key, mount))
                {
                    continue 'links;
                }
            }
            retired.push((dst, mount));
        }
        Ok(retired)
    }
}

fn project_candidates(dst: &Path) -> impl Iterator<Item = (&Path, &str)> {
    dst.ancestors().skip(1).filter_map(move |root| {
        let name = dst.strip_prefix(root).ok()?.to_str()?;
        is_valid_lockfile_target(name).then_some((root, name))
    })
}

pub(crate) fn in_relative_store(dst: &Path, target: &Path, store: &Path) -> bool {
    !store.has_root()
        && project_candidates(dst).any(|(root, _)| target.starts_with(absolutize(store, root)))
}

/// Recover a workspace alias in a fresh instance, even after changing cwd.
/// Store-relative configurations are relative to the installing project.
pub(crate) async fn workspace_owner(
    dst: &Path,
    target: &Path,
    configured_store: &Path,
) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let mount = Mount::Workspace(target.to_owned());
    for (root, name) in project_candidates(dst) {
        let store = absolutize(configured_store, root);
        if !mount.valid(&store, root, dst) || target.starts_with(&store) {
            continue;
        }
        if let Some(record) = read_record::<Inventory>(&record_path(&store, root, 2)).await?
            && record.claims(name, &mount)
            && mount.matches(dst).await?
        {
            return Ok(Some((root.to_owned(), store)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wasm_bindgen_test::*;
    use wasmtimer::tokio::timeout;

    #[wasm_bindgen_test]
    async fn cancelling_a_queued_lock_releases_it_and_does_not_block_siblings() {
        let cwd = Path::new("/mount-lock/app");
        let held = lock_project(cwd).await.unwrap();
        let other = Path::new("/mount-lock/other");
        let sibling = timeout(Duration::from_secs(5), lock_project(other))
            .await
            .unwrap()
            .unwrap();
        // Queue directly behind the held exclusive lock, then drop the waiter.
        let mut queued = Box::pin(lock_root(cwd, "exclusive"));
        assert!(futures::poll!(&mut queued).is_pending());
        drop(queued);
        assert!(
            timeout(Duration::from_millis(30), lock_project(&cwd.join("child")))
                .await
                .is_err()
        );
        drop(held);
        let acquired = timeout(Duration::from_secs(5), lock_project(cwd))
            .await
            .unwrap()
            .unwrap();
        drop((acquired, sibling));
    }

    #[wasm_bindgen_test]
    async fn registry_only_v1_inventory_is_upgraded_on_change() {
        let cwd = Path::new("/mount-upgrade");
        let store = cwd.join("stores");
        let _ = tokio_fs_ext::remove_dir_all(cwd).await;
        tokio_fs_ext::create_dir_all(store.join(".opfs-project"))
            .await
            .unwrap();
        let pack = store.join("demo.pack");
        let old = serde_json::json!({"node_modules/demo": pack});
        tokio_fs_ext::write(record_path(&store, cwd, 1), old.to_string())
            .await
            .unwrap();
        let mut record = Inventory::load(&store, cwd).await.unwrap().unwrap();
        assert_eq!(record.installed["node_modules/demo"], Mount::Pack(pack));
        record.begin(&store, cwd, Mounts::new()).await.unwrap();
        record.commit(&store, cwd, PackStamps::new()).await.unwrap();
        let empty = Inventory::load(&store, cwd).await.unwrap().unwrap();
        assert!(empty.installed.is_empty() && empty.pending.is_none());
        let _ = tokio_fs_ext::remove_dir_all(cwd).await;
    }
}
