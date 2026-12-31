# OPFS Project

A Rust library for managing npm-style projects on the Origin Private File System (OPFS) in WebAssembly. Provides fuse-link indirection, a content-addressable store, and streaming tgz extraction.

## Features

- **Struct-based API** — all state owned by `OpfsProject` (config, caches, store)
- **Fuse links** — `fuse.link` files map `node_modules/<pkg>/` to packs, workspaces or legacy directories
- **Streaming extraction** — the installer streams each tgz into an indexed `.pack` archive
- **Reuse** — re-installs can reuse validated packs and migrate verified legacy tgz files
- **Async I/O** — project methods expose the same virtual paths for reads, listings and metadata

## Architecture

```
OpfsProject
├── Config         — store root, cache budgets
├── FuseFs         — link resolution, pack indexes and file caches
└── Store          — package storage paths, downloads and integrity checks
```

### Read path

```
read("node_modules/pkg/index.js")
  → find the nearest mounted package
  → look up index.js in its pack or resolve a directory link
  → read the file bytes, falling back to local additions when appropriate
```

## Usage

```rust
use opfs_project::{OpfsProject, Config};

let project = OpfsProject::default();

// Fuse-aware reads (transparent redirection under node_modules)
let content = project.read("node_modules/react/index.js").await?;
let entries = project.read_dir("node_modules/react/lib").await?;

// Query metadata through the project when entries can point into a mounted pack.
for entry in project.read_dir_with_metadata("node_modules/react").await? {
    let metadata = entry.metadata().await?;
    println!("{} ({} bytes)", entry.path().display(), metadata.len());
}

// Install from package-lock.json
use opfs_project::package_lock::PackageLock;
let lock = PackageLock::from_json(json_str)?;
project.install(&lock, &Default::default()).await?;
```

`read_dir` retains the raw `tokio_fs_ext::DirEntry` return type. Its `metadata()`
method only sees physical OPFS files. Use `project.metadata(entry.path())` with
those entries, or use `read_dir_with_metadata` for lazy project-aware metadata.

If a store is removed, local files under the mount remain readable. Archive-only
files need a reinstall. Corruption and other I/O errors still propagate to the caller.

On warm installs, archives larger than 32 KiB defer payload verification to
individual file reads. If a read detects a persistent CRC mismatch, it evicts
the damaged pack and returns an error. Reinstall before retrying that read.

## Updating dependencies

Pass the complete lockfile to `install`. A package that disappears from the
lockfile, including a nested dependency hoisted to the root, can lose its old
mount. The installer stores the registry mount paths and their pack targets in
`<store_root>/.opfs-project/<project-id>.mounts-v1.json`. The project ID is
derived from the working directory at the start of the install. Projects that
share a store keep separate records.

The installer prepares the archives before changing the mounts. A download
failure leaves the previous links in place. A later error while publishing
links can leave a partial update. Retry the install with the complete lockfile.
When retiring a previously recorded registry link, the installer checks that
it still points to the recorded pack. User files alongside the link are kept.

## Configuration

| Field | Default | Description |
|-------|---------|-------------|
| `store_root` | `/stores` | Pack store, resolved relative to the install working directory if needed |
| `fuse_cache_max_entries` | 10,000 | Fuse-link path cache capacity |
| `max_concurrent_downloads` | 20 | Parallel HTTP downloads |
| `download_retries` | 3 | Retry count for failed downloads |
| `retry_base_delay_ms` | 500 | Exponential backoff base delay |

## Testing

```bash
# native tests
cargo test

# wasm tests (requires chromedriver)
brew install --cask chromedriver  # macOS
CHROMEDRIVER=$(which chromedriver) cargo test --target wasm32-unknown-unknown

# interactive wasm tests
brew install wasm-pack
wasm-pack test --chrome
```

## License

MIT
