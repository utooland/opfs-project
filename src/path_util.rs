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

/// Return `true` when `name` is a safe npm package name (`<pkg>` or `@<scope>/<pkg>`)
/// that cannot traverse outside a store root when joined as path segments.
pub(crate) fn is_valid_package_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.contains('|')
        || name.contains(':')
        || name.chars().any(char::is_control)
    {
        return false;
    }

    let is_safe_segment = |seg: &str| !seg.is_empty() && seg != "." && seg != "..";
    let mut parts = name.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(pkg), None, None) => is_safe_segment(pkg) && !pkg.starts_with('@'),
        (Some(scope), Some(pkg), None) => {
            scope.starts_with('@')
                && scope.len() > 1
                && is_safe_segment(&scope[1..])
                && is_safe_segment(pkg)
                && !pkg.starts_with('@')
        }
        _ => false,
    }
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
    if target.contains('\\') || target.split('/').any(|seg| seg == "." || seg == "..") {
        return false;
    }
    let path = Path::new(target);
    !has_disallowed_tar_prefix(path) && is_valid_node_modules_package_dir(path)
}

/// Normalize a raw workspace link `resolved` value into a safe non-empty
/// relative path inside the project root. Rejects schemes, backslashes,
/// delimiter/control injection characters, absolute paths, `.`, and escapes.
pub(crate) fn normalize_safe_workspace_rel_path(raw_resolved: &str) -> Result<PathBuf, String> {
    let trimmed = raw_resolved.trim();
    if trimmed.is_empty() {
        return Err("empty resolved path".to_string());
    }
    if trimmed.contains("://") {
        return Err("URL schemes are not allowed in workspace links".to_string());
    }
    if trimmed.contains('\\')
        || trimmed.contains('|')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('\0')
    {
        return Err("forbidden character in workspace link path".to_string());
    }

    let without_scheme = trimmed
        .strip_prefix("file:")
        .map(str::trim)
        .unwrap_or(trimmed);
    if without_scheme.is_empty() {
        return Err("empty workspace link path".to_string());
    }
    let rel_raw = Path::new(without_scheme);
    if without_scheme.starts_with('/') || rel_raw.has_root() {
        return Err("workspace link path must be relative".to_string());
    }

    let normalized = lexical_normalize(rel_raw);
    if normalized == Path::new(".")
        || normalized.as_os_str().is_empty()
        || normalized.has_root()
        || normalized
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err("workspace link path escapes project root".to_string());
    }

    Ok(normalized)
}

/// Normalize a workspace lockfile `resolved` string into its canonical
/// forward-slash lockfile entry key (e.g. `"./packages/demo/"` -> `"packages/demo"`).
pub(crate) fn normalize_workspace_entry_key(raw_resolved: &str) -> Option<String> {
    let rel = normalize_safe_workspace_rel_path(raw_resolved).ok()?;
    normalize_rel_path(&rel)
}

/// Validate and resolve a workspace link target directory relative to `cwd`,
/// ensuring it stays strictly inside `cwd` and does not form a self/ancestor/descendant
/// cycle with the link destination `dst`.
pub(crate) fn resolve_workspace_link_target(
    raw_resolved: &str,
    cwd: &Path,
    dst: &Path,
) -> Result<PathBuf, String> {
    let rel = normalize_safe_workspace_rel_path(raw_resolved)?;
    let norm_cwd = lexical_normalize(cwd);
    let norm_dst = lexical_normalize(dst);
    let workspace_abs = lexical_normalize(&norm_cwd.join(rel));

    if workspace_abs == norm_cwd || !workspace_abs.starts_with(&norm_cwd) {
        return Err("workspace link target escapes project cwd".to_string());
    }
    if workspace_abs == norm_dst
        || workspace_abs.starts_with(&norm_dst)
        || norm_dst.starts_with(&workspace_abs)
    {
        return Err("workspace link target overlaps link destination".to_string());
    }

    Ok(workspace_abs)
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
            "./node_modules/foo",
            "node_modules\\foo",
            "packages/app/./node_modules/foo",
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

    #[test]
    fn test_workspace_link_normalization_and_validation() {
        let cwd = Path::new("/proj");
        let dst = Path::new("/proj/node_modules/demo");
        assert_eq!(
            resolve_workspace_link_target("packages/demo", cwd, dst).unwrap(),
            PathBuf::from("/proj/packages/demo")
        );
        assert_eq!(
            resolve_workspace_link_target("file:./packages/demo/", cwd, dst).unwrap(),
            PathBuf::from("/proj/packages/demo")
        );
        assert_eq!(
            resolve_workspace_link_target("packages/a/../demo", cwd, dst).unwrap(),
            PathBuf::from("/proj/packages/demo")
        );
        assert_eq!(
            resolve_workspace_link_target(
                "packages/demo",
                Path::new("/"),
                Path::new("/node_modules/demo")
            )
            .unwrap(),
            PathBuf::from("/packages/demo")
        );
        assert_eq!(
            normalize_workspace_entry_key("file:./packages/demo/"),
            Some("packages/demo".to_string())
        );

        for bad in [
            "",
            "   ",
            ".",
            "./",
            "file:",
            "file:.",
            "file:/abs/demo",
            "/abs/demo",
            "../outside",
            "packages/../../outside",
            "https://registry.example/demo.tgz",
            "packages\\demo",
            "packages/demo|pack",
            "packages/demo\nevil",
            "packages/demo\revil",
            "packages/demo\0evil",
            "node_modules",
            "node_modules/demo",
            "node_modules/demo/sub",
            "./node_modules/a",
        ] {
            let test_dst = if bad == "./node_modules/a" {
                Path::new("/proj/node_modules/a")
            } else {
                dst
            };
            assert!(
                resolve_workspace_link_target(bad, cwd, test_dst).is_err(),
                "expected rejected workspace link: {bad:?}"
            );
        }

        // Valid relative path pointing at an ancestor of nested link destination must fail.
        assert!(
            resolve_workspace_link_target(
                "packages/app",
                cwd,
                Path::new("/proj/packages/app/node_modules/self")
            )
            .is_err()
        );
    }

    #[test]
    fn test_package_name_validation() {
        for ok in ["lodash", "react-dom", "a.b_c", "@scope/pkg", "@utoo/web"] {
            assert!(is_valid_package_name(ok), "expected valid name: {ok:?}");
        }

        for bad in [
            "",
            ".",
            "..",
            "../evil",
            "../../escape",
            "/abs",
            "/etc/passwd",
            "@scope",
            "@/pkg",
            "@./pkg",
            "@../pkg",
            "@scope/..",
            "@scope/.",
            "@scope/../evil",
            "@scope/pkg/sub",
            "a/b",
            "foo/",
            "/foo",
            "@a/@b",
            "a\\b",
            "a|b",
            "C:foo",
            "foo\0bar",
            "foo\nbar",
        ] {
            assert!(
                !is_valid_package_name(bad),
                "expected rejected name: {bad:?}"
            );
        }
    }
}
