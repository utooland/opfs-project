//! opfs-project — OPFS filesystem with fuse-link indirection and
//! lazy package installation for WASM applications.
//!
//! Pure-Rust modules (`path_util`, `lru`, `pack::format`) compile and run unit
//! tests natively on host targets; OPFS/browser modules are gated to `wasm32-unknown-unknown`.

#![cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]

// ── platform-independent modules ─────────────────────────────────────────

pub(crate) mod lru;
pub(crate) mod pack;
pub(crate) mod path_util;

// ── wasm32-unknown-unknown modules ───────────────────────────────────────

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod archive;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod config;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod error;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod fuse_fs;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod mounts;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod package_lock;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod package_manager;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod project;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub mod store;

// ── re-exports ───────────────────────────────────────────────────────────

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use config::Config;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use error::{OpfsError, VerifyResult};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use fuse_fs::MutationKind;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use package_manager::{InstallOptions, OmitType};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use project::{OpfsProject, ProjectDirEntry};

// ── test utilities ───────────────────────────────────────────────────────

#[cfg(all(test, target_family = "wasm", target_os = "unknown"))]
pub mod test_utils {
    use std::sync::Once;

    static INIT: Once = Once::new();

    /// Initialise tracing-web for browser-based tests.
    pub fn init_tracing() {
        INIT.call_once(|| {
            use tracing_subscriber::{
                fmt::{self, format::FmtSpan},
                layer::SubscriberExt,
                registry,
                util::SubscriberInitExt,
            };
            use tracing_web::MakeWebConsoleWriter;

            let fmt_layer = fmt::layer()
                .without_time()
                .with_span_events(FmtSpan::CLOSE)
                .with_writer(MakeWebConsoleWriter::new());

            registry().with(fmt_layer).init();
        });
    }
}
