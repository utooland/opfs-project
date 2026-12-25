//! Package install orchestration.
//!
//! This module handles only the install workflow — grouping packages by
//! tgz URL, downloading via [`Store`], and creating fuse links via
//! [`FuseFs`]. All I/O is delegated to those subsystems.

use std::collections::HashMap;
use std::path::Path;

use futures::stream::{self, StreamExt};

use crate::error::OpfsError;
use crate::package_lock::{LockPackage, PackageLock};
use crate::project::OpfsProject;

/// Types of dependencies that can be omitted during install.
///
/// Entries marked `devOptional: true` are only omitted when both
/// [`OmitType::Dev`] and [`OmitType::Optional`] are specified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmitType {
    /// Skip dev dependencies (packages with `dev: true`)
    Dev,
    /// Skip optional dependencies (packages with `optional: true`)
    Optional,
}

/// Options for [`OpfsProject::install`].
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// Maximum concurrent downloads (overrides [`Config::max_concurrent_downloads`])
    pub max_concurrent_downloads: Option<usize>,
    /// Types of dependencies to skip
    pub omit: Vec<OmitType>,
}

// ── internal grouping ────────────────────────────────────────────────────

struct PackageGroup {
    name: String,
    version: String,
    tgz_url: String,
    integrity: Option<String>,
    shasum: Option<String>,
    target_paths: Vec<String>,
}

struct FetchedPackage {
    name: String,
    version: String,
    tgz_url: String,
    target_paths: Vec<String>,
    was_fresh: bool,
}

fn should_omit(pkg: &LockPackage, omit: &[OmitType]) -> bool {
    // devOptional: only omit when both dev and optional are omitted
    if pkg.dev_optional == Some(true) {
        return omit.contains(&OmitType::Dev) && omit.contains(&OmitType::Optional);
    }

    omit.iter().any(|o| match o {
        OmitType::Dev => pkg.dev == Some(true),
        OmitType::Optional => pkg.optional == Some(true),
    })
}

/// Skip optional native binaries carrying `os`/`cpu` constraints.
///
/// Unlike desktop `utoo` (which treats `devOptional` as required when dev
/// dependencies are installed via `is_optional_for(DevDeps::Include)`), the
/// browser WASM runtime cannot execute native binaries and `utoo-wasm` passes
/// `omit: []`. We therefore intentionally skip platform-constrained packages
/// whenever `pkg.is_optional()` is true (covering both `optional` and
/// `devOptional`).
fn should_skip_platform_binary(pkg: &LockPackage) -> bool {
    pkg.is_optional() && (pkg.os.is_some() || pkg.cpu.is_some())
}

fn collect_package_groups(
    lock: &PackageLock,
    omit: &[OmitType],
) -> HashMap<String, PackageGroup> {
    let mut groups: HashMap<String, PackageGroup> = HashMap::new();

    for (path, pkg) in lock.packages.iter().filter(|(p, _)| !p.is_empty()) {
        if should_omit(pkg, omit) {
            continue;
        }

        // Skip optional packages with platform constraints (binary, won't work in WASM)
        if should_skip_platform_binary(pkg) {
            continue;
        }

        let name = pkg.get_name(path).into_owned();
        let version = pkg.get_version().into_owned();
        let tgz_url = match &pkg.resolved {
            Some(u) => u.clone(),
            None => {
                tracing::warn!("{name}@{version}: no resolved URL, skipping");
                continue;
            }
        };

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

    groups
}

// ── public entry point ───────────────────────────────────────────────────

/// Install all packages from a lock file.
///
/// Called by [`OpfsProject::install`] — not intended for direct use.
pub(crate) async fn install(
    project: &OpfsProject,
    lock: &PackageLock,
    opts: &InstallOptions,
) -> Result<(), OpfsError> {
    // 1. Group packages by tgz URL (deduplication)
    let groups = collect_package_groups(lock, &opts.omit);

    // 2. Fetch all packages (cached or download) with integrity verification
    let store = project.store();
    let fuse = project.fuse_fs();
    let max_concurrent = opts
        .max_concurrent_downloads
        .unwrap_or(project.config().max_concurrent_downloads);

    // Issue #3: Reuse outer `store` reference — &Store is Copy, no need to
    // re-borrow from project inside each closure.
    let results: Vec<_> = stream::iter(groups.into_values().map(|g| async move {
        let was_fresh = store
            .ensure_tgz(
                &g.name,
                &g.version,
                &g.tgz_url,
                g.integrity.as_deref(),
                g.shasum.as_deref(),
            )
            .await?;
        Ok::<_, OpfsError>(FetchedPackage {
            name: g.name,
            version: g.version,
            tgz_url: g.tgz_url,
            target_paths: g.target_paths,
            was_fresh,
        })
    }))
    .buffer_unordered(max_concurrent)
    .collect()
    .await;

    // 3. Create fuse links **concurrently** for all successful fetches, collect errors.
    //    (Issue #1: previously this was a serial loop — now uses buffer_unordered.)
    let mut first_error: Option<OpfsError> = None;

    let successful: Vec<_> = results
        .into_iter()
        .filter_map(|r| match r {
            Ok(v) => Some(v),
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
                None
            }
        })
        .collect();

    let link_results: Vec<_> = stream::iter(successful.into_iter().map(|package| {
        let tgz_path = store.tgz_path(&package.name, &package.tgz_url);
        async move {
            // If the tgz was re-downloaded (e.g. cached copy failed
            // integrity), delete the stale sentinel so that
            // extract_tgz_to_dir is forced to re-extract.
            if package.was_fresh {
                let sentinel = std::path::PathBuf::from(format!(
                    "{}._resolved",
                    tgz_path.with_extension("").display()
                ));
                let _ = tokio_fs_ext::remove_file(&sentinel).await;
            }
            link_and_warm_cache(fuse, &package, &tgz_path).await
        }
    }))
    .buffer_unordered(max_concurrent)
    .collect()
    .await;

    for result in link_results {
        if let Err(e) = result {
            if first_error.is_none() {
                first_error = Some(e);
            }
        }
    }

    if let Some(e) = first_error {
        return Err(e);
    }

    Ok(())
}

/// Create fuse links and warm the cache for a set of target paths.
async fn link_and_warm_cache(
    fuse: &crate::fuse_fs::FuseFs,
    package: &FetchedPackage,
    tgz_path: &Path,
) -> std::result::Result<(), OpfsError> {
    let extracted_dir = match fuse.extract_tgz_to_dir(tgz_path).await {
        Ok(dir) => dir,
        Err(e) => return Err(extract_tgz_error(package, tgz_path, e).await),
    };

    // Create all fuse links concurrently within this group.
    futures::future::try_join_all(package.target_paths.iter().map(|target| {
        let extracted_dir = &extracted_dir;
        async move {
            let dst = std::path::PathBuf::from(target);
            fuse.create_fuse_link(extracted_dir, &dst)
                .await
                .map_err(|e| OpfsError::Other(format!("fuse link for {target}: {e}")))?;
            fuse.warm_link_cache(&dst, extracted_dir);
            Ok::<_, OpfsError>(())
        }
    }))
    .await?;

    Ok(())
}

async fn extract_tgz_error(
    package: &FetchedPackage,
    tgz_path: &Path,
    source: std::io::Error,
) -> OpfsError {
    // Best-effort current size. Another tab may change the file after the
    // extraction failure, so this is diagnostic context rather than a strict
    // read-time measurement.
    let current_bytes = tokio_fs_ext::metadata(tgz_path)
        .await
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len());

    OpfsError::Other(format!(
        "extract tgz failed for {}@{} (url={}, path={}, current_bytes={:?}, targets={}, was_fresh={}): {source}",
        package.name,
        package.version,
        package.tgz_url,
        tgz_path.display(),
        current_bytes,
        package.target_paths.len(),
        package.was_fresh
    ))
}

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_dedicated_worker);

    use super::*;
    use wasm_bindgen_test::*;

    #[wasm_bindgen_test]
    fn test_deserialize_and_serialize_dev_optional_field() {
        let json = r#"{
            "name": "test-project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": { "name": "test-project", "version": "1.0.0" },
                "node_modules/shared-dev-opt": {
                    "version": "1.0.0",
                    "devOptional": true
                },
                "node_modules/explicit-false": {
                    "version": "1.0.0",
                    "devOptional": false
                },
                "node_modules/regular": {
                    "version": "1.0.0"
                }
            }
        }"#;

        let lock = PackageLock::from_json(json).expect("valid lock json");
        let shared = &lock.packages["node_modules/shared-dev-opt"];
        let explicit_false = &lock.packages["node_modules/explicit-false"];
        let regular = &lock.packages["node_modules/regular"];

        assert_eq!(shared.dev_optional, Some(true));
        assert_eq!(explicit_false.dev_optional, Some(false));
        assert_eq!(regular.dev_optional, None);

        let serialized_shared = serde_json::to_string(shared).expect("serialize devOptional=true");
        assert!(serialized_shared.contains(r#""devOptional":true"#));

        let serialized_regular = serde_json::to_string(regular).expect("serialize devOptional=None");
        assert!(!serialized_regular.contains("devOptional"));
    }

    #[wasm_bindgen_test]
    fn test_lock_package_is_optional() {
        let regular = LockPackage::default();
        assert!(!regular.is_optional());

        let dev_only = LockPackage {
            dev: Some(true),
            ..LockPackage::default()
        };
        assert!(!dev_only.is_optional());

        let optional_only = LockPackage {
            optional: Some(true),
            ..LockPackage::default()
        };
        assert!(optional_only.is_optional());

        let optional_false = LockPackage {
            optional: Some(false),
            ..LockPackage::default()
        };
        assert!(!optional_false.is_optional());

        let dev_optional = LockPackage {
            dev_optional: Some(true),
            ..LockPackage::default()
        };
        assert!(dev_optional.is_optional());

        let dev_optional_false = LockPackage {
            dev_optional: Some(false),
            ..LockPackage::default()
        };
        assert!(!dev_optional_false.is_optional());
    }

    #[wasm_bindgen_test]
    fn test_should_omit_matrix() {
        let prod = LockPackage::default();
        let dev = LockPackage {
            dev: Some(true),
            ..LockPackage::default()
        };
        let optional = LockPackage {
            optional: Some(true),
            ..LockPackage::default()
        };
        let dev_and_optional = LockPackage {
            dev: Some(true),
            optional: Some(true),
            ..LockPackage::default()
        };
        let dev_optional = LockPackage {
            dev_optional: Some(true),
            ..LockPackage::default()
        };
        let dev_with_dev_optional_false = LockPackage {
            dev: Some(true),
            dev_optional: Some(false),
            ..LockPackage::default()
        };

        let none: &[OmitType] = &[];
        let omit_dev = &[OmitType::Dev];
        let omit_optional = &[OmitType::Optional];
        let omit_both = &[OmitType::Dev, OmitType::Optional];
        let omit_both_reversed = &[OmitType::Optional, OmitType::Dev];
        let omit_dev_dup = &[OmitType::Dev, OmitType::Dev];

        assert!(!should_omit(&prod, none));
        assert!(!should_omit(&prod, omit_dev));
        assert!(!should_omit(&prod, omit_optional));
        assert!(!should_omit(&prod, omit_both));

        assert!(!should_omit(&dev, none));
        assert!(should_omit(&dev, omit_dev));
        assert!(!should_omit(&dev, omit_optional));
        assert!(should_omit(&dev, omit_both));

        assert!(!should_omit(&optional, none));
        assert!(!should_omit(&optional, omit_dev));
        assert!(should_omit(&optional, omit_optional));
        assert!(should_omit(&optional, omit_both));

        assert!(!should_omit(&dev_and_optional, none));
        assert!(should_omit(&dev_and_optional, omit_dev));
        assert!(should_omit(&dev_and_optional, omit_optional));
        assert!(should_omit(&dev_and_optional, omit_both));

        // Explicit devOptional: false must fall through to regular dev/optional checks
        assert!(should_omit(&dev_with_dev_optional_false, omit_dev));
        assert!(!should_omit(&dev_with_dev_optional_false, omit_optional));

        // devOptional is omitted only when both Dev and Optional are omitted (order/dup insensitive)
        assert!(!should_omit(&dev_optional, none));
        assert!(!should_omit(&dev_optional, omit_dev));
        assert!(!should_omit(&dev_optional, omit_optional));
        assert!(!should_omit(&dev_optional, omit_dev_dup));
        assert!(should_omit(&dev_optional, omit_both));
        assert!(should_omit(&dev_optional, omit_both_reversed));
    }

    #[wasm_bindgen_test]
    fn test_should_skip_platform_binary_matrix() {
        let os = Some(serde_json::json!(["darwin"]));
        let cpu = Some(serde_json::json!(["arm64"]));

        let opt_with_os = LockPackage {
            optional: Some(true),
            os: os.clone(),
            ..LockPackage::default()
        };
        assert!(should_skip_platform_binary(&opt_with_os));

        let opt_with_cpu = LockPackage {
            optional: Some(true),
            cpu: cpu.clone(),
            ..LockPackage::default()
        };
        assert!(should_skip_platform_binary(&opt_with_cpu));

        let opt_pure_js = LockPackage {
            optional: Some(true),
            ..LockPackage::default()
        };
        assert!(!should_skip_platform_binary(&opt_pure_js));

        let dev_and_opt_with_os = LockPackage {
            dev: Some(true),
            optional: Some(true),
            os: os.clone(),
            ..LockPackage::default()
        };
        assert!(should_skip_platform_binary(&dev_and_opt_with_os));

        let dev_opt_with_os = LockPackage {
            dev_optional: Some(true),
            os: os.clone(),
            ..LockPackage::default()
        };
        assert!(should_skip_platform_binary(&dev_opt_with_os));

        let dev_opt_with_cpu = LockPackage {
            dev_optional: Some(true),
            cpu: cpu.clone(),
            ..LockPackage::default()
        };
        assert!(should_skip_platform_binary(&dev_opt_with_cpu));

        let dev_opt_pure_js = LockPackage {
            dev_optional: Some(true),
            ..LockPackage::default()
        };
        assert!(!should_skip_platform_binary(&dev_opt_pure_js));

        let dev_opt_false_with_os = LockPackage {
            dev_optional: Some(false),
            os: os.clone(),
            ..LockPackage::default()
        };
        assert!(!should_skip_platform_binary(&dev_opt_false_with_os));

        let dev_non_optional_with_platform = LockPackage {
            dev: Some(true),
            os: os.clone(),
            cpu: cpu.clone(),
            ..LockPackage::default()
        };
        assert!(!should_skip_platform_binary(&dev_non_optional_with_platform));

        let required_with_platform = LockPackage {
            os,
            cpu,
            ..LockPackage::default()
        };
        assert!(!should_skip_platform_binary(&required_with_platform));
    }

    #[wasm_bindgen_test]
    fn test_collect_package_groups_filters_and_deduplicates() {
        let json = r#"{
            "name": "utoo-3525-lock",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "utoo-3525-lock",
                    "version": "1.0.0",
                    "resolved": "https://registry.invalid/root.tgz"
                },
                "node_modules/dev-opt-native": {
                    "version": "1.0.0",
                    "devOptional": true,
                    "os": ["darwin"],
                    "resolved": "https://registry.invalid/dev-opt-native.tgz"
                },
                "node_modules/dev-opt-js": {
                    "version": "1.0.0",
                    "devOptional": true,
                    "resolved": "https://registry.test/dev-opt-js-1.0.0.tgz"
                },
                "node_modules/no-resolved": {
                    "version": "1.0.0",
                    "devOptional": true
                },
                "node_modules/shared-prod": {
                    "version": "1.0.0",
                    "resolved": "https://registry.test/shared-1.0.0.tgz"
                },
                "node_modules/shared-dev": {
                    "version": "1.0.0",
                    "dev": true,
                    "resolved": "https://registry.test/shared-1.0.0.tgz"
                }
            }
        }"#;

        let lock = PackageLock::from_json(json).expect("valid lock json");

        let sorted_targets = |groups: &HashMap<String, PackageGroup>, url: &str| {
            let mut targets = groups
                .get(url)
                .map(|g| g.target_paths.clone())
                .unwrap_or_default();
            targets.sort();
            targets
        };

        let all_groups = collect_package_groups(&lock, &[]);
        assert!(!all_groups.contains_key("https://registry.invalid/root.tgz"));
        assert!(!all_groups.contains_key("https://registry.invalid/dev-opt-native.tgz"));
        assert_eq!(all_groups.len(), 2);
        assert_eq!(
            sorted_targets(&all_groups, "https://registry.test/dev-opt-js-1.0.0.tgz"),
            vec!["node_modules/dev-opt-js"]
        );
        assert_eq!(
            sorted_targets(&all_groups, "https://registry.test/shared-1.0.0.tgz"),
            vec!["node_modules/shared-dev", "node_modules/shared-prod"]
        );

        let omit_dev_groups = collect_package_groups(&lock, &[OmitType::Dev]);
        assert!(omit_dev_groups.contains_key("https://registry.test/dev-opt-js-1.0.0.tgz"));
        assert_eq!(
            sorted_targets(&omit_dev_groups, "https://registry.test/shared-1.0.0.tgz"),
            vec!["node_modules/shared-prod"]
        );

        let omit_opt_groups = collect_package_groups(&lock, &[OmitType::Optional]);
        assert!(omit_opt_groups.contains_key("https://registry.test/dev-opt-js-1.0.0.tgz"));
        assert_eq!(
            sorted_targets(&omit_opt_groups, "https://registry.test/shared-1.0.0.tgz"),
            vec!["node_modules/shared-dev", "node_modules/shared-prod"]
        );

        let omit_both_groups = collect_package_groups(&lock, &[OmitType::Dev, OmitType::Optional]);
        assert!(!omit_both_groups.contains_key("https://registry.test/dev-opt-js-1.0.0.tgz"));
        assert_eq!(
            sorted_targets(&omit_both_groups, "https://registry.test/shared-1.0.0.tgz"),
            vec!["node_modules/shared-prod"]
        );
    }
}
