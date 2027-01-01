//! Uncompressed single-file `.pack` container.
//!
//! Layout (`PACK_VERSION = 1`, zero fixed padding, single-pass streamed write):
//! - `[0 .. index_offset)`             Payload (uncompressed file bytes)
//! - `[index_offset .. meta_offset)`   Compact Binary Index (sorted UTF-8 arena)
//! - `[meta_offset .. trailer_start)`  Meta (`u16 fp_len | utf8 fingerprint | u32 payload_crc32`)
//! - `[file_size - 48 .. file_size)`   48B Fixed Trailer (atomic commit point)

pub(crate) mod format;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) mod cache;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) mod opfs_io;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) mod writer;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use cache::{
    DEFAULT_PACK_INDEX_CACHE_MAX_BYTES, DEFAULT_SMALL_PACK_CACHE_MAX_BYTES, PackCache, PackStamp,
    verify_install_pack,
};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use format::{pack_path_for_hash, pack_ref_path};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use writer::{
    PackWriteError, adaptive_staging_bytes, stream_tgz_to_pack, stream_tgz_to_pack_with_store_hint,
};
