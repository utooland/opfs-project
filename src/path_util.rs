//! Shared pure-Rust path normalization helpers (native + wasm32 safe).

use std::path::{Component, Path, PathBuf};

/// Lexically collapse `.` and `..` segments without touching the filesystem.
///
/// Uses `Path::has_root()` instead of `Path::is_absolute()` because on
/// `wasm32-unknown-unknown`, `Path::new("/foo").is_absolute()` returns `false`.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::ParentDir) | None => normalized.push(".."),
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                Some(Component::CurDir) => {}
            },
            Component::Normal(part) => normalized.push(part),
            Component::RootDir | Component::Prefix(_) => normalized.push(component.as_os_str()),
        }
    }

    if normalized.as_os_str().is_empty() {
        if path.has_root() {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        normalized
    }
}

/// Convert `path` into a lexically normalized rooted path using `cwd` when relative.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) fn absolutize(path: &Path, cwd: &Path) -> PathBuf {
    let combined = if path.has_root() {
        path.to_path_buf()
    } else if let Ok(stripped) = path.strip_prefix(".") {
        cwd.join(stripped)
    } else {
        cwd.join(path)
    };
    lexical_normalize(&combined)
}

/// Normalize a relative archive/fuse path into forward-slash-separated UTF-8.
/// Rejects parent traversal (`..`) and Windows prefixes.
pub(crate) fn normalize_rel_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir | Component::RootDir => {}
            Component::Normal(s) => parts.push(s.to_str()?),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

/// Return `true` when a tar entry path is rooted, contains `..`, or has a prefix.
/// Safe on `wasm32-unknown-unknown` where `Path::is_absolute()` is always `false`.
#[inline]
pub(crate) fn has_disallowed_tar_prefix(path: &Path) -> bool {
    path.has_root()
        || path.components().any(|c| {
            matches!(
                c,
                Component::RootDir | Component::ParentDir | Component::Prefix(_)
            )
        })
}

/// Return `true` when `path` ends strictly at a package directory directly under
/// a `node_modules/` segment (`.../node_modules/<pkg>` or `.../node_modules/@scope/<pkg>`).
/// Rejects `..`, Windows prefixes, bare `node_modules`, bare `node_modules/@scope`,
/// `fuse.link`, nested `node_modules/node_modules`, and deeper package subpaths.
pub(crate) fn is_valid_node_modules_package_dir(path: &Path) -> bool {
    let comps: Vec<Component<'_>> = path.components().collect();
    if comps
        .iter()
        .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return false;
    }

    let Some(last_nm_idx) = comps
        .iter()
        .rposition(|c| matches!(c, Component::Normal(s) if *s == "node_modules"))
    else {
        return false;
    };

    let tail: Vec<&str> = match comps[last_nm_idx + 1..]
        .iter()
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    {
        Some(parts) => parts,
        None => return false,
    };

    let is_valid_pkg = |pkg: &str| {
        !pkg.is_empty() && !pkg.starts_with('@') && pkg != "fuse.link" && pkg != "node_modules"
    };

    match tail.as_slice() {
        [pkg] => is_valid_pkg(pkg),
        [scope, pkg] => scope.starts_with('@') && scope.len() > 1 && is_valid_pkg(pkg),
        _ => false,
    }
}

/// Return `true` when a lockfile package key is a safe relative dependency path
/// strictly pointing to `.../node_modules/<pkg>` or `.../node_modules/@scope/<pkg>`.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) fn is_valid_lockfile_target(target: &str) -> bool {
    let path = Path::new(target);
    !has_disallowed_tar_prefix(path) && is_valid_node_modules_package_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lexical_normalize_collapses_relative_segments() {
        assert_eq!(
            lexical_normalize(Path::new(
                "/project/node_modules/pkg/dist/esm/packages/runtime/es/common/request/middleware/../../../../../../node_modules/tslib/tslib.es6.js"
            )),
            PathBuf::from("/project/node_modules/pkg/dist/esm/node_modules/tslib/tslib.es6.js")
        );
        assert_eq!(
            lexical_normalize(Path::new("/a/b/../../..")),
            PathBuf::from("/")
        );
        assert_eq!(lexical_normalize(Path::new("./")), PathBuf::from("."));
    }

    #[test]
    fn test_absolutize_relative_and_rooted() {
        let cwd = Path::new("/workspace");
        assert_eq!(
            absolutize(Path::new("./node_modules/foo/index.js"), cwd),
            PathBuf::from("/workspace/node_modules/foo/index.js")
        );
        assert_eq!(
            absolutize(Path::new("node_modules/foo/../bar/index.js"), cwd),
            PathBuf::from("/workspace/node_modules/bar/index.js")
        );
        assert_eq!(
            absolutize(Path::new("/other/node_modules/x"), cwd),
            PathBuf::from("/other/node_modules/x")
        );
    }

    #[test]
    fn test_tar_prefix_and_rel_path_validation() {
        assert!(has_disallowed_tar_prefix(Path::new("/etc/passwd")));
        assert!(has_disallowed_tar_prefix(Path::new("package/../escape.js")));
        assert!(!has_disallowed_tar_prefix(Path::new("./package/index.js")));
        assert_eq!(
            normalize_rel_path(Path::new("a/./b/c.js")),
            Some("a/b/c.js".to_string())
        );
        assert_eq!(normalize_rel_path(Path::new("a/../b.js")), None);
    }

    #[test]
    fn test_node_modules_target_validation() {
        for ok in [
            "node_modules/foo",
            "node_modules/@scope/bar",
            "packages/app/node_modules/foo",
            "packages/app/node_modules/a/node_modules/@s/b",
        ] {
            assert!(is_valid_lockfile_target(ok), "expected valid: {ok}");
        }
        assert!(is_valid_node_modules_package_dir(Path::new(
            "/workspace/node_modules/foo"
        )));
        assert!(is_valid_node_modules_package_dir(Path::new(
            "/workspace/packages/app/node_modules/@s/bar"
        )));

        for bad in [
            "",
            "packages/demo",
            "node_modules",
            "node_modules/@scope",
            "node_modules/@",
            "node_modules/foo/src",
            "node_modules/fuse.link",
            "node_modules/node_modules",
            "node_modules/@scope/fuse.link",
            "../node_modules/foo",
            "/node_modules/foo",
            "node_modules/a/../../src",
        ] {
            assert!(!is_valid_lockfile_target(bad), "expected rejected: {bad}");
        }
        assert!(!is_valid_node_modules_package_dir(Path::new(
            "/workspace/packages/demo"
        )));
        assert!(!is_valid_node_modules_package_dir(Path::new(
            "/workspace/node_modules/@scope"
        )));
        assert!(!is_valid_node_modules_package_dir(Path::new(
            "/workspace/node_modules/foo/src"
        )));
    }
}
