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
