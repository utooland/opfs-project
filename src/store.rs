//! Tgz store — download, verify integrity, and persist to OPFS.

use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::archive;
use crate::config::Config;
use crate::error::OpfsError;
use crate::path_util::{absolutize, is_valid_package_name};

/// Manages the tgz file store on OPFS.
pub struct Store {
    root: PathBuf,
    retries: u32,
    retry_base_delay_ms: u64,
}

impl Store {
    pub fn new(config: &Config) -> Self {
        Self {
            root: config.store_root.clone(),
            retries: config.download_retries,
            retry_base_delay_ms: config.retry_base_delay_ms,
        }
    }

    /// Return the store root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a relative store once per install, using the same cwd as the lock targets.
    pub(crate) fn at_cwd(&self, cwd: &Path) -> Self {
        Self {
            root: absolutize(&self.root, cwd),
            ..*self
        }
    }

    pub(crate) fn download_retries(&self) -> u32 {
        self.retries
    }

    pub(crate) fn retry_base_delay_ms(&self) -> u64 {
        self.retry_base_delay_ms
    }

    /// Compute the OPFS path where a package tgz is stored.
    ///
    /// Invalid or traversal package names are confined inside `self.root` under
    /// an `_invalid/<hash>` directory so direct callers can never escape the store.
    pub fn tgz_path(&self, name: &str, tgz_url: &str) -> PathBuf {
        let raw_file_name = tgz_url.rsplit('/').next().unwrap_or("package.tgz");
        let file_name = if raw_file_name.is_empty()
            || raw_file_name == "."
            || raw_file_name == ".."
            || raw_file_name.contains('\\')
            || raw_file_name.chars().any(char::is_control)
        {
            "package.tgz"
        } else {
            raw_file_name
        };

        if is_valid_package_name(name) {
            self.root.join(name).join("-").join(file_name)
        } else {
            let digest = archive::sig_md5(name.as_bytes());
            self.root
                .join("_invalid")
                .join(&digest[..16])
                .join("-")
                .join(file_name)
        }
    }

    /// Check whether a legacy `.tgz` file for a package is already on disk.
    pub async fn is_cached(&self, name: &str, tgz_url: &str) -> bool {
        let path = self.tgz_path(name, tgz_url);
        tokio_fs_ext::metadata(&path)
            .await
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    }

    /// Download and verify a tgz once without persisting or internal retry.
    /// Callers drive retry policy from a single outer loop to avoid 3x3 amplification.
    pub(crate) async fn download_tgz_once(
        &self,
        name: &str,
        version: &str,
        tgz_url: &str,
        integrity: Option<&str>,
        shasum: Option<&str>,
    ) -> Result<Bytes, OpfsError> {
        let bytes = self.download_once(tgz_url).await?;
        if archive::verify_integrity(&bytes, integrity, shasum).is_failed() {
            return Err(OpfsError::IntegrityFailed {
                package: name.to_string(),
                version: version.to_string(),
            });
        }
        Ok(bytes)
    }

    // ── private ──────────────────────────────────────────────────────

    async fn download_once(&self, url: &str) -> Result<Bytes, OpfsError> {
        let resp = reqwest::get(url).await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(OpfsError::Http {
                status: status.as_u16(),
                url: url.to_string(),
            });
        }
        let bytes = resp.bytes().await?;
        if bytes.is_empty() {
            return Err(OpfsError::Other(format!("empty response body for {url}")));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_dedicated_worker);

    use std::io::ErrorKind;
    use std::path::Path;

    use wasm_bindgen_test::*;

    use super::Store;
    use crate::config::Config;

    async fn remove_dir_all_if_exists(path: &Path) {
        match tokio_fs_ext::remove_dir_all(path).await {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => panic!("remove {}: {e}", path.display()),
        }
    }

    #[wasm_bindgen_test]
    async fn test_zero_byte_tgz_is_not_cached() {
        let base = Path::new("/test_zero_byte_tgz_is_not_cached");
        remove_dir_all_if_exists(base).await;

        let store = Store::new(&Config {
            store_root: base.join("stores"),
            ..Config::default()
        });
        let tgz_url = "http://127.0.0.1:65535/pkg/-/pkg-1.0.0.tgz";
        let tgz_path = store.tgz_path("pkg", tgz_url);

        tokio_fs_ext::create_dir_all(tgz_path.parent().unwrap())
            .await
            .unwrap();
        tokio_fs_ext::write(&tgz_path, b"").await.unwrap();

        assert!(!store.is_cached("pkg", tgz_url).await);

        remove_dir_all_if_exists(base).await;
    }

    #[wasm_bindgen_test]
    fn test_tgz_path_never_escapes_store_root() {
        let root = Path::new("/proj/stores");
        let store = Store::new(&Config {
            store_root: root.to_path_buf(),
            ..Config::default()
        });
        assert_eq!(
            store.tgz_path("@scope/pkg", "https://r.example/@scope/pkg/-/pkg-1.0.0.tgz"),
            root.join("@scope/pkg/-/pkg-1.0.0.tgz")
        );
        for evil in ["../../escape", "/etc/passwd", "@scope/../evil", "a\\b"] {
            let path = store.tgz_path(evil, "https://r.example/x/..");
            let normalized = crate::path_util::lexical_normalize(&path);
            assert!(
                normalized.starts_with(root),
                "tgz_path escaped store root for {evil:?}: {}",
                normalized.display()
            );
        }
    }
}
