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
If an upgrade replaces a directory with a file, reads, listings and metadata
queries below that file return `NotADirectory`. Local files remain on disk
and become visible again when the mounted package exposes a directory there.

On warm installs, the installer checks the trailer, fingerprint and index of
every archive. It checks the full payload for small archives and for large
archives whose size or modification time changed or was never recorded.
Unchanged archives larger than 32 KiB reuse the result of the previous check.
Every file read still checks the entry CRC, including on filesystems where
two writes can share a timestamp. A persistent mismatch evicts the damaged
archive and returns an error. Reinstall before retrying that read.

## Updating dependencies

Pass the complete lockfile to `install`. The installer uses the Web Locks API
to serialize installs at the same project root and in its subprojects across
workers and tabs. Sibling projects can install concurrently.

The installer records registry packs and workspace aliases in
`<store_root>/.opfs-project/<project-id>.mounts-v2.json`. The ID comes from
the working directory at the start of the install. Projects sharing a store
keep separate records. The installer can read v1 registry records. On the
first upgrade without a record it also checks nested links under active
packages and workspaces, leaving unknown top-level packages alone.

Downloads finish before links change. The installer records the proposed
mounts before publishing them. An error during publication can leave a
partial tree. Run `install` again with the desired complete lockfile, including
the previous one to roll back. The next install checks the interrupted
update against the links on disk. It retires a link only when its kind and
target still match and no other project in the store claims the same link.
Workspace sources and local files alongside the links are preserved.

Reopen a project with the same store configuration to keep writing through
workspace aliases after changing directories. Legacy `.tgz` files lack the
registry origin in their cache key. Offline migration requires an `integrity`
or `shasum` in the lockfile. Without one, the installer needs a pack already
associated with the requested URL or a successful registry download.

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
