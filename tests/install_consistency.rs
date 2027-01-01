//! Lockfile transitions and public filesystem operations against real OPFS.
#![cfg(all(target_family = "wasm", target_os = "unknown"))]

use std::io::ErrorKind;
use std::path::Path;

use opfs_project::{
    Config, OpfsProject,
    archive::{PackFile, gzip},
    package_lock::PackageLock,
};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_dedicated_worker);

const INDEX: &str = "node_modules/demo/index.js";
const NESTED: &str = "node_modules/demo/node_modules/helper/index.js";
const ROOT: &str = "node_modules/helper/index.js";
const WS_CHILD: &str = "packages/demo/node_modules/helper/index.js";
const DEMO_LINK: &str = "node_modules/demo/fuse.link";

async fn setup(test: &str, relative_store: bool) -> OpfsProject {
    let base = format!("/install-transitions/{test}");
    let project = OpfsProject::new(Config {
        store_root: if relative_store {
            "stores".into()
        } else {
            Path::new(&base).join("stores")
        },
        download_retries: 1,
        ..Default::default()
    });
    let _ = project.remove_dir_all(&base).await;
    project.create_dir_all(&base).await.unwrap();
    project.set_cwd(&base);
    project
}

fn lock(packages: Value) -> PackageLock {
    PackageLock::from_json(
        &json!({
            "name": "project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": packages
        })
        .to_string(),
    )
    .unwrap()
}

async fn install(p: &OpfsProject, packages: Value) {
    p.install(&lock(packages), &Default::default())
        .await
        .unwrap();
}

// Feed the installer a verified archive from its legacy store without network I/O.
async fn archive(p: &OpfsProject, name: &str, version: &str, files: &[PackFile]) -> Value {
    let url = format!("http://127.0.0.1:1/{name}-{version}.tgz");
    let bytes = gzip(files).unwrap();
    let path = p.store().tgz_path(name, &url);
    p.create_dir_all(path.parent().unwrap()).await.unwrap();
    p.write(path, &bytes).await.unwrap();
    json!({
        "name": name, "version": version, "resolved": url,
        "shasum": format!("{:x}", Sha1::digest(&bytes))
    })
}

async fn package(p: &OpfsProject, name: &str, version: &str) -> Value {
    archive(
        p,
        name,
        version,
        &[PackFile::new(
            "package/index.js",
            version.as_bytes().to_vec(),
        )],
    )
    .await
}

async fn install_demo(p: &OpfsProject) -> Value {
    let demo = package(p, "demo", "1.0.0").await;
    install(p, json!({"node_modules/demo": demo})).await;
    assert_eq!(p.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
    demo
}

async fn missing(p: &OpfsProject, path: impl AsRef<Path>) {
    assert_eq!(p.read(path).await.unwrap_err().kind(), ErrorKind::NotFound);
}

fn workspace() -> Value {
    json!({
        "node_modules/demo": {"link": true, "resolved": "packages/demo"},
        "packages/demo": {"version": "1.0.0", "dependencies": {"helper": "^1"}}
    })
}

fn unavailable() -> Value {
    json!({"version": "1.1.0", "resolved": "blob:https://example.invalid/offline"})
}

async fn prepare_workspace(p: &OpfsProject) {
    p.create_dir_all("packages/demo").await.unwrap();
    let mut packages = workspace();
    packages["packages/demo/node_modules/helper"] = package(p, "helper", "1.0.0").await;
    install(p, packages).await;
    assert_eq!(p.read(WS_CHILD).await.unwrap().as_ref(), b"1.0.0");
}

async fn failed_hoist(p: &OpfsProject) {
    let mut plan = workspace();
    plan["node_modules/helper"] = unavailable();
    assert!(p.install(&lock(plan), &Default::default()).await.is_err());
}

async fn hoist(p: &OpfsProject) {
    let mut plan = workspace();
    plan["node_modules/helper"] = package(p, "helper", "1.1.0").await;
    install(p, plan).await;
    p.fuse_fs().clear();
    assert_eq!(p.read(ROOT).await.unwrap().as_ref(), b"1.1.0");
    missing(p, WS_CHILD).await;
    missing(p, NESTED).await;
}

#[wasm_bindgen_test]
async fn failed_hoist_preserves_previous_workspace_child() {
    let p = setup("failed-hoist", false).await;
    prepare_workspace(&p).await;
    failed_hoist(&p).await;
    p.fuse_fs().clear();
    assert_eq!(p.read(WS_CHILD).await.unwrap().as_ref(), b"1.0.0");
    assert_eq!(p.read(NESTED).await.unwrap().as_ref(), b"1.0.0");
    missing(&p, ROOT).await;
}

#[wasm_bindgen_test]
async fn workspace_hoist_after_retry_in_a_new_instance() {
    let p = setup("retry-workspace", false).await;
    prepare_workspace(&p).await;
    failed_hoist(&p).await;
    hoist(&OpfsProject::new(p.config().clone())).await;
}

#[wasm_bindgen_test]
async fn successful_workspace_hoist_removes_old_link() {
    let p = setup("hoist-workspace", false).await;
    prepare_workspace(&p).await;
    hoist(&p).await;
}

#[wasm_bindgen_test]
async fn unrelated_legacy_directory_in_workspace_survives_install() {
    let p = setup("legacy", false).await;
    let source = p.cwd().join("independent-store/helper/-/helper-1");
    let dst = Path::new("packages/demo/node_modules/helper");
    p.create_dir_all(&source).await.unwrap();
    p.write(source.join("index.js"), b"foreign").await.unwrap();
    p.create_dir_all(dst).await.unwrap();
    let link = dst.join("fuse.link");
    let content = format!("{}\n", source.display());
    p.write(&link, &content).await.unwrap();
    assert_eq!(p.read(WS_CHILD).await.unwrap().as_ref(), b"foreign");
    install(&p, workspace()).await;
    p.fuse_fs().clear();
    assert_eq!(tokio_fs_ext::read_to_string(link).await.unwrap(), content);
    assert_eq!(p.read(WS_CHILD).await.unwrap().as_ref(), b"foreign");
}

async fn prepare_registry_tree(p: &OpfsProject) -> Value {
    let mut parent = package(p, "demo", "1.0.0").await;
    parent["dependencies"] = json!({"helper": "^1.0.0"});
    let nested = package(p, "helper", "1.0.0").await;
    let root = package(p, "helper", "2.0.0").await;
    install(
        p,
        json!({
            "node_modules/demo": parent,
            "node_modules/demo/node_modules/helper": nested,
            "node_modules/helper": root
        }),
    )
    .await;
    assert_eq!(p.read(NESTED).await.unwrap().as_ref(), b"1.0.0");
    assert_eq!(p.read(ROOT).await.unwrap().as_ref(), b"2.0.0");
    parent
}

async fn registry_hoist(p: &OpfsProject, parent: Value) {
    let root = package(p, "helper", "1.1.0").await;
    let next = json!({"node_modules/demo": parent, "node_modules/helper": root});
    install(p, next.clone()).await;
    missing(p, NESTED).await;
    let other = OpfsProject::new(p.config().clone());
    install(&other, next.clone()).await;
    missing(&other, NESTED).await;
    assert_eq!(other.read(ROOT).await.unwrap().as_ref(), b"1.1.0");
    other.remove_dir_all("node_modules").await.unwrap();
    install(&other, next).await;
    missing(&other, NESTED).await;
    assert_eq!(other.read(ROOT).await.unwrap().as_ref(), b"1.1.0");
}

#[wasm_bindgen_test]
async fn hoist_with_unchanged_registry_parent() {
    let p = setup("hoist", false).await;
    let parent = prepare_registry_tree(&p).await;
    registry_hoist(&p, parent).await;
}

#[wasm_bindgen_test]
async fn upgrade_from_store_without_mount_record() {
    let p = setup("upgrade", false).await;
    let parent = prepare_registry_tree(&p).await;
    p.remove_dir_all("stores/.opfs-project").await.unwrap();
    registry_hoist(&OpfsProject::new(p.config().clone()), parent).await;
}

#[wasm_bindgen_test]
async fn failed_install_does_not_hide_replacement_on_retry() {
    let p = setup("retry", false).await;
    prepare_registry_tree(&p).await;
    let updated = archive(
        &p,
        "demo",
        "2.0.0",
        &[
            PackFile::new("package/index.js", b"2.0.0".to_vec()),
            PackFile::new("package/node_modules/helper/index.js", b"bundled".to_vec()),
        ],
    )
    .await;
    let bad = lock(json!({"node_modules/demo": updated, "node_modules/other": unavailable()}));
    assert!(p.install(&bad, &Default::default()).await.is_err());
    assert_eq!(p.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
    let other = package(&p, "other", "1.0.0").await;
    let next = OpfsProject::new(p.config().clone());
    install(
        &next,
        json!({"node_modules/demo": updated, "node_modules/other": other}),
    )
    .await;
    assert_eq!(next.read(INDEX).await.unwrap().as_ref(), b"2.0.0");
    assert_eq!(next.read(NESTED).await.unwrap().as_ref(), b"bundled");
    assert_eq!(
        next.read("node_modules/other/index.js")
            .await
            .unwrap()
            .as_ref(),
        b"1.0.0"
    );
}

async fn root_packages(p: &OpfsProject) -> Value {
    let demo = install_demo(p).await;
    let helper = package(p, "helper", "1.0.0").await;
    install(
        p,
        json!({"node_modules/demo": demo, "node_modules/helper": helper}),
    )
    .await;
    assert_eq!(p.read(ROOT).await.unwrap().as_ref(), b"1.0.0");
    demo
}

#[wasm_bindgen_test]
async fn removed_root_package_preserves_user_files() {
    let p = setup("removed", false).await;
    let demo = root_packages(&p).await;
    p.write("node_modules/helper/notes", b"mine").await.unwrap();
    install(&p, json!({"node_modules/demo": demo})).await;
    p.fuse_fs().clear();
    missing(&p, ROOT).await;
    assert_eq!(
        p.read("node_modules/helper/notes").await.unwrap().as_ref(),
        b"mine"
    );
}

#[wasm_bindgen_test]
async fn empty_plan_reconciles_disk_and_another_instances_cache() {
    let p = setup("empty", false).await;
    install_demo(&p).await;
    p.write("node_modules/demo/notes", b"mine").await.unwrap();
    let new = OpfsProject::new(p.config().clone());
    install(&new, json!({"": {"name": "root", "version": "1.0.0"}})).await;
    missing(&new, INDEX).await;
    assert_eq!(
        new.read("node_modules/demo/notes").await.unwrap().as_ref(),
        b"mine"
    );
    install(&p, json!({})).await;
    missing(&p, INDEX).await;
}

#[wasm_bindgen_test]
async fn reassigned_mount_survives_retirement() {
    let p = setup("reassigned", false).await;
    let demo = root_packages(&p).await;
    let link = "node_modules/helper/fuse.link";
    let content = tokio_fs_ext::read_to_string(DEMO_LINK).await.unwrap();
    p.write(link, &content).await.unwrap();
    install(&p, json!({"node_modules/demo": demo})).await;
    assert_eq!(tokio_fs_ext::read_to_string(link).await.unwrap(), content);
    assert_eq!(p.read(ROOT).await.unwrap().as_ref(), b"1.0.0");
}

#[wasm_bindgen_test]
async fn two_projects_sharing_one_store() {
    let p = setup("shared", false).await;
    let a = p.cwd();
    let b = a.join("other");
    p.create_dir_all(&b).await.unwrap();
    let demo = install_demo(&p).await;
    p.set_cwd(&b);
    install(&p, json!({"node_modules/demo": demo})).await;
    p.set_cwd(&a);
    install(&p, json!({})).await;
    p.fuse_fs().clear();
    assert_eq!(p.read(b.join(INDEX)).await.unwrap().as_ref(), b"1.0.0");
    missing(&p, a.join(INDEX)).await;
}

async fn remove_pack(change_cwd: bool) {
    let p = setup(if change_cwd { "move" } else { "stay" }, true).await;
    install_demo(&p).await;
    let base = p.cwd();
    let link = tokio_fs_ext::read_to_string(DEMO_LINK).await.unwrap();
    let path = Path::new(link.trim());
    assert!(path.has_root());
    if change_cwd {
        p.create_dir_all("work").await.unwrap();
        p.set_cwd(base.join("work"));
    }
    p.remove_file(path).await.unwrap();
    assert_eq!(
        tokio_fs_ext::metadata(path).await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    missing(&p, base.join(INDEX)).await;
    p.fuse_fs().clear();
    missing(&p, base.join(INDEX)).await;
}

#[wasm_bindgen_test]
async fn relative_store_after_chdir() {
    remove_pack(true).await;
}

#[wasm_bindgen_test]
async fn relative_store_without_chdir() {
    remove_pack(false).await;
}

#[wasm_bindgen_test]
async fn removing_one_previous_store_preserves_the_other() {
    let p = setup("two-stores", true).await;
    let a = p.cwd();
    let b = a.join("other");
    p.create_dir_all(&b).await.unwrap();
    install_demo(&p).await;
    p.set_cwd(&b);
    install_demo(&p).await;
    p.remove_dir_all(a.join("stores")).await.unwrap();
    assert_eq!(p.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
    missing(&p, a.join(INDEX)).await;
}

async fn enter_sibling(p: &OpfsProject) {
    p.create_dir_all("packages/demo").await.unwrap();
    p.create_dir_all("packages/app").await.unwrap();
    p.write("packages/demo/index.js", b"before").await.unwrap();
    install(p, workspace()).await;
    assert_eq!(p.read(INDEX).await.unwrap().as_ref(), b"before");
    p.set_cwd(p.cwd().join("packages/app"));
}

#[wasm_bindgen_test]
async fn workspace_writes_after_chdir() {
    let p = setup("write", false).await;
    let base = p.cwd();
    enter_sibling(&p).await;
    p.write(base.join(INDEX), b"after").await.unwrap();
    p.write(base.join("node_modules/demo/new.js"), b"new")
        .await
        .unwrap();
    assert_eq!(
        p.read(base.join("packages/demo/index.js"))
            .await
            .unwrap()
            .as_ref(),
        b"after"
    );
    assert_eq!(
        p.read(base.join("packages/demo/new.js"))
            .await
            .unwrap()
            .as_ref(),
        b"new"
    );
}

#[wasm_bindgen_test]
async fn workspace_directory_changes_after_chdir_and_clear() {
    let p = setup("directories", false).await;
    let base = p.cwd();
    enter_sibling(&p).await;
    p.fuse_fs().clear();
    let alias = base.join("node_modules/demo/src");
    let real = base.join("packages/demo/src/a.js");
    p.create_dir_all(&alias).await.unwrap();
    p.write(alias.join("a.js"), b"new").await.unwrap();
    assert_eq!(p.read(&real).await.unwrap().as_ref(), b"new");
    p.remove_dir_all(&alias).await.unwrap();
    missing(&p, &real).await;
    p.remove_dir_all(base.join("node_modules/demo"))
        .await
        .unwrap();
    assert!(
        p.metadata(base.join("packages/demo"))
            .await
            .unwrap()
            .is_dir()
    );
}

#[wasm_bindgen_test]
async fn pack_file_cannot_be_a_parent_directory() {
    let p = setup("ancestor", false).await;
    install_demo(&p).await;
    let err = p.create_dir_all(format!("{INDEX}/sub")).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotADirectory);
    let path = format!("{INDEX}/sub/value.txt");
    assert_eq!(
        p.write(&path, b"shadow").await.unwrap_err().kind(),
        ErrorKind::NotADirectory
    );
    assert!(p.read(&path).await.is_err());
    assert!(p.metadata(INDEX).await.unwrap().is_file());
    assert_eq!(
        p.read_dir(INDEX).await.unwrap_err().kind(),
        ErrorKind::NotADirectory
    );
}

#[wasm_bindgen_test]
async fn extra_files_allowed_in_virtual_directories_only() {
    let p = setup("types", false).await;
    let demo = archive(
        &p,
        "demo",
        "1.0.0",
        &[PackFile::new("package/src/index.js", b"ok".to_vec())],
    )
    .await;
    install(&p, json!({"node_modules/demo": demo})).await;
    let src = Path::new("node_modules/demo/src");
    p.create_dir_all(src).await.unwrap();
    p.write(src.join("extra.txt"), b"ok").await.unwrap();
    assert_eq!(p.read(src.join("extra.txt")).await.unwrap().as_ref(), b"ok");
    let err = p.create_dir(src.join("index.js")).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotADirectory);
}

fn reopen(p: &OpfsProject) -> OpfsProject {
    OpfsProject::new(p.config().clone())
}

#[wasm_bindgen_test]
async fn upgrading_parent_preserves_reassigned_nested_mount() {
    let p = setup("nested-reassignment", false).await;
    prepare_registry_tree(&p).await;
    let other = tokio_fs_ext::read_to_string("node_modules/helper/fuse.link")
        .await
        .unwrap();
    let nested = "node_modules/demo/node_modules/helper/fuse.link";
    p.write(nested, &other).await.unwrap();
    let replacement = package(&p, "demo", "2.0.0").await;
    install(&reopen(&p), json!({"node_modules/demo": replacement})).await;
    assert_eq!(tokio_fs_ext::read_to_string(nested).await.unwrap(), other);
    assert_eq!(reopen(&p).read(NESTED).await.unwrap().as_ref(), b"2.0.0");
}

#[wasm_bindgen_test]
async fn independent_workspace_install_survives_first_and_repeated_parent_installs() {
    let p = setup("independent", false).await;
    let root = p.cwd();
    p.create_dir_all("packages/demo").await.unwrap();
    p.set_cwd(root.join("packages/demo"));
    install(
        &p,
        json!({"node_modules/helper": package(&p, "helper", "1.0.0").await}),
    )
    .await;
    p.set_cwd(&root);
    for _ in 0..2 {
        let q = reopen(&p);
        install(&q, workspace()).await;
        assert_eq!(q.read(WS_CHILD).await.unwrap().as_ref(), b"1.0.0");
        assert_eq!(q.read(NESTED).await.unwrap().as_ref(), b"1.0.0");
    }
}

async fn share_workspace_child(version: &str) {
    let p = setup(&format!("shared-child-{version}"), false).await;
    let root = p.cwd();
    prepare_workspace(&p).await;
    let child = reopen(&p);
    child.set_cwd(root.join("packages/demo"));
    let helper = package(&child, "helper", version).await;
    install(&child, json!({"node_modules/helper": helper})).await;
    p.set_cwd(&root);
    let mut next = workspace();
    next["node_modules/helper"] = package(&p, "helper", "1.1.0").await;
    install(&p, next).await;
    assert_eq!(p.read(WS_CHILD).await.unwrap().as_ref(), version.as_bytes());
    assert_eq!(p.read(ROOT).await.unwrap().as_ref(), b"1.1.0");
    // Only the child still claims this path. Its own removal must work.
    child.set_cwd(root.join("packages/demo"));
    install(&child, json!({})).await;
    missing(&child, ROOT).await;
}

#[wasm_bindgen_test]
async fn workspace_child_reassigned_to_an_independent_project() {
    share_workspace_child("2.0.0").await;
}

#[wasm_bindgen_test]
async fn two_projects_claiming_the_same_pack_at_the_same_path() {
    share_workspace_child("1.0.0").await;
}

#[wasm_bindgen_test]
async fn workspace_hoist_upgrades_an_install_without_an_inventory() {
    let p = setup("legacy-workspace", false).await;
    prepare_workspace(&p).await;
    p.remove_dir_all("stores/.opfs-project").await.unwrap();
    hoist(&reopen(&p)).await;
}

#[wasm_bindgen_test]
async fn concurrent_complete_installs_leave_exactly_one_tree() {
    let a = setup("concurrent", false).await;
    let b = reopen(&a);
    let demo = lock(json!({"node_modules/demo": package(&a, "demo", "1.0.0").await}));
    let helper = lock(json!({"node_modules/helper": package(&a, "helper", "1.0.0").await}));
    let opts = Default::default();
    let (left, right) = futures::join!(a.install(&demo, &opts), b.install(&helper, &opts));
    left.unwrap();
    right.unwrap();
    let check = reopen(&a);
    assert_ne!(
        check.read(INDEX).await.is_ok(),
        check.read(ROOT).await.is_ok()
    );
    install(&check, json!({})).await;
    check.fuse_fs().clear();
    missing(&check, INDEX).await;
    missing(&check, ROOT).await;
}

#[wasm_bindgen_test]
async fn workspace_alias_rename_and_removal_preserve_sources_and_local_files() {
    let p = setup("alias-rename", false).await;
    p.create_dir_all("packages/demo.pack").await.unwrap();
    let source = "packages/demo.pack/index.js";
    p.write(source, b"source").await.unwrap();
    let link = json!({"link": true, "resolved": "packages/demo.pack"});
    install(&p, json!({"node_modules/demo":link})).await;
    let note = "node_modules/demo/user-note";
    tokio_fs_ext::write(note, b"mine").await.unwrap();
    let renamed = "node_modules/@scope/renamed/index.js";
    let q = reopen(&p);
    install(&q, json!({"node_modules/@scope/renamed":link})).await;
    missing(&q, INDEX).await;
    assert_eq!(q.read(renamed).await.unwrap().as_ref(), b"source");
    install(&reopen(&q), json!({})).await;
    q.fuse_fs().clear();
    missing(&q, renamed).await;
    assert_eq!(q.read(source).await.unwrap().as_ref(), b"source");
    assert_eq!(q.read(note).await.unwrap().as_ref(), b"mine");
}

#[wasm_bindgen_test]
async fn omit_preserves_an_alias_that_changed_hands() {
    let p = setup("alias-reassigned", false).await;
    p.create_dir_all("packages/demo").await.unwrap();
    p.create_dir_all("packages/manual").await.unwrap();
    p.write("packages/manual/index.js", b"mine").await.unwrap();
    let mut plan = workspace();
    plan["node_modules/demo"]["dev"] = json!(true);
    install(&p, plan.clone()).await;
    let new_link = format!("{}|dir\n", p.cwd().join("packages/manual").display());
    p.write(DEMO_LINK, &new_link).await.unwrap();
    let opts = opfs_project::InstallOptions {
        omit: vec![opfs_project::OmitType::Dev],
        ..Default::default()
    };
    reopen(&p).install(&lock(plan), &opts).await.unwrap();
    assert_eq!(
        tokio_fs_ext::read_to_string(DEMO_LINK).await.unwrap(),
        new_link
    );
    assert_eq!(reopen(&p).read(INDEX).await.unwrap().as_ref(), b"mine");
}

#[wasm_bindgen_test]
async fn reopened_workspace_routes_file_and_directory_operations_from_a_sibling() {
    for relative in [false, true] {
        let p = setup(&format!("reopen-{relative}"), relative).await;
        let root = p.cwd();
        enter_sibling(&p).await;
        let q = reopen(&p);
        let source = root.join("packages/demo");
        let alias = root.join("node_modules/demo");
        q.write(alias.join("index.js"), b"after").await.unwrap();
        q.create_dir_all(alias.join("src/nested")).await.unwrap();
        let extra = alias.join("src/nested/extra");
        q.copy(alias.join("index.js"), &extra).await.unwrap();
        assert_eq!(
            tokio_fs_ext::read(source.join("index.js")).await.unwrap(),
            b"after"
        );
        assert_eq!(
            tokio_fs_ext::read(source.join("src/nested/extra"))
                .await
                .unwrap(),
            b"after"
        );
        assert!(tokio_fs_ext::metadata(alias.join("src")).await.is_err());
        reopen(&p).remove_file(extra).await.unwrap();
        missing(&q, source.join("src/nested/extra")).await;
        reopen(&p).remove_dir_all(alias.join("src")).await.unwrap();
        assert!(tokio_fs_ext::metadata(source.join("src")).await.is_err());
    }
}

#[wasm_bindgen_test]
async fn reinstall_repairs_a_modified_large_pack_before_the_first_read() {
    let p = setup("reinstall-large-pack", false).await;
    let content = vec![b'x'; 256 * 1024];
    let demo = archive(
        &p,
        "demo",
        "1.0.0",
        &[PackFile::new("package/index.js", content.clone())],
    )
    .await;
    let tgz = p
        .store()
        .tgz_path("demo", demo["resolved"].as_str().unwrap());
    let backup = tokio_fs_ext::read(&tgz).await.unwrap();
    let packages = json!({"node_modules/demo": demo});
    install(&p, packages.clone()).await;
    let link = tokio_fs_ext::read_to_string(DEMO_LINK).await.unwrap();
    let path = Path::new(link.trim());
    let mut bytes = tokio_fs_ext::read(path).await.unwrap();
    bytes[16] ^= 1; // Leave the size, trailer, index and tail intact.
    tokio_fs_ext::write(path, &bytes).await.unwrap();

    // Keep recovery offline by offering the original verified archive.
    p.write(&tgz, &backup).await.unwrap();
    let q = reopen(&p);
    install(&q, packages).await;
    assert_eq!(q.read(INDEX).await.unwrap().as_ref(), content);
}

#[wasm_bindgen_test]
async fn reopened_relative_store_evicts_the_loaded_pack_or_its_parent() {
    for directory in [false, true] {
        let p = setup(&format!("reopen-store-{directory}"), true).await;
        let base = p.cwd();
        install_demo(&p).await;
        let link = tokio_fs_ext::read_to_string(DEMO_LINK).await.unwrap();
        let path = Path::new(link.trim());
        let q = reopen(&p);
        assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
        q.create_dir("app").await.unwrap();
        q.set_cwd(base.join("app"));
        if directory {
            q.remove_dir_all(path.parent().unwrap()).await.unwrap();
        } else {
            q.remove_file(path).await.unwrap();
        }
        assert_eq!(
            tokio_fs_ext::metadata(path).await.unwrap_err().kind(),
            ErrorKind::NotFound
        );
        missing(&q, base.join(INDEX)).await;
        q.fuse_fs().clear();
        missing(&q, base.join(INDEX)).await;
    }
}

#[wasm_bindgen_test]
async fn file_in_an_upgraded_pack_hides_but_does_not_destroy_local_descendants() {
    let p = setup("directory-to-file", false).await;
    let old = archive(
        &p,
        "demo",
        "1.0.0",
        &[PackFile::new("package/src/index.js", b"old".to_vec())],
    )
    .await;
    let new = archive(
        &p,
        "demo",
        "2.0.0",
        &[PackFile::new("package/src", b"new".to_vec())],
    )
    .await;
    let dir = "node_modules/demo/src/local";
    let note = "node_modules/demo/src/local/note";
    install(&p, json!({"node_modules/demo": old})).await;
    p.create_dir_all(dir).await.unwrap();
    p.write(note, b"keep").await.unwrap();
    install(&p, json!({"node_modules/demo": new})).await;
    for _ in 0..2 {
        assert!(p.metadata("node_modules/demo/src").await.unwrap().is_file());
        assert_eq!(
            p.read(note).await.unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            p.metadata(note).await.unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            p.read_dir(dir).await.unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        p.fuse_fs().clear();
    }
    assert_eq!(tokio_fs_ext::read(note).await.unwrap(), b"keep");
    install(&p, json!({"node_modules/demo": old})).await;
    assert_eq!(p.read(note).await.unwrap().as_ref(), b"keep");
}

// Hold an exclusive handle outside the project's own file locks.
async fn hold(path: &Path) -> web_sys::FileSystemSyncAccessHandle {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{FileSystemDirectoryHandle, FileSystemFileHandle, StorageManager};
    let nav = js_sys::Reflect::get(&js_sys::global(), &"navigator".into()).unwrap();
    let store: StorageManager = js_sys::Reflect::get(&nav, &"storage".into())
        .unwrap()
        .unchecked_into();
    let mut dir: FileSystemDirectoryHandle = JsFuture::from(store.get_directory())
        .await
        .unwrap()
        .unchecked_into();
    for part in path.parent().unwrap().iter().filter(|x| *x != "/") {
        dir = JsFuture::from(dir.get_directory_handle(part.to_str().unwrap()))
            .await
            .unwrap()
            .unchecked_into();
    }
    let file: FileSystemFileHandle =
        JsFuture::from(dir.get_file_handle(path.file_name().unwrap().to_str().unwrap()))
            .await
            .unwrap()
            .unchecked_into();
    JsFuture::from(file.create_sync_access_handle())
        .await
        .unwrap()
        .unchecked_into()
}

async fn interrupted_install(rollback: bool) {
    let p = setup(&format!("locked-publish-{rollback}"), false).await;
    let old = install_demo(&p).await;
    let new = package(&p, "demo", "2.0.0").await;
    let helper = package(&p, "helper", "1.0.0").await;
    let next = json!({"node_modules/demo": new, "node_modules/helper": helper});
    let handle = hold(&p.cwd().join(DEMO_LINK)).await;
    let result = p.install(&lock(next.clone()), &Default::default()).await;
    handle.close();
    assert!(result.is_err());
    let q = reopen(&p);
    // Prove the failure happened after a different link reached disk.
    assert_eq!(q.read(ROOT).await.unwrap().as_ref(), b"1.0.0");
    if rollback {
        install(&q, json!({"node_modules/demo": old})).await;
        q.fuse_fs().clear();
        assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
        missing(&q, ROOT).await;
    } else {
        install(&q, next).await;
        q.fuse_fs().clear();
        assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"2.0.0");
        assert_eq!(q.read(ROOT).await.unwrap().as_ref(), b"1.0.0");
    }
}

#[wasm_bindgen_test]
async fn locked_link_allows_rollback_to_the_last_complete_lockfile() {
    interrupted_install(true).await;
}

#[wasm_bindgen_test]
async fn locked_link_allows_retrying_the_new_lockfile() {
    interrupted_install(false).await;
}

#[wasm_bindgen_test]
async fn repeated_interrupted_publishes_preserve_only_reassigned_links() {
    let p = setup("interrupted-twice", false).await;
    let old = install_demo(&p).await;
    let updated = package(&p, "demo", "2.0.0").await;
    let helper = package(&p, "helper", "1.0.0").await;
    p.create_dir_all("packages/demo").await.unwrap();
    let alias = json!({"link": true, "resolved": "packages/demo"});
    let first = lock(
        json!({"node_modules/demo": updated, "node_modules/helper": helper, "node_modules/alias": alias}),
    );
    let second = lock(json!({"node_modules/demo": updated, "node_modules/another": helper}));
    let handle = hold(&p.cwd().join(DEMO_LINK)).await;
    let failure1 = p.install(&first, &Default::default()).await;
    let failure2 = reopen(&p).install(&second, &Default::default()).await;
    handle.close();
    assert!(failure1.is_err() && failure2.is_err());
    let q = reopen(&p);
    assert_eq!(q.read(ROOT).await.unwrap().as_ref(), b"1.0.0");
    assert_eq!(
        q.read("node_modules/another/index.js")
            .await
            .unwrap()
            .as_ref(),
        b"1.0.0"
    );
    let manual = tokio_fs_ext::read(DEMO_LINK).await.unwrap();
    q.write("node_modules/helper/fuse.link", &manual)
        .await
        .unwrap();
    install(&q, json!({"node_modules/demo": old})).await;
    q.fuse_fs().clear();
    assert_eq!(
        tokio_fs_ext::read("node_modules/helper/fuse.link")
            .await
            .unwrap(),
        manual
    );
    missing(&q, "node_modules/another/index.js").await;
    assert!(
        tokio_fs_ext::metadata("node_modules/alias/fuse.link")
            .await
            .is_err()
    );
    assert!(q.metadata("packages/demo").await.unwrap().is_dir());
}

#[wasm_bindgen_test]
async fn locked_inventory_prevents_changes_but_allows_an_unchanged_install() {
    let p = setup("locked-inventory", false).await;
    let old = install_demo(&p).await;
    let path = p
        .read_dir("stores/.opfs-project")
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.file_name().to_string_lossy().ends_with(".mounts-v2.json"))
        .unwrap()
        .path();
    let helper = package(&p, "helper", "1.0.0").await;
    let handle = hold(&path).await;
    let unchanged = p
        .install(&lock(json!({"node_modules/demo":old})), &Default::default())
        .await;
    let changed = p
        .install(
            &lock(json!({"node_modules/helper":helper})),
            &Default::default(),
        )
        .await;
    handle.close();
    unchanged.unwrap();
    assert!(changed.is_err());
    let q = reopen(&p);
    assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
    missing(&q, ROOT).await;
    install(&q, json!({})).await;
    missing(&q, INDEX).await;
}

#[wasm_bindgen_test]
async fn empty_install_evicts_physical_workspace_children_removed_in_another_instance() {
    let a = setup("both-drop", false).await;
    prepare_workspace(&a).await;
    let b = reopen(&a);
    install(&b, json!({})).await;
    missing(&b, WS_CHILD).await;
    install(&a, json!({})).await;
    missing(&a, WS_CHILD).await;
    missing(&a, NESTED).await;
}

#[wasm_bindgen_test]
async fn parent_and_child_can_retire_the_same_link_concurrently() {
    let parent = setup("both-retire", false).await;
    let root = parent.cwd();
    prepare_workspace(&parent).await;
    let child = reopen(&parent);
    child.set_cwd(root.join("packages/demo"));
    let helper = package(&child, "helper", "1.0.0").await;
    install(&child, json!({"node_modules/helper": helper})).await;
    let opts = Default::default();
    let empty = lock(json!({}));
    // Snapshot the child's cwd before the other install switches directories.
    let mut pending = Box::pin(child.install(&empty, &opts));
    assert!(futures::poll!(&mut pending).is_pending());
    parent.set_cwd(&root);
    let (a, b) = futures::join!(parent.install(&empty, &opts), pending);
    a.unwrap();
    b.unwrap();
    missing(&reopen(&parent), WS_CHILD).await;
}

#[wasm_bindgen_test]
async fn legacy_workspace_omit_checks_the_lockfile_target() {
    for changed in [false, true] {
        let p = setup(&format!("legacy-omit-{changed}"), false).await;
        p.create_dir_all("packages/demo").await.unwrap();
        p.write("packages/demo/index.js", b"before").await.unwrap();
        let mut plan = workspace();
        plan["node_modules/demo"]["dev"] = json!(true);
        install(&p, plan.clone()).await;
        p.remove_dir_all("stores/.opfs-project").await.unwrap();
        if changed {
            p.create_dir_all("packages/manual").await.unwrap();
            p.write("packages/manual/index.js", b"mine").await.unwrap();
            p.write(
                DEMO_LINK,
                format!("{}|dir\n", p.cwd().join("packages/manual").display()),
            )
            .await
            .unwrap();
        }
        let opts = opfs_project::InstallOptions {
            omit: vec![opfs_project::OmitType::Dev],
            ..Default::default()
        };
        let q = reopen(&p);
        q.install(&lock(plan), &opts).await.unwrap();
        if changed {
            assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"mine");
        } else {
            missing(&q, INDEX).await;
        }
        assert_eq!(
            q.read("packages/demo/index.js").await.unwrap().as_ref(),
            b"before"
        );
    }
}

#[wasm_bindgen_test]
async fn reopened_legacy_store_is_read_only_even_from_an_ancestor() {
    let p = setup("ancestor-store", true).await;
    let root = p.cwd();
    let dst = root.join("node_modules/legacy");
    let store_dir = root.join("stores/legacy/-/legacy-1.0.0");
    p.create_dir_all(&store_dir).await.unwrap();
    p.write(store_dir.join("index.js"), b"store").await.unwrap();
    p.create_dir_all(&dst).await.unwrap();
    p.write(
        dst.join("fuse.link"),
        format!("{}|dir\n", store_dir.display()),
    )
    .await
    .unwrap();
    let q = reopen(&p);
    q.set_cwd(root.parent().unwrap());
    assert_eq!(
        q.write(dst.join("index.js"), b"changed")
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        tokio_fs_ext::read(store_dir.join("index.js"))
            .await
            .unwrap(),
        b"store"
    );
}

#[wasm_bindgen_test]
async fn overwritten_pack_is_evicted_after_reopen_and_chdir() {
    let p = setup("overwritten-pack", true).await;
    let root = p.cwd();
    install_demo(&p).await;
    let target = tokio_fs_ext::read_to_string(DEMO_LINK).await.unwrap();
    let q = reopen(&p);
    assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
    q.create_dir("app").await.unwrap();
    q.set_cwd(root.join("app"));
    q.write(target.trim(), b"invalid archive").await.unwrap();
    assert_eq!(
        q.read(root.join(INDEX)).await.unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[wasm_bindgen_test]
async fn cancelled_publish_releases_the_project_and_can_roll_back() {
    use futures::future::{Either, select};
    use std::time::Duration;
    use wasmtimer::tokio::{sleep, timeout};

    let p = setup("cancel-publish", false).await;
    let old = install_demo(&p).await;
    let helper = package(&p, "helper", "1.0.0").await;
    let next = lock(json!({"node_modules/helper": helper}));
    let opts = Default::default();
    // Keep retirement of demo pending while the new link reaches disk.
    let handle = hold(&p.cwd().join(DEMO_LINK)).await;
    let visible = async {
        let q = reopen(&p);
        loop {
            if let Ok(bytes) = q.read(ROOT).await
                && bytes.as_ref() == b"1.0.0"
            {
                break;
            }
            q.fuse_fs().clear();
            sleep(Duration::from_millis(1)).await;
        }
    };
    let pending = Box::pin(p.install(&next, &opts));
    match select(Box::pin(visible), pending).await {
        Either::Left((_, pending)) => drop(pending),
        Either::Right((result, _)) => panic!("install finished before cancellation: {result:?}"),
    }
    handle.close();
    let q = reopen(&p);
    timeout(
        Duration::from_secs(5),
        install(&q, json!({"node_modules/demo": old})),
    )
    .await
    .unwrap();
    assert_eq!(q.read(INDEX).await.unwrap().as_ref(), b"1.0.0");
    missing(&q, ROOT).await;
}
