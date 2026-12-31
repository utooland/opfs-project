//! Pure-Rust binary format codec and tar path helpers for `.pack`.
//!
//! Compiles and passes `cargo test` natively without a browser/WASM runtime.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Error, ErrorKind};
use std::path::{Component, Path, PathBuf};

use data_encoding::HEXLOWER;
use sha2::{Digest, Sha256};

use crate::path_util::{has_disallowed_tar_prefix, is_valid_package_name, normalize_rel_path};

pub(crate) const PACK_MAGIC: [u8; 4] = *b"OPPK";
pub(crate) const PACK_VERSION: u32 = 1;
pub(crate) const PACK_TRAILER_LEN: u64 = 48;
/// Maximum legal encoded meta section size (`u16` len + `u16::MAX` UTF-8 fingerprint + `u32` payload CRC32).
pub(crate) const PACK_MAX_META_LEN: u64 = 2 + (u16::MAX as u64) + 4;
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) const PACK_TAIL_READ_BYTES: u64 = 32 * 1024;

const PACK_STEM_MAX_LEN: usize = 80;

// Minimum encoded record sizes for OOM-safe decoder validation under panic=abort.
const MIN_FILE_REC_BYTES: usize = 24;
const MIN_DIR_REC_BYTES: usize = 16;
const MIN_CHILD_REC_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrailerBounds {
    pub index_offset: u64,
    pub index_len: u64,
    pub meta_offset: u64,
    pub meta_len: u64,
    pub index_crc32: u32,
    pub meta_crc32: u32,
    pub file_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PackFileSpan {
    pub offset: u64,
    pub len: u32,
    pub crc32: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackMeta {
    pub fingerprint: Box<str>,
    pub payload_crc32: u32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactFileEntry {
    pub path_off: u32,
    pub path_len: u16,
    pub offset: u64,
    pub len: u32,
    pub crc32: u32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactDirEntry {
    pub path_off: u32,
    pub path_len: u16,
    pub child_start: u32,
    pub child_len: u32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactDirChild {
    pub name_off: u32,
    pub name_len: u16,
    pub is_dir: bool,
}

/// Pure-Rust `Send + Sync` compact index with a single UTF-8 arena and
/// strictly sorted slices for O(log N) lookup and minimal heap fragmentation.
#[derive(Debug)]
pub(crate) struct CompactPackIndex {
    str_arena: Box<[u8]>,
    files: Box<[CompactFileEntry]>,
    dirs: Box<[CompactDirEntry]>,
    dir_children: Box<[CompactDirChild]>,
    #[cfg_attr(
        not(all(target_family = "wasm", target_os = "unknown")),
        allow(dead_code)
    )]
    pub estimated_bytes: usize,
}

impl CompactPackIndex {
    #[inline]
    fn arena_str(&self, off: u32, len: u16) -> &str {
        let start = off as usize;
        let end = start + len as usize;
        // Validated during decode_compact_index against UTF-8 and arena bounds.
        std::str::from_utf8(&self.str_arena[start..end]).unwrap_or("")
    }

    pub(crate) fn find_file(&self, rel_path: &str) -> Option<PackFileSpan> {
        let idx = self
            .files
            .binary_search_by(|e| self.arena_str(e.path_off, e.path_len).cmp(rel_path))
            .ok()?;
        let entry = &self.files[idx];
        Some(PackFileSpan {
            offset: entry.offset,
            len: entry.len,
            crc32: entry.crc32,
        })
    }

    pub(crate) fn has_dir(&self, rel_path: &str) -> bool {
        self.dirs
            .binary_search_by(|d| self.arena_str(d.path_off, d.path_len).cmp(rel_path))
            .is_ok()
    }

    #[cfg_attr(
        not(all(target_family = "wasm", target_os = "unknown")),
        allow(dead_code)
    )]
    pub(crate) fn dir_children(&self, rel_path: &str) -> Option<Vec<(&str, bool)>> {
        let idx = self
            .dirs
            .binary_search_by(|d| self.arena_str(d.path_off, d.path_len).cmp(rel_path))
            .ok()?;
        let dir = &self.dirs[idx];
        let start = dir.child_start as usize;
        let end = start + dir.child_len as usize;
        let children = self.dir_children[start..end]
            .iter()
            .map(|c| (self.arena_str(c.name_off, c.name_len), c.is_dir))
            .collect();
        Some(children)
    }

    #[cfg(test)]
    pub(crate) fn file_count(&self) -> usize {
        self.files.len()
    }
}

// ── naming & tar path helpers ────────────────────────────────────────────

pub(crate) fn pack_stem(tgz_url: &str) -> String {
    let without_frag = tgz_url.split('#').next().unwrap_or(tgz_url);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let file_name = without_query.rsplit('/').next().unwrap_or("package.tgz");
    let raw_stem = file_name.strip_suffix(".tgz").unwrap_or(file_name);

    let mut sanitized = String::with_capacity(raw_stem.len().min(PACK_STEM_MAX_LEN));
    for ch in raw_stem.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    while sanitized.starts_with('.') {
        sanitized.remove(0);
    }
    if sanitized.is_empty() {
        sanitized.push_str("package");
    }

    if sanitized.len() > PACK_STEM_MAX_LEN {
        let digest = format!("{:08x}", crc32fast::hash(tgz_url.as_bytes()));
        let cut = PACK_STEM_MAX_LEN - 9;
        format!("{}-{digest}", &sanitized[..cut])
    } else {
        sanitized
    }
}

fn validate_pack_package_name(name: &str) -> io::Result<()> {
    if is_valid_package_name(name) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::InvalidInput,
            format!("invalid package name for store path: {name:?}"),
        ))
    }
}

#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) fn pack_path_for_hash(
    store_root: &Path,
    name: &str,
    tgz_url: &str,
    hash16: &str,
) -> io::Result<PathBuf> {
    validate_pack_package_name(name)?;
    let stem = pack_stem(tgz_url);
    Ok(store_root
        .join(name)
        .join("-")
        .join(format!("{stem}-{hash16}.pack")))
}

#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) fn pack_ref_path(store_root: &Path, name: &str, tgz_url: &str) -> io::Result<PathBuf> {
    validate_pack_package_name(name)?;
    let stem = pack_stem(tgz_url);
    let url_digest = Sha256::digest(tgz_url.as_bytes());
    let url_hash16 = HEXLOWER.encode(&url_digest[..8]);
    Ok(store_root
        .join(name)
        .join("-")
        .join(format!("{stem}-{url_hash16}.pack.ref")))
}

/// Strip the top-level wrapper segment (e.g. `package/` or `./package/`).
///
/// When stripping yields an empty remainder:
/// - `is_dir == true` returns `Ok(None)` so top-level `package/` does not become
///   a phantom directory inside `node_modules/<pkg>`. (This matches `tar --strip-components=1`
///   and intentionally drops top-level dirs in unprefixed bare tarballs.)
/// - `is_dir == false` preserves the single-segment filename for bare-file tarballs.
pub(crate) fn normalize_tar_entry_path(path: &Path, is_dir: bool) -> io::Result<Option<String>> {
    if has_disallowed_tar_prefix(path) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("malicious path in tar entry: {}", path.display()),
        ));
    }

    let mut comps = path
        .components()
        .skip_while(|c| matches!(c, Component::CurDir));
    let first = comps.next();
    let rest: PathBuf = comps.filter(|c| !matches!(c, Component::CurDir)).collect();

    let normalized = if !rest.as_os_str().is_empty() {
        rest
    } else if !is_dir && let Some(first) = first {
        PathBuf::from(first.as_os_str())
    } else {
        return Ok(None);
    };

    let rel = normalize_rel_path(&normalized).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("invalid path in tar entry: {}", path.display()),
        )
    })?;
    if rel.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rel))
    }
}

// ── binary codec helpers ─────────────────────────────────────────────────

fn push_str_u16(out: &mut Vec<u8>, s: &str) -> io::Result<()> {
    let len = u16::try_from(s.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, format!("string too long: {s}")))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn read_u8(buf: &[u8], cur: &mut usize) -> io::Result<u8> {
    let v = *buf
        .get(*cur)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "truncated pack data (u8)"))?;
    *cur += 1;
    Ok(v)
}

fn read_u16(buf: &[u8], cur: &mut usize) -> io::Result<u16> {
    let end = cur
        .checked_add(2)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack offset overflow"))?;
    let s = buf
        .get(*cur..end)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "truncated pack data (u16)"))?;
    *cur = end;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(buf: &[u8], cur: &mut usize) -> io::Result<u32> {
    let end = cur
        .checked_add(4)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack offset overflow"))?;
    let s = buf
        .get(*cur..end)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "truncated pack data (u32)"))?;
    *cur = end;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(buf: &[u8], cur: &mut usize) -> io::Result<u64> {
    let end = cur
        .checked_add(8)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack offset overflow"))?;
    let s = buf
        .get(*cur..end)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "truncated pack data (u64)"))?;
    *cur = end;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_str_u16(buf: &[u8], cur: &mut usize) -> io::Result<Box<str>> {
    let len = read_u16(buf, cur)? as usize;
    let end = cur
        .checked_add(len)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack offset overflow"))?;
    let s = buf
        .get(*cur..end)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "truncated pack data (str)"))?;
    *cur = end;
    let text = std::str::from_utf8(s)
        .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid utf-8 in pack"))?;
    Ok(Box::from(text))
}

pub(crate) fn encode_trailer(bounds: TrailerBounds) -> [u8; PACK_TRAILER_LEN as usize] {
    let mut trailer = [0u8; PACK_TRAILER_LEN as usize];
    trailer[0..8].copy_from_slice(&bounds.index_offset.to_le_bytes());
    trailer[8..16].copy_from_slice(&bounds.index_len.to_le_bytes());
    trailer[16..24].copy_from_slice(&bounds.meta_offset.to_le_bytes());
    trailer[24..32].copy_from_slice(&bounds.meta_len.to_le_bytes());
    trailer[32..36].copy_from_slice(&bounds.index_crc32.to_le_bytes());
    trailer[36..40].copy_from_slice(&bounds.meta_crc32.to_le_bytes());
    trailer[40..44].copy_from_slice(&PACK_VERSION.to_le_bytes());
    trailer[44..48].copy_from_slice(&PACK_MAGIC);
    trailer
}

pub(crate) fn parse_trailer(trailer: &[u8], file_size: u64) -> io::Result<TrailerBounds> {
    if trailer.len() != PACK_TRAILER_LEN as usize {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "invalid pack trailer length",
        ));
    }
    if trailer[44..48] != PACK_MAGIC {
        return Err(Error::new(ErrorKind::InvalidData, "invalid pack magic"));
    }
    let version = u32::from_le_bytes([trailer[40], trailer[41], trailer[42], trailer[43]]);
    if version != PACK_VERSION {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("unsupported pack version: {version}"),
        ));
    }

    let mut cur = 0usize;
    let index_offset = read_u64(trailer, &mut cur)?;
    let index_len = read_u64(trailer, &mut cur)?;
    let meta_offset = read_u64(trailer, &mut cur)?;
    let meta_len = read_u64(trailer, &mut cur)?;
    let index_crc32 = read_u32(trailer, &mut cur)?;
    let meta_crc32 = read_u32(trailer, &mut cur)?;

    let trailer_start = file_size
        .checked_sub(PACK_TRAILER_LEN)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack file too small"))?;

    if index_offset.checked_add(index_len) != Some(meta_offset)
        || meta_offset.checked_add(meta_len) != Some(trailer_start)
    {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack section bounds mismatch",
        ));
    }

    if meta_len > PACK_MAX_META_LEN {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("pack meta section exceeds maximum length: {meta_len}"),
        ));
    }

    Ok(TrailerBounds {
        index_offset,
        index_len,
        meta_offset,
        meta_len,
        index_crc32,
        meta_crc32,
        file_size,
    })
}

/// Validated view over the trailing `[tail_start .. file_size)` read of a `.pack` file.
///
/// Centralizes tail length validation, trailer parsing, and non-underflowing section slicing
/// across `PackCache`, `has_valid_pack`, and `verify_pack_via_sync_handle`.
#[derive(Debug)]
pub(crate) struct TailWindow<'a> {
    tail: &'a [u8],
    tail_start: u64,
    file_size: u64,
}

impl<'a> TailWindow<'a> {
    pub(crate) fn new(tail: &'a [u8], tail_start: u64, file_size: u64) -> io::Result<Self> {
        let expected_len = file_size
            .checked_sub(tail_start)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid pack tail range"))?;
        if expected_len < PACK_TRAILER_LEN as usize || tail.len() != expected_len {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "short read on pack tail",
            ));
        }
        Ok(Self {
            tail,
            tail_start,
            file_size,
        })
    }

    pub(crate) fn parse_trailer(&self) -> io::Result<TrailerBounds> {
        let trailer_start = self.tail.len() - PACK_TRAILER_LEN as usize;
        parse_trailer(&self.tail[trailer_start..], self.file_size)
    }

    /// Return `&tail[s..e]` when `[start .. end)` lies completely within this tail window.
    pub(crate) fn slice_if_covered(&self, start: u64, end: u64) -> Option<&'a [u8]> {
        if start < self.tail_start || end < start || end > self.file_size {
            return None;
        }
        let s = usize::try_from(start - self.tail_start).ok()?;
        let e = usize::try_from(end - self.tail_start).ok()?;
        self.tail.get(s..e)
    }

    /// Split `[start .. end)` into `(uncovered_prefix_range, tail_overlap_slice)`.
    /// Never underflows even when `end <= tail_start`.
    pub(crate) fn split_range(&self, start: u64, end: u64) -> (Option<(u64, u64)>, &'a [u8]) {
        if end <= start {
            return (None, &[]);
        }
        if let Some(slice) = self.slice_if_covered(start, end) {
            return (None, slice);
        }
        let prefix_end = end.min(self.tail_start);
        let prefix = if start < prefix_end {
            Some((start, prefix_end))
        } else {
            None
        };
        let overlap = if end > self.tail_start {
            let overlap_start = start.max(self.tail_start);
            self.slice_if_covered(overlap_start, end).unwrap_or(&[])
        } else {
            &[]
        };
        (prefix, overlap)
    }

    pub(crate) fn tail_start(&self) -> u64 {
        self.tail_start
    }
}

pub(crate) fn encode_meta(fingerprint: &str, payload_crc32: u32) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(2 + fingerprint.len() + 4);
    push_str_u16(&mut out, fingerprint)?;
    out.extend_from_slice(&payload_crc32.to_le_bytes());
    Ok(out)
}

pub(crate) fn decode_meta(meta_bytes: &[u8], bounds: TrailerBounds) -> io::Result<PackMeta> {
    if crc32fast::hash(meta_bytes) != bounds.meta_crc32 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack meta CRC32 mismatch",
        ));
    }
    let mut cur = 0usize;
    let fingerprint = read_str_u16(meta_bytes, &mut cur)?;
    let payload_crc32 = read_u32(meta_bytes, &mut cur)?;
    if cur != meta_bytes.len() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "trailing bytes in pack meta",
        ));
    }
    Ok(PackMeta {
        fingerprint,
        payload_crc32,
    })
}

pub(crate) fn encode_compact_index(
    files_map: &BTreeMap<String, (u64, u32, u32)>,
    explicit_dirs: &BTreeSet<String>,
) -> io::Result<Vec<u8>> {
    let mut dirs_children: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    dirs_children.entry(String::new()).or_default();

    let register_dir = |dirs: &mut BTreeMap<String, BTreeMap<String, bool>>, dir_path: &str| {
        let mut parent = String::new();
        for part in dir_path.split('/') {
            if part.is_empty() {
                continue;
            }
            dirs.entry(parent.clone())
                .or_default()
                .insert(part.to_string(), true);
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(part);
            dirs.entry(parent.clone()).or_default();
        }
    };

    for dir_path in explicit_dirs {
        register_dir(&mut dirs_children, dir_path);
    }
    for path in files_map.keys() {
        if let Some((parent, _)) = path.rsplit_once('/') {
            register_dir(&mut dirs_children, parent);
        }
    }

    // Directory wins over same-named file to guarantee strict files/dirs disjointness.
    let valid_files: Vec<(&String, &(u64, u32, u32))> = files_map
        .iter()
        .filter(|(path, _)| !dirs_children.contains_key(path.as_str()))
        .collect();

    for (path, _) in &valid_files {
        let (parent, name) = match path.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", path.as_str()),
        };
        dirs_children
            .entry(parent.to_string())
            .or_default()
            .entry(name.to_string())
            .or_insert(false);
    }

    let mut str_arena = Vec::new();
    let mut file_slices: HashMap<&str, (u32, u16)> = HashMap::with_capacity(valid_files.len());
    let mut file_records = Vec::with_capacity(valid_files.len());

    for &(path, &(offset, len, crc32)) in &valid_files {
        let path_off = u32::try_from(str_arena.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "pack arena overflow"))?;
        let path_len = u16::try_from(path.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "path too long in pack"))?;
        str_arena.extend_from_slice(path.as_bytes());
        file_slices.insert(path.as_str(), (path_off, path_len));
        file_records.push((path_off, path_len, offset, len, crc32));
    }

    let mut dir_slices: HashMap<&str, (u32, u16)> = HashMap::with_capacity(dirs_children.len());
    let mut dir_records = Vec::with_capacity(dirs_children.len());
    let mut child_records = Vec::new();

    for dir_path in dirs_children.keys() {
        let path_off = u32::try_from(str_arena.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "pack arena overflow"))?;
        let path_len = u16::try_from(dir_path.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "dir path too long in pack"))?;
        str_arena.extend_from_slice(dir_path.as_bytes());
        dir_slices.insert(dir_path.as_str(), (path_off, path_len));
    }

    for (dir_path, children) in &dirs_children {
        let &(dir_off, dir_len) = dir_slices.get(dir_path.as_str()).expect("dir interned");
        let child_start = u32::try_from(child_records.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "too many dir children"))?;
        let child_len = u32::try_from(children.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "too many entries in dir"))?;
        dir_records.push((dir_off, dir_len, child_start, child_len));

        for (name, &is_dir) in children {
            let full = if dir_path.is_empty() {
                name.clone()
            } else {
                format!("{dir_path}/{name}")
            };
            let name_len = u16::try_from(name.len())
                .map_err(|_| Error::new(ErrorKind::InvalidInput, "entry name too long"))?;
            let name_off = if is_dir {
                let &(full_off, full_len) = dir_slices.get(full.as_str()).expect("dir interned");
                full_off + (full_len - name_len) as u32
            } else if let Some(&(full_off, full_len)) = file_slices.get(full.as_str()) {
                full_off + (full_len - name_len) as u32
            } else {
                let off = u32::try_from(str_arena.len())
                    .map_err(|_| Error::new(ErrorKind::InvalidInput, "pack arena overflow"))?;
                str_arena.extend_from_slice(name.as_bytes());
                off
            };
            child_records.push((name_off, name_len, is_dir));
        }
    }

    let file_count = u32::try_from(file_records.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "too many files in pack"))?;
    let dir_count = u32::try_from(dir_records.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "too many dirs in pack"))?;
    let total_children = u32::try_from(child_records.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "too many children in pack"))?;
    let arena_len = u32::try_from(str_arena.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "pack arena overflow"))?;

    let total_size = 16
        + str_arena.len()
        + file_records.len() * MIN_FILE_REC_BYTES
        + dir_records.len() * MIN_DIR_REC_BYTES
        + child_records.len() * MIN_CHILD_REC_BYTES;
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(&file_count.to_le_bytes());
    out.extend_from_slice(&dir_count.to_le_bytes());
    out.extend_from_slice(&total_children.to_le_bytes());
    out.extend_from_slice(&arena_len.to_le_bytes());
    out.extend_from_slice(&str_arena);

    for (path_off, path_len, offset, len, crc32) in file_records {
        out.extend_from_slice(&path_off.to_le_bytes());
        out.extend_from_slice(&path_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
    }
    for (path_off, path_len, child_start, child_len) in dir_records {
        out.extend_from_slice(&path_off.to_le_bytes());
        out.extend_from_slice(&path_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&child_start.to_le_bytes());
        out.extend_from_slice(&child_len.to_le_bytes());
    }
    for (name_off, name_len, is_dir) in child_records {
        out.extend_from_slice(&name_off.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.push(if is_dir { 1 } else { 0 });
        out.push(0);
    }

    Ok(out)
}

fn validate_arena_utf8(arena: &[u8], off: u32, len: u16) -> io::Result<&str> {
    let start = off as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "arena slice overflow"))?;
    let slice = arena
        .get(start..end)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "arena slice out of bounds"))?;
    std::str::from_utf8(slice)
        .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid utf-8 in arena"))
}

pub(crate) fn decode_compact_index(
    index_bytes: &[u8],
    bounds: TrailerBounds,
) -> io::Result<CompactPackIndex> {
    if crc32fast::hash(index_bytes) != bounds.index_crc32 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack index CRC32 mismatch",
        ));
    }
    let mut cur = 0usize;
    let file_count = read_u32(index_bytes, &mut cur)? as usize;
    let dir_count = read_u32(index_bytes, &mut cur)? as usize;
    let total_children = read_u32(index_bytes, &mut cur)? as usize;
    let arena_len = read_u32(index_bytes, &mut cur)? as usize;

    let remaining = index_bytes.len().saturating_sub(cur);
    let required = arena_len
        .checked_add(
            file_count
                .checked_mul(MIN_FILE_REC_BYTES)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "file_count overflow"))?,
        )
        .and_then(|v| {
            v.checked_add(
                dir_count
                    .checked_mul(MIN_DIR_REC_BYTES)
                    .ok_or_else(|| Error::new(ErrorKind::InvalidData, "dir_count overflow"))
                    .ok()?,
            )
        })
        .and_then(|v| {
            v.checked_add(
                total_children
                    .checked_mul(MIN_CHILD_REC_BYTES)
                    .ok_or_else(|| Error::new(ErrorKind::InvalidData, "child_count overflow"))
                    .ok()?,
            )
        })
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "pack index size overflow"))?;

    if required != remaining {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "pack index size mismatch",
        ));
    }

    let arena_end = cur + arena_len;
    let str_arena: Box<[u8]> = index_bytes[cur..arena_end].into();
    cur = arena_end;

    let mut files = Vec::with_capacity(file_count);
    let mut prev_file: Option<(u32, u16)> = None;
    for _ in 0..file_count {
        let path_off = read_u32(index_bytes, &mut cur)?;
        let path_len = read_u16(index_bytes, &mut cur)?;
        let _reserved = read_u16(index_bytes, &mut cur)?;
        let offset = read_u64(index_bytes, &mut cur)?;
        let len = read_u32(index_bytes, &mut cur)?;
        let crc32 = read_u32(index_bytes, &mut cur)?;

        let path_str = validate_arena_utf8(&str_arena, path_off, path_len)?;
        if let Some((po, pl)) = prev_file {
            let prev = validate_arena_utf8(&str_arena, po, pl)?;
            if prev >= path_str {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "pack index files not strictly sorted",
                ));
            }
        }
        prev_file = Some((path_off, path_len));

        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > bounds.index_offset)
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "pack file entry exceeds payload bounds",
            ));
        }
        files.push(CompactFileEntry {
            path_off,
            path_len,
            offset,
            len,
            crc32,
        });
    }

    let mut dirs = Vec::with_capacity(dir_count);
    let mut prev_dir: Option<(u32, u16)> = None;
    for _ in 0..dir_count {
        let path_off = read_u32(index_bytes, &mut cur)?;
        let path_len = read_u16(index_bytes, &mut cur)?;
        let _reserved = read_u16(index_bytes, &mut cur)?;
        let child_start = read_u32(index_bytes, &mut cur)?;
        let child_len = read_u32(index_bytes, &mut cur)?;

        let dir_str = validate_arena_utf8(&str_arena, path_off, path_len)?;
        if let Some((po, pl)) = prev_dir {
            let prev = validate_arena_utf8(&str_arena, po, pl)?;
            if prev >= dir_str {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "pack index dirs not strictly sorted",
                ));
            }
        }
        prev_dir = Some((path_off, path_len));

        if (child_start as usize)
            .checked_add(child_len as usize)
            .is_none_or(|end| end > total_children)
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "pack dir children out of bounds",
            ));
        }
        dirs.push(CompactDirEntry {
            path_off,
            path_len,
            child_start,
            child_len,
        });
    }

    let mut dir_children = Vec::with_capacity(total_children);
    for _ in 0..total_children {
        let name_off = read_u32(index_bytes, &mut cur)?;
        let name_len = read_u16(index_bytes, &mut cur)?;
        let is_dir = read_u8(index_bytes, &mut cur)? != 0;
        let _reserved = read_u8(index_bytes, &mut cur)?;
        validate_arena_utf8(&str_arena, name_off, name_len)?;
        dir_children.push(CompactDirChild {
            name_off,
            name_len,
            is_dir,
        });
    }

    let estimated_bytes = std::mem::size_of::<CompactPackIndex>()
        + str_arena.len()
        + files.len() * std::mem::size_of::<CompactFileEntry>()
        + dirs.len() * std::mem::size_of::<CompactDirEntry>()
        + dir_children.len() * std::mem::size_of::<CompactDirChild>();

    Ok(CompactPackIndex {
        str_arena,
        files: files.into_boxed_slice(),
        dirs: dirs.into_boxed_slice(),
        dir_children: dir_children.into_boxed_slice(),
        estimated_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pack_stem_sanitization_and_truncation() {
        assert_eq!(
            pack_stem("https://reg.example.com/pkg/-/foo-1.0.0.tgz?token=a/b&sig=1#frag"),
            "foo-1.0.0"
        );
        assert_eq!(
            pack_stem("https://reg.example.com/pkg/-/.hidden.tgz"),
            "hidden"
        );
        let long_url = format!("https://reg.example.com/p/-/{}.tgz", "a".repeat(150));
        let stem = pack_stem(&long_url);
        assert_eq!(stem.len(), PACK_STEM_MAX_LEN);
        assert!(!stem.contains('?'));
        assert!(!stem.contains('#'));
    }

    #[test]
    fn test_normalize_tar_entry_path_matrix() {
        assert_eq!(
            normalize_tar_entry_path(Path::new("./"), true).unwrap(),
            None
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("./package/"), true).unwrap(),
            None
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/."), true).unwrap(),
            None
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/empty_sub/"), true).unwrap(),
            Some("empty_sub".to_string())
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("bare_empty/"), true).unwrap(),
            None
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("bare.js"), false).unwrap(),
            Some("bare.js".to_string())
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("./package/src/index.js"), false).unwrap(),
            Some("src/index.js".to_string())
        );
        assert!(normalize_tar_entry_path(Path::new("/etc/passwd"), false).is_err());
        assert!(normalize_tar_entry_path(Path::new("package/../escape.js"), false).is_err());
    }

    #[test]
    fn test_trailer_meta_and_compact_index_roundtrip_and_guards() {
        let mut files = BTreeMap::new();
        files.insert("a".to_string(), (0, 1, 0x1111_1111));
        files.insert("a/b.js".to_string(), (1, 2, 0x2222_2222));
        files.insert("package.json".to_string(), (3, 10, 0x3333_3333));
        let mut dirs = BTreeSet::new();
        dirs.insert("empty_sub".to_string());

        let idx_bytes = encode_compact_index(&files, &dirs).unwrap();
        let meta_bytes = encode_meta("sha512-abc", 0xdead_beef).unwrap();
        let payload_len = 13u64;
        let bounds = TrailerBounds {
            index_offset: payload_len,
            index_len: idx_bytes.len() as u64,
            meta_offset: payload_len + idx_bytes.len() as u64,
            meta_len: meta_bytes.len() as u64,
            index_crc32: crc32fast::hash(&idx_bytes),
            meta_crc32: crc32fast::hash(&meta_bytes),
            file_size: payload_len
                + idx_bytes.len() as u64
                + meta_bytes.len() as u64
                + PACK_TRAILER_LEN,
        };

        let trailer = encode_trailer(bounds);
        let parsed = parse_trailer(&trailer, bounds.file_size).unwrap();
        assert_eq!(parsed, bounds);
        let meta = decode_meta(&meta_bytes, bounds).unwrap();
        assert_eq!(meta.fingerprint.as_ref(), "sha512-abc");
        assert_eq!(meta.payload_crc32, 0xdead_beef);

        let idx = decode_compact_index(&idx_bytes, bounds).unwrap();
        // Directory wins over same-named file `a`.
        assert!(idx.has_dir("a"));
        assert!(idx.find_file("a").is_none());
        assert_eq!(
            idx.find_file("a/b.js"),
            Some(PackFileSpan {
                offset: 1,
                len: 2,
                crc32: 0x2222_2222
            })
        );
        assert_eq!(
            idx.find_file("package.json"),
            Some(PackFileSpan {
                offset: 3,
                len: 10,
                crc32: 0x3333_3333
            })
        );
        assert!(idx.has_dir("empty_sub"));
        assert_eq!(idx.file_count(), 2);

        // Corrupt CRC32 rejected.
        let mut bad_crc = idx_bytes.clone();
        bad_crc[0] ^= 0xff;
        assert!(decode_compact_index(&bad_crc, bounds).is_err());

        // Malicious huge file_count rejected without OOM.
        let mut fake_idx = vec![0u8; 16];
        fake_idx[0..4].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        let fake_bounds = TrailerBounds {
            index_offset: 0,
            index_len: fake_idx.len() as u64,
            meta_offset: fake_idx.len() as u64,
            meta_len: 0,
            index_crc32: crc32fast::hash(&fake_idx),
            meta_crc32: 0,
            file_size: fake_idx.len() as u64 + PACK_TRAILER_LEN,
        };
        assert!(decode_compact_index(&fake_idx, fake_bounds).is_err());

        // Unsorted file records rejected.
        let arena = b"z.jsa.js";
        let mut unsorted = Vec::new();
        unsorted.extend_from_slice(&2u32.to_le_bytes()); // file_count
        unsorted.extend_from_slice(&0u32.to_le_bytes()); // dir_count
        unsorted.extend_from_slice(&0u32.to_le_bytes()); // total_children
        unsorted.extend_from_slice(&(arena.len() as u32).to_le_bytes());
        unsorted.extend_from_slice(arena);
        // "z.js" before "a.js"
        for (off, len) in [(0u32, 4u16), (4u32, 4u16)] {
            unsorted.extend_from_slice(&off.to_le_bytes());
            unsorted.extend_from_slice(&len.to_le_bytes());
            unsorted.extend_from_slice(&0u16.to_le_bytes());
            unsorted.extend_from_slice(&0u64.to_le_bytes());
            unsorted.extend_from_slice(&0u32.to_le_bytes());
            unsorted.extend_from_slice(&0u32.to_le_bytes());
        }
        let u_bounds = TrailerBounds {
            index_offset: 16,
            index_len: unsorted.len() as u64,
            meta_offset: 16 + unsorted.len() as u64,
            meta_len: 0,
            index_crc32: crc32fast::hash(&unsorted),
            meta_crc32: 0,
            file_size: 16 + unsorted.len() as u64 + PACK_TRAILER_LEN,
        };
        assert!(decode_compact_index(&unsorted, u_bounds).is_err());
    }

    #[test]
    fn test_tar_path_traversal_and_prefix_variants() {
        for bad in ["../escape.js", "package/../../evil.js", "/etc/passwd"] {
            let err = normalize_tar_entry_path(Path::new(bad), false).unwrap_err();
            assert_eq!(
                err.kind(),
                ErrorKind::InvalidInput,
                "expected reject for {bad}"
            );
        }
        assert_eq!(
            normalize_tar_entry_path(Path::new("./package/index.js"), false).unwrap(),
            Some("index.js".to_string())
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("my-repo-abc1234/src/main.js"), false).unwrap(),
            Some("src/main.js".to_string())
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("index.js"), false).unwrap(),
            Some("index.js".to_string())
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/"), true).unwrap(),
            None
        );
    }

    #[test]
    fn test_pack_ref_path_hashes_full_url_including_query() {
        let root = Path::new("/stores");
        let a =
            pack_ref_path(root, "pkg", "https://cdn.example.com/pkg-1.0.0.tgz?token=a").unwrap();
        let a_again =
            pack_ref_path(root, "pkg", "https://cdn.example.com/pkg-1.0.0.tgz?token=a").unwrap();
        let b =
            pack_ref_path(root, "pkg", "https://cdn.example.com/pkg-1.0.0.tgz?token=b").unwrap();
        let c = pack_ref_path(
            root,
            "pkg",
            "https://other.example.com/pkg-1.0.0.tgz?token=a",
        )
        .unwrap();

        assert_eq!(a, a_again);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert!(a.to_string_lossy().ends_with(".pack.ref"));
    }

    #[test]
    fn test_pack_paths_reject_traversal_package_names() {
        let root = Path::new("/stores");
        assert!(
            pack_path_for_hash(root, "@scope/pkg", "https://r/pkg.tgz", "0123456789abcdef").is_ok()
        );
        assert!(pack_ref_path(root, "@scope/pkg", "https://r/pkg.tgz").is_ok());

        for bad in ["../../escape", "/abs", "@scope/../evil", "a\\b", "foo\0bar"] {
            assert_eq!(
                pack_path_for_hash(root, bad, "https://r/pkg.tgz", "0123456789abcdef")
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput,
                "expected pack_path_for_hash to reject {bad:?}"
            );
            assert_eq!(
                pack_ref_path(root, bad, "https://r/pkg.tgz")
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput,
                "expected pack_ref_path to reject {bad:?}"
            );
        }
    }

    #[test]
    fn test_parse_trailer_caps_meta_len_and_tail_window_guards_underflow() {
        // Oversized meta_len (> PACK_MAX_META_LEN) must be rejected before any allocation.
        let huge_meta_len = PACK_MAX_META_LEN + 1;
        let bad_bounds = TrailerBounds {
            index_offset: 0,
            index_len: 0,
            meta_offset: 0,
            meta_len: huge_meta_len,
            index_crc32: 0,
            meta_crc32: 0,
            file_size: huge_meta_len + PACK_TRAILER_LEN,
        };
        let bad_trailer = encode_trailer(bad_bounds);
        assert_eq!(
            parse_trailer(&bad_trailer, bad_bounds.file_size)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );

        // Short tail read (e.g. concurrently truncated file >= 48 B) must be rejected cleanly.
        let file_size = 1000u64;
        let tail_start = 0u64;
        let short_tail = vec![0u8; 64];
        assert_eq!(
            TailWindow::new(&short_tail, tail_start, file_size)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );

        // Valid large meta spanning before tail_start: split_range must never underflow.
        let large_file_size = 80_000u64;
        let large_tail_start = large_file_size - PACK_TAIL_READ_BYTES; // 47_232
        let tail_buf = vec![0xABu8; PACK_TAIL_READ_BYTES as usize];
        let win = TailWindow::new(&tail_buf, large_tail_start, large_file_size).unwrap();

        // Index sits completely before tail_start because meta_offset < tail_start.
        let index_offset = 100u64;
        let meta_offset = 40_000u64; // < 47_232
        let (prefix, overlap) = win.split_range(index_offset, meta_offset);
        assert_eq!(prefix, Some((100, 40_000)));
        assert!(overlap.is_empty());

        // Range straddling tail_start splits into prefix + tail overlap.
        let (prefix, overlap) = win.split_range(40_000, 50_000);
        assert_eq!(prefix, Some((40_000, large_tail_start)));
        assert_eq!(overlap.len(), (50_000 - large_tail_start) as usize);

        // Range wholly inside tail window needs no extra read.
        let (prefix, overlap) = win.split_range(50_000, 50_100);
        assert_eq!(prefix, None);
        assert_eq!(overlap.len(), 100);
    }
}
