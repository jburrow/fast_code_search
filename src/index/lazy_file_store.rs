//! Lazy file store: registers file paths and reads their content on demand.
//!
//! Paths are registered at startup (or as files are indexed) and content is
//! read from disk only when a search or the viewer needs it. This keeps
//! startup instant when loading a persisted index, and a million-file index
//! holds no file content between requests.

use crate::utils::{FastArcPath, FastPath};
use anyhow::{Context, Result};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tracing::warn;

/// A registered file whose content is read from disk on every access.
///
/// Content is always read into an owned buffer, never through a memory map.
/// Files above 1 MiB used to be mapped, and an editor or tool rewriting one
/// in place (truncate, then write: lockfiles, bundles, generated JSON) while
/// a search read it made the next touch of a page past the new end of file
/// an uncatchable SIGBUS that killed the server. An owned read just sees
/// the file as it is. A mapping also kept serving a replaced file's old
/// inode, and counted toward `vm.max_map_count`.
///
/// The per-file footprint is what a million-file index pays for, so the entry
/// is kept to the path (one `Arc` shared with the store's path map) and an
/// encoding tag.
pub struct LazyMappedFile {
    /// The canonical file path, interned once and shared with the store's
    /// path-to-id map.
    pub path: Arc<Path>,
    /// Detected encoding name for diagnostics (`Some(None)` = natively UTF-8
    /// or not text; unset = not read yet).
    detected_encoding: OnceLock<Option<&'static str>>,
    /// `(root_fd_index, rel_byte_offset)` into `LazyFileStore::root_fds` for
    /// fast relative `openat` on Unix. `(u16::MAX, 0)` falls back to full path.
    #[cfg(unix)]
    root_rel: (u16, u16),
}

impl LazyMappedFile {
    /// Create a new lazy file entry (does not read the file).
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self::from_shared(Arc::from(path.as_ref()))
    }

    /// Create an entry around an interned path.
    pub fn from_shared(path: Arc<Path>) -> Self {
        Self {
            path,
            detected_encoding: OnceLock::new(),
            #[cfg(unix)]
            root_rel: (u16::MAX, 0),
        }
    }

    /// Validate / transcode an owned buffer into text.
    fn owned_to_str(&self, bytes: Vec<u8>) -> Result<Cow<'_, str>> {
        match String::from_utf8(bytes) {
            Ok(s) => Ok(Cow::Owned(crate::utils::strip_utf8_bom_owned(s))),
            Err(e) => {
                let raw = e.into_bytes();
                match crate::utils::transcode_to_utf8(&raw) {
                    Ok(Some(result)) => {
                        let _ = self.detected_encoding.set(Some(result.encoding_name));
                        Ok(Cow::Owned(result.content))
                    }
                    _ => {
                        let _ = self.detected_encoding.set(None);
                        anyhow::bail!("File is not valid text: {}", self.path.display())
                    }
                }
            }
        }
    }

    /// The file's bytes as they are on disk now.
    fn read(&self) -> Result<Vec<u8>> {
        std::fs::read(&self.path).with_context(|| format!("Failed to read {}", self.path.display()))
    }

    /// Read the file into `buf` (without zero-reinitializing the retained scratch
    /// slice), returning the number of bytes read. Avoids `fstat` for files under
    /// 64 KiB by reading directly into the pre-sized buffer.
    fn read_into(&self, buf: &mut Vec<u8>) -> Result<usize> {
        let mut f = std::fs::File::open(&self.path)
            .with_context(|| format!("Failed to read {}", self.path.display()))?;
        read_file_into(&mut f, &self.path, buf, None, 0)
    }

    /// Decode `slice` (already read from disk) as UTF-8 or transcoded text and
    /// invoke `call`.
    #[inline]
    fn decode_and_call<R>(&self, slice: &[u8], call: impl FnOnce(&str) -> R) -> Result<R> {
        // Fast path: pure ASCII is valid UTF-8 with no UTF-8 BOM (0xEF >= 0x80).
        if is_ascii_fast(slice) {
            // SAFETY: `is_ascii_fast` verified every byte is `< 0x80`, which is
            // valid single-byte UTF-8.
            return Ok(call(unsafe { std::str::from_utf8_unchecked(slice) }));
        }
        match std::str::from_utf8(slice) {
            Ok(s) => Ok(call(crate::utils::strip_utf8_bom(s))),
            Err(_) => match crate::utils::transcode_to_utf8(slice) {
                Ok(Some(result)) => {
                    let _ = self.detected_encoding.set(Some(result.encoding_name));
                    Ok(call(&result.content))
                }
                _ => {
                    let _ = self.detected_encoding.set(None);
                    anyhow::bail!("File is not valid text: {}", self.path.display())
                }
            },
        }
    }

    /// The content as text, read from disk now. A leading UTF-8 byte order
    /// mark is not part of the text; non-UTF-8 text is transcoded.
    pub fn as_str(&self) -> Result<Cow<'_, str>> {
        self.owned_to_str(self.read()?)
    }

    /// Read the file into a thread-local scratch buffer and pass its UTF-8 text
    /// to `f`, avoiding a per-file heap allocation on hot search paths.
    pub fn with_str<R>(&self, f: impl FnOnce(&str) -> R) -> Result<R> {
        let mut f = Some(f);
        self.with_read_buf(|slice| {
            let call = f.take().expect("closure available");
            self.decode_and_call(slice, call)
        })
    }

    /// Read the file once into the thread-local scratch buffer. Calls `fast` on
    /// the raw (BOM-stripped) bytes when the file is not known to be transcoded
    /// and does not start with a UTF-16 BOM; if `fast` returns `None` (e.g. a
    /// target line was not valid UTF-8), decodes/transcodes the already-read
    /// bytes and calls `fallback`.
    pub fn with_utf8_or_raw<R>(
        &self,
        fast: impl FnOnce(&[u8]) -> Option<R>,
        fallback: impl FnOnce(&str) -> R,
    ) -> Result<R> {
        let mut fast = Some(fast);
        let mut fallback = Some(fallback);
        self.with_read_buf(|slice| {
            let known_transcoded = self.detected_encoding.get().copied().flatten().is_some();
            let utf16_bom = slice.starts_with(b"\xFF\xFE") || slice.starts_with(b"\xFE\xFF");
            if !known_transcoded && !utf16_bom {
                let raw = slice.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(slice);
                if let Some(out) = (fast.take().expect("closure available"))(raw) {
                    return Ok(out);
                }
            }
            let call = fallback.take().expect("closure available");
            self.decode_and_call(slice, call)
        })
    }

    fn with_read_buf<R>(&self, f: impl FnOnce(&[u8]) -> Result<R>) -> Result<R> {
        with_tls_read_buf(|buf| {
            let filled = self.read_into(buf)?;
            f(&buf[..filled])
        })
    }

    /// Get the detected encoding name, if the file was transcoded.
    /// Returns None if the file is natively UTF-8 or hasn't been read yet.
    pub fn detected_encoding(&self) -> Option<&'static str> {
        self.detected_encoding.get().copied().flatten()
    }

    /// Returns true if the file was transcoded from a non-UTF-8 encoding
    /// when it was last read.
    pub fn was_transcoded(&self) -> bool {
        self.detected_encoding().is_some()
    }

    /// The content as bytes, read from disk now.
    pub fn as_bytes(&self) -> Result<Cow<'_, [u8]>> {
        Ok(Cow::Owned(self.read()?))
    }

    /// The file's size on disk now.
    pub fn len(&self) -> Result<usize> {
        Ok(std::fs::metadata(&self.path)
            .with_context(|| format!("Failed to stat {}", self.path.display()))?
            .len() as usize)
    }

    /// Check if the file is empty
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Fast SIMD check that every byte in `bytes` is ASCII (`< 0x80`).
/// Any pure-ASCII slice is guaranteed valid UTF-8 with no UTF-8 BOM.
#[inline]
pub(crate) fn is_ascii_fast(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support checked above; all loads stay within `bytes`.
            return unsafe { is_ascii_avx2(bytes) };
        }
        if bytes.len() >= 16 {
            // SAFETY: SSE2 is guaranteed on x86_64; all loads stay within `bytes`.
            return unsafe { is_ascii_sse2(bytes) };
        }
    }
    bytes.is_ascii()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_ascii_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 128 <= len {
        let a = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let b = _mm256_loadu_si256(ptr.add(i + 32) as *const __m256i);
        let c = _mm256_loadu_si256(ptr.add(i + 64) as *const __m256i);
        let d = _mm256_loadu_si256(ptr.add(i + 96) as *const __m256i);
        let combined = _mm256_or_si256(_mm256_or_si256(a, b), _mm256_or_si256(c, d));
        if _mm256_movemask_epi8(combined) != 0 {
            return false;
        }
        i += 128;
    }
    while i + 32 <= len {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
        i += 32;
    }
    is_ascii_sse2(&bytes[i..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn is_ascii_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 16 <= len {
        let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
        if _mm_movemask_epi8(v) != 0 {
            return false;
        }
        i += 16;
    }
    bytes[i..].is_ascii()
}

/// Run `f` with a thread-local scratch buffer (capped at 512 KiB retained capacity
/// so a huge file does not pin megabytes forever on every worker thread).
fn with_tls_read_buf<R>(f: impl FnOnce(&mut Vec<u8>) -> Result<R>) -> Result<R> {
    const MAX_RETAINED_BUF: usize = 512 * 1024;
    thread_local! {
        static READ_BUF: std::cell::RefCell<Vec<u8>> =
            std::cell::RefCell::new(vec![0u8; 64 * 1024]);
    }
    let mut f = Some(f);
    let res: Result<Option<R>> = READ_BUF.with(|cell| {
        let Ok(mut buf) = cell.try_borrow_mut() else {
            return Ok(None);
        };
        let out = (f.take().expect("closure available"))(&mut buf)?;
        if buf.capacity() > MAX_RETAINED_BUF {
            *buf = vec![0u8; 64 * 1024];
        }
        Ok(Some(out))
    });
    match res? {
        Some(out) => Ok(out),
        None => {
            let mut owned = Vec::new();
            (f.take().expect("closure available"))(&mut owned)
        }
    }
}

/// Read the remainder of `f` into `buf` starting at `initial_filled`, returning
/// the total byte count. On Linux, when `expected_size` is provided and matches
/// the bytes read into a strictly larger buffer, stops after a single `read()`
/// syscall instead of issuing a second `read()` to observe `Ok(0)`.
fn read_file_into(
    f: &mut std::fs::File,
    path: &Path,
    buf: &mut Vec<u8>,
    expected_size: Option<usize>,
    initial_filled: usize,
) -> Result<usize> {
    use std::io::Read;
    const INITIAL_BUF: usize = 64 * 1024;
    const MAX_HINT_PREALLOC: usize = 2 * 1024 * 1024;
    let want = expected_size
        .filter(|&s| s <= MAX_HINT_PREALLOC)
        .map_or(INITIAL_BUF, |s| s.saturating_add(1).max(INITIAL_BUF));
    if buf.len() < want {
        buf.resize(want, 0);
    }
    let mut filled = initial_filled;
    loop {
        if filled == buf.len() {
            let target = f
                .metadata()
                .ok()
                .map(|m| (m.len() as usize).saturating_add(1))
                .filter(|&len| len > buf.len())
                .unwrap_or_else(|| buf.len().saturating_mul(2));
            buf.resize(target, 0);
        }
        match f.read(&mut buf[filled..]) {
            Ok(0) => return Ok(filled),
            Ok(n) => {
                filled += n;
                #[cfg(target_os = "linux")]
                if let Some(exp) = expected_size {
                    if filled == exp && exp > 0 && filled < buf.len() {
                        return Ok(filled);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to read {}", path.display()));
            }
        }
    }
}

/// Issue one `read()` (retrying `EINTR`) into `dst`, returning the bytes read.
fn read_chunk_once(f: &mut std::fs::File, path: &Path, dst: &mut [u8]) -> Result<usize> {
    use std::io::Read;
    loop {
        match f.read(dst) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).with_context(|| format!("Failed to read {}", path.display())),
        }
    }
}

/// How often a root's directory handle is checked against the root's path.
#[cfg(unix)]
const ROOT_RECHECK_MS: u64 = 1000;

/// An open directory handle for an indexed root, used to open the files
/// under it with `openat`. A handle follows the directory, not the path: if
/// the root is moved aside and a new folder put in its place, the handle
/// still reads the old folder. So the path is re-checked (device and inode)
/// at most once a second while it is in use, and on any `ENOENT`; once it
/// names another directory, the handle is no longer used and files under
/// that root are opened by their full path again.
#[cfg(unix)]
struct RootFd {
    path: PathBuf,
    fd: std::os::fd::OwnedFd,
    dev: u64,
    ino: u64,
    stale: std::sync::atomic::AtomicBool,
    /// Milliseconds since the store's `epoch` at the last check.
    checked_ms: AtomicU64,
}

#[cfg(unix)]
fn match_root_fd(path: &Path, roots: &[RootFd]) -> (u16, u16) {
    use std::os::unix::ffi::OsStrExt;
    let pb = path.as_os_str().as_bytes();
    for (idx, RootFd { path: root, .. }) in roots.iter().enumerate() {
        if idx >= u16::MAX as usize {
            break;
        }
        let mut rb = root.as_os_str().as_bytes();
        while rb.len() > 1 && rb[rb.len() - 1] == b'/' {
            rb = &rb[..rb.len() - 1];
        }
        if rb.len() <= 1 {
            continue;
        }
        if pb.len() > rb.len() + 1 && pb.starts_with(rb) && pb[rb.len()] == b'/' {
            let rel_off = rb.len() + 1;
            let rel = &pb[rel_off..];
            if rel_off <= u16::MAX as usize && rel.len() < 512 && !rel.contains(&0) {
                return (idx as u16, rel_off as u16);
            }
        }
    }
    (u16::MAX, 0)
}

/// Store of indexed files: paths are registered up front, content is read
/// when it is needed (see [`LazyMappedFile`]). Registering is near instant
/// even with millions of files.
pub struct LazyFileStore {
    /// Files indexed by ID
    files: Vec<LazyMappedFile>,
    /// Map from path to file ID. Keys share their allocation with the
    /// entry's `path`, so each path is stored once.
    path_to_id: FxHashMap<FastArcPath, u32>,
    /// Live files by directory, so the watcher's "everything under this
    /// directory" and "the files in this directory" lookups cost the size of
    /// the answer rather than a scan of every indexed path (a scan per
    /// changed directory held the write lock for seconds on large trees).
    dirs: DirIndex,
    /// IDs that have been tombstoned (removed during incremental updates).
    /// Tombstoned slots are hidden from `get`/`get_path`/lookups and never
    /// reused, so existing file IDs stay stable. Slots are kept until a full
    /// save compacts them, so a long-running server can hold many more
    /// removed ids than live files: a bit per id keeps every liveness test
    /// one load and a mask (a hashed set made `/api/status` and path and
    /// symbol searches slower with every file created and deleted).
    tombstoned: Tombstones,
    /// Open directory FDs for registered roots so search reads can use
    /// `openat(root_fd, rel_path)` instead of walking absolute paths from `/`.
    #[cfg(unix)]
    root_fds: Vec<RootFd>,
    /// Clock origin for [`RootFd::checked_ms`].
    #[cfg(unix)]
    epoch: std::time::Instant,
    /// Statistics: total bytes of content indexed (accumulated as files are added)
    total_content_bytes: AtomicU64,
}

/// A set of file ids, one bit each (see `LazyFileStore::tombstoned`).
#[derive(Debug, Default)]
struct Tombstones {
    bits: Vec<u64>,
    len: usize,
}

impl Tombstones {
    #[inline]
    fn contains(&self, id: u32) -> bool {
        self.bits
            .get(id as usize / 64)
            .is_some_and(|w| w & (1 << (id % 64)) != 0)
    }

    fn insert(&mut self, id: u32) {
        let word = id as usize / 64;
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        let bit = 1 << (id % 64);
        if self.bits[word] & bit == 0 {
            self.bits[word] |= bit;
            self.len += 1;
        }
    }

    fn remove(&mut self, id: u32) {
        if let Some(w) = self.bits.get_mut(id as usize / 64) {
            let bit = 1 << (id % 64);
            if *w & bit != 0 {
                *w &= !bit;
                self.len -= 1;
            }
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.bits.iter().enumerate().flat_map(|(i, &w)| {
            (0..64u32)
                .filter(move |b| w & (1 << b) != 0)
                .map(move |b| i as u32 * 64 + b)
        })
    }
}

impl LazyFileStore {
    /// Estimated heap bytes: (the file table with its paths, the directory
    /// index). Each path is shared by the table and the path map and is
    /// counted once. See [`crate::heap_size`].
    pub fn heap_bytes(&self) -> (u64, u64) {
        use crate::heap_size as h;
        let files = h::vec(&self.files)
            + self.files.iter().map(|f| h::arc_path(&f.path)).sum::<u64>()
            + h::map(&self.path_to_id)
            + h::vec(&self.tombstoned.bits);
        let dirs = h::map(&self.dirs.nodes)
            + self
                .dirs
                .nodes
                .iter()
                .map(|(k, n)| h::arc_path(&k.0) + h::vec(&n.files) + h::vec(&n.subdirs))
                .sum::<u64>();
        (files, dirs)
    }

    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            path_to_id: FxHashMap::default(),
            dirs: DirIndex::default(),
            tombstoned: Tombstones::default(),
            #[cfg(unix)]
            root_fds: Vec::new(),
            #[cfg(unix)]
            epoch: std::time::Instant::now(),
            total_content_bytes: AtomicU64::new(0),
        }
    }

    /// Open a directory descriptor for a canonical indexed root so subsequent
    /// file reads under `root` use relative `openat` instead of walking from `/`.
    pub fn register_root(&mut self, root: &Path) {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::fd::{FromRawFd, OwnedFd};
            use std::os::unix::ffi::OsStrExt;
            if self.root_fds.iter().any(|r| r.path == root)
                || self.root_fds.len() >= u16::MAX as usize
            {
                return;
            }
            let Ok(cpath) = CString::new(root.as_os_str().as_bytes()) else {
                return;
            };
            // SAFETY: `cpath` is NUL-terminated; flags open a read-only directory FD.
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return;
            }
            // SAFETY: `fd >= 0` is a freshly opened owned file descriptor.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let Some(meta) = owned
                .try_clone()
                .ok()
                .and_then(|dup| std::fs::File::from(dup).metadata().ok())
            else {
                return;
            };
            let root_idx = self.root_fds.len() as u16;
            self.root_fds.push(RootFd {
                path: root.to_path_buf(),
                fd: owned,
                dev: std::os::unix::fs::MetadataExt::dev(&meta),
                ino: std::os::unix::fs::MetadataExt::ino(&meta),
                stale: std::sync::atomic::AtomicBool::new(false),
                checked_ms: AtomicU64::new(self.epoch.elapsed().as_millis() as u64),
            });
            // Bind any already-registered files (e.g. after `load_index`) to this root.
            let mut rb = root.as_os_str().as_bytes();
            while rb.len() > 1 && rb[rb.len() - 1] == b'/' {
                rb = &rb[..rb.len() - 1];
            }
            if rb.len() > 1 && rb.len() < u16::MAX as usize {
                let rel_off = (rb.len() + 1) as u16;
                for f in &mut self.files {
                    if f.root_rel.0 == u16::MAX {
                        let pb = f.path.as_os_str().as_bytes();
                        if pb.len() > rb.len() + 1 && pb.starts_with(rb) && pb[rb.len()] == b'/' {
                            let rel = &pb[rb.len() + 1..];
                            if rel.len() < 512 && !rel.contains(&0) {
                                f.root_rel = (root_idx, rel_off);
                            }
                        }
                    }
                }
            }
        }
        #[cfg(not(unix))]
        let _ = root;
    }

    /// The directory handle for root `idx`, or `None` once the root's path
    /// names another directory (see [`RootFd`]). `force` checks now.
    #[cfg(unix)]
    fn usable_root_fd(&self, idx: u16, force: bool) -> Option<&std::os::fd::OwnedFd> {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::Ordering::Relaxed;
        let root = self.root_fds.get(idx as usize)?;
        if root.stale.load(Relaxed) {
            return None;
        }
        let now = self.epoch.elapsed().as_millis() as u64;
        let last = root.checked_ms.load(Relaxed);
        // The timed check runs on one thread at a time; a forced one (a
        // file missing through the handle) always runs: a search reads its
        // candidates in parallel, and a reader that lost the race to the
        // thread checking used the stale handle and dropped the file.
        let due = now.saturating_sub(last) >= ROOT_RECHECK_MS
            && root
                .checked_ms
                .compare_exchange(last, now, Relaxed, Relaxed)
                .is_ok();
        if force || due {
            root.checked_ms.store(now, Relaxed);
            let same = std::fs::metadata(&root.path)
                .is_ok_and(|m| m.dev() == root.dev && m.ino() == root.ino);
            if !same {
                if !root.stale.swap(true, Relaxed) {
                    warn!(
                    root = %root.path.display(),
                        "indexed root folder was replaced or removed; opening its files by full path"
                    );
                }
                return None;
            }
        }
        Some(&root.fd)
    }

    /// Open `file` using a root directory FD via `openat` when available.
    #[inline]
    fn open_file(&self, file: &LazyMappedFile) -> Result<std::fs::File> {
        #[cfg(unix)]
        {
            use std::mem::MaybeUninit;
            use std::os::fd::{AsRawFd, FromRawFd};
            use std::os::unix::ffi::OsStrExt;
            let (root_idx, rel_off) = file.root_rel;
            if root_idx != u16::MAX {
                if let Some(dir_fd) = self.usable_root_fd(root_idx, false) {
                    let bytes = file.path.as_os_str().as_bytes();
                    let rel = &bytes[rel_off as usize..];
                    if !rel.is_empty() && rel.len() < 512 {
                        let mut cbuf = MaybeUninit::<[u8; 512]>::uninit();
                        let dst = cbuf.as_mut_ptr() as *mut u8;
                        // SAFETY: `rel.len() < 512`; `root_rel` is only bound when `rel` has no
                        // NUL bytes, so copying `rel` + trailing `0` forms a valid C string and
                        // `dir_fd` is an open directory descriptor.
                        let fd = unsafe {
                            std::ptr::copy_nonoverlapping(rel.as_ptr(), dst, rel.len());
                            *dst.add(rel.len()) = 0;
                            libc::openat(
                                dir_fd.as_raw_fd(),
                                dst as *const libc::c_char,
                                libc::O_RDONLY | libc::O_CLOEXEC,
                            )
                        };
                        if fd >= 0 {
                            // SAFETY: `fd` is a freshly opened owned file descriptor.
                            return Ok(unsafe { std::fs::File::from_raw_fd(fd) });
                        }
                        let err = std::io::Error::last_os_error();
                        // A missing file may mean the root folder itself was
                        // replaced: check now rather than within a second.
                        let root_replaced = err.raw_os_error() == Some(libc::ENOENT)
                            && self.usable_root_fd(root_idx, true).is_none();
                        if !root_replaced
                            && matches!(
                                err.raw_os_error(),
                                Some(libc::ENOENT | libc::EACCES | libc::EISDIR)
                            )
                        {
                            return Err(err).with_context(|| {
                                format!("Failed to read {}", file.path.display())
                            });
                        }
                    }
                }
            }
        }
        std::fs::File::open(&file.path)
            .with_context(|| format!("Failed to read {}", file.path.display()))
    }

    /// Read file `id` with an optional size hint (enabling Linux 1-read fast path
    /// and Unix `openat` via root FD) and pass its UTF-8 text to `f`.
    pub fn with_str_hint<R>(
        &self,
        id: u32,
        expected_size: Option<usize>,
        f: impl FnOnce(&str) -> R,
    ) -> Result<R> {
        let file = self
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("File id {id} is not live"))?;
        let mut handle = self.open_file(file)?;
        let mut f = Some(f);
        with_tls_read_buf(|buf| {
            let filled = read_file_into(&mut handle, &file.path, buf, expected_size, 0)?;
            let call = f.take().expect("closure available");
            file.decode_and_call(&buf[..filled], call)
        })
    }

    /// Read file `id` with an optional size hint, passing raw (BOM-stripped)
    /// bytes to `fast` first and falling back to full UTF-8/transcode + `fallback`
    /// if `fast` returns `None`.
    pub fn with_utf8_or_raw_hint<R>(
        &self,
        id: u32,
        expected_size: Option<usize>,
        fast: impl FnOnce(&[u8]) -> Option<R>,
        fallback: impl FnOnce(&str) -> R,
    ) -> Result<R> {
        let file = self
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("File id {id} is not live"))?;
        let mut handle = self.open_file(file)?;
        let mut fast = Some(fast);
        let mut fallback = Some(fallback);
        with_tls_read_buf(|buf| {
            let filled = read_file_into(&mut handle, &file.path, buf, expected_size, 0)?;
            let slice = &buf[..filled];
            let known_transcoded = file.detected_encoding.get().copied().flatten().is_some();
            let utf16_bom = slice.starts_with(b"\xFF\xFE") || slice.starts_with(b"\xFE\xFF");
            if !known_transcoded && !utf16_bom {
                let raw = slice.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(slice);
                if let Some(out) = (fast.take().expect("closure available"))(raw) {
                    return Ok(out);
                }
            }
            let call = fallback.take().expect("closure available");
            file.decode_and_call(slice, call)
        })
    }

    /// Read file `id` trying an initial `initial_chunk`-byte prefix first when
    /// the file is expected to be larger than `initial_chunk`. `fast(raw, is_complete)`
    /// is invoked on the prefix with `is_complete = false`; if it returns `None`,
    /// the rest of the already-open handle is read and `fast(full_raw, true)` (or
    /// `fallback` on non-UTF-8) is invoked.
    pub fn with_partial_bytes_hint<R>(
        &self,
        id: u32,
        expected_size: Option<usize>,
        initial_chunk: usize,
        mut fast: impl FnMut(&[u8], bool) -> Option<R>,
        fallback: impl FnOnce(&str) -> R,
    ) -> Result<R> {
        let file = self
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("File id {id} is not live"))?;
        let mut handle = self.open_file(file)?;
        let mut fallback = Some(fallback);
        with_tls_read_buf(|buf| {
            let known_transcoded = file.detected_encoding.get().copied().flatten().is_some();
            let mut filled = 0usize;
            if !known_transcoded && expected_size.is_some_and(|s| s > initial_chunk) {
                if buf.len() < initial_chunk {
                    buf.resize(initial_chunk.max(64 * 1024), 0);
                }
                let n = read_chunk_once(&mut handle, &file.path, &mut buf[..initial_chunk])?;
                filled = n;
                let prefix = &buf[..filled];
                let utf16_bom = prefix.starts_with(b"\xFF\xFE") || prefix.starts_with(b"\xFE\xFF");
                if !utf16_bom {
                    let raw = prefix.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(prefix);
                    if let Some(out) = fast(raw, false) {
                        return Ok(out);
                    }
                }
            }
            let total = read_file_into(&mut handle, &file.path, buf, expected_size, filled)?;
            let slice = &buf[..total];
            let utf16_bom = slice.starts_with(b"\xFF\xFE") || slice.starts_with(b"\xFE\xFF");
            if !known_transcoded && !utf16_bom {
                let raw = slice.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(slice);
                if let Some(out) = fast(raw, true) {
                    return Ok(out);
                }
            }
            let call = fallback.take().expect("closure available");
            file.decode_and_call(slice, call)
        })
    }

    fn make_entry(&self, shared: Arc<Path>) -> LazyMappedFile {
        #[cfg(unix)]
        let root_rel = match_root_fd(&shared, &self.root_fds);
        LazyMappedFile {
            path: shared,
            detected_encoding: OnceLock::new(),
            #[cfg(unix)]
            root_rel,
        }
    }

    /// Register a file path and return its ID (does not read the file).
    pub fn register_file(&mut self, path: impl AsRef<Path>) -> u32 {
        let path = path.as_ref();
        if let Some(&existing_id) = self.path_to_id.get(FastPath::new(path)) {
            return existing_id;
        }
        let shared: Arc<Path> = Arc::from(path);
        let id = self.files.len() as u32;
        self.link(shared.clone(), id);
        let entry = self.make_entry(shared);
        self.files.push(entry);
        id
    }

    /// Register multiple file paths in bulk (does not read any files)
    ///
    /// Returns a vector of file IDs in the same order as the input paths.
    pub fn register_files_bulk(&mut self, paths: &[PathBuf]) -> Vec<u32> {
        paths.iter().map(|p| self.register_file(p)).collect()
    }

    /// Add a file found during indexing: its canonical path is registered
    /// and its size counted. The content is read when it is needed.
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> Result<u32> {
        let path = path.as_ref();

        // Canonicalize path to handle symlinks
        let canonical = match path.canonicalize() {
            Ok(p) => p,
            Err(e) => {
                warn!(
                    "Failed to canonicalize path '{}': {}. Using original path.",
                    path.display(),
                    e
                );
                path.to_path_buf()
            }
        };

        // Check if already indexed
        if let Some(&existing_id) = self.path_to_id.get(FastPath::new(canonical.as_path())) {
            return Ok(existing_id);
        }
        let size = std::fs::metadata(path)
            .with_context(|| format!("Failed to stat file: {}", path.display()))?
            .len();
        Ok(self.add_canonical_file(canonical, size))
    }

    /// Add a file whose canonical path and byte size are already known (e.g.
    /// computed on a worker thread outside the engine write lock). Avoids
    /// repeating `canonicalize()` and `metadata()` syscalls sequentially.
    pub fn add_canonical_file(&mut self, canonical: PathBuf, size: u64) -> u32 {
        if let Some(&existing_id) = self.path_to_id.get(FastPath::new(canonical.as_path())) {
            return existing_id;
        }
        let shared: Arc<Path> = Arc::from(canonical);
        let id = self.files.len() as u32;
        self.link(shared.clone(), id);
        let entry = self.make_entry(shared);
        self.files.push(entry);
        self.total_content_bytes.fetch_add(size, Ordering::Relaxed);
        id
    }

    /// Get a file by ID (returns None for tombstoned/removed ids)
    #[inline]
    pub fn get(&self, id: u32) -> Option<&LazyMappedFile> {
        if self.tombstoned.contains(id) {
            return None;
        }
        self.files.get(id as usize)
    }

    /// Returns true if `id` is a live (non-tombstoned) file ID.
    #[inline]
    pub fn is_live(&self, id: u32) -> bool {
        (id as usize) < self.files.len() && !self.tombstoned.contains(id)
    }

    /// Returns true if `dir` is already present in the canonical directory index.
    #[inline]
    pub fn has_dir(&self, dir: &Path) -> bool {
        self.dirs.nodes.contains_key(FastPath::new(dir))
    }

    /// Tombstone a file id: hide it from `get`/`get_path`/lookups and remove it
    /// from the path map so the same path re-added later receives a fresh id.
    /// The slot itself is retained so existing ids remain stable.
    pub fn remove_file_by_id(&mut self, id: u32) {
        if let Some(f) = self.files.get_mut(id as usize) {
            let p = f.path.clone();
            if self.path_to_id.get(FastPath::new(&p)) == Some(&id) {
                self.path_to_id.remove(FastPath::new(&p));
                self.dirs.remove(&p, id);
            }
            *f = LazyMappedFile::from_shared(p);
        }
        self.tombstoned.insert(id);
    }

    /// Replace the entry for an existing id with a fresh one, dropping what it
    /// recorded about the old content (its encoding). The id and its path are
    /// preserved. Un-tombstones the id if it had been removed. Returns false
    /// if `id` is out of range.
    pub fn refresh_file_by_id(&mut self, id: u32) -> bool {
        if let Some(p) = self.files.get(id as usize).map(|f| f.path.clone()) {
            let entry = self.make_entry(p.clone());
            self.files[id as usize] = entry;
            // Ensure the path remains resolvable and the id is live again.
            self.link(p, id);
            self.tombstoned.remove(id);
            true
        } else {
            false
        }
    }

    /// Take the next id for a file that is already gone (an empty slot a
    /// checkpoint saved for a removed file), so the ids after it come back
    /// as they were saved. The slot is tombstoned and has no path.
    pub fn push_dead_slot(&mut self) -> u32 {
        let id = self.files.len() as u32;
        self.files
            .push(LazyMappedFile::from_shared(Arc::from(Path::new(""))));
        self.tombstoned.insert(id);
        id
    }

    /// Get the total number of registered files
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Check if the store is empty
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Get total content bytes that have been indexed
    /// This tracks the actual text content size, not just memory-mapped size
    pub fn total_content_bytes(&self) -> u64 {
        self.total_content_bytes.load(Ordering::Relaxed)
    }

    /// Add to the total content bytes counter (used when loading from persistence)
    pub fn add_content_bytes(&self, bytes: u64) {
        self.total_content_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Get a file path by ID (always available, no I/O needed; None if tombstoned)
    #[inline]
    pub fn get_path(&self, id: u32) -> Option<&Path> {
        if self.tombstoned.contains(id) {
            return None;
        }
        self.files.get(id as usize).map(|f| &*f.path)
    }

    /// The interned path of a live file, for other tables to share instead
    /// of copying (None if tombstoned).
    #[inline]
    pub fn shared_path(&self, id: u32) -> Option<&Arc<Path>> {
        if self.tombstoned.contains(id) {
            return None;
        }
        self.files.get(id as usize).map(|f| &f.path)
    }

    /// Find a file ID by exact path match (O(1)).
    pub fn find_by_exact_path(&self, path: &Path) -> Option<u32> {
        self.path_to_id.get(FastPath::new(path)).copied()
    }

    /// Find a file ID whose stored path ends with the given suffix (O(n)).
    ///
    /// This supports partial path lookups such as `"src/main.rs"` matching
    /// `/home/user/project/src/main.rs`. The suffix must be aligned to a
    /// path component: `"bar.rs"` does not match `"bar_extra.rs"` and
    /// `"e/mod.rs"` does not match `".../message/mod.rs"`. An empty suffix
    /// matches nothing.
    ///
    /// Returns the ID of the first file whose path ends with `suffix`, or
    /// `None` if no file matches.
    pub fn find_by_path_suffix(&self, suffix: &str) -> Option<u32> {
        // Normalize to forward slashes so callers can use either separator.
        let normalized = suffix.replace('\\', "/");
        let normalized = normalized.trim_start_matches('/');
        if normalized.is_empty() {
            return None;
        }
        self.files.iter().enumerate().find_map(|(id, f)| {
            if self.tombstoned.contains(id as u32) {
                return None;
            }
            let file_path = f.path.to_string_lossy().replace('\\', "/");
            let aligned = file_path
                .strip_suffix(normalized)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('/'));
            aligned.then_some(id as u32)
        })
    }

    /// Ids of all live files whose canonical path is under `prefix`
    /// (directory semantics: `prefix` must match whole path components).
    /// Used to apply directory deletes / renames from the watcher.
    pub fn ids_under(&self, prefix: &Path) -> Vec<u32> {
        let mut ids = self.dirs.ids_under(prefix);
        // `prefix` itself may be a file (component-wise `starts_with`).
        ids.extend(self.path_to_id.get(FastPath::new(prefix)));
        ids
    }

    /// Ids of the live files directly in directory `dir` (not in its
    /// subdirectories).
    pub fn ids_in_dir(&self, dir: &Path) -> Vec<u32> {
        self.dirs.files_in(dir).to_vec()
    }

    /// The folders directly in `dir` that hold indexed files (at any depth
    /// below them), in no particular order. A branch layout's branches are
    /// its root's subfolders.
    pub fn subdirs(&self, dir: &Path) -> Vec<Arc<Path>> {
        self.dirs.subdirs_of(dir).to_vec()
    }

    /// Point `path` at `id` in the path map and the directory index.
    fn link(&mut self, path: Arc<Path>, id: u32) {
        match self.path_to_id.insert(FastArcPath(path.clone()), id) {
            Some(old) if old == id => {}
            Some(old) => {
                self.dirs.remove(&path, old);
                self.dirs.insert(&path, id);
            }
            None => self.dirs.insert(&path, id),
        }
    }

    /// Number of live (non-tombstoned) files.
    pub fn live_len(&self) -> usize {
        self.files.len().saturating_sub(self.tombstoned.len())
    }

    /// Pre-reserve capacity for a known number of files
    pub fn reserve(&mut self, additional: usize) {
        self.files.reserve(additional);
        self.path_to_id.reserve(additional);
    }

    /// Ids of every live (non-tombstoned) file.
    pub fn live_ids(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.files.len() as u32).filter(move |&id| !self.tombstoned.contains(id))
    }

    /// Bitmap of all live file IDs (`0..len` minus tombstones) built in
    /// container-range time instead of inserting IDs one by one.
    pub fn live_ids_bitmap(&self) -> roaring::RoaringBitmap {
        let mut bm = roaring::RoaringBitmap::new();
        let n = self.files.len() as u32;
        bm.insert_range(0..n);
        if self.tombstoned.len() > 0 {
            for (word_idx, &word) in self.tombstoned.bits.iter().enumerate() {
                let mut w = word;
                let base = (word_idx as u32) * 64;
                while w != 0 {
                    let id = base + w.trailing_zeros();
                    if id < n {
                        bm.remove(id);
                    }
                    w &= w - 1;
                }
            }
        }
        bm
    }

    /// Check that the path map, the directory index and the tombstones
    /// agree. Each problem is pushed to `out` as (kind, detail).
    pub fn check_consistency(&self, out: &mut Vec<(&'static str, String)>) {
        for id in self.live_ids() {
            let path = &self.files[id as usize].path;
            match self.path_to_id.get(FastPath::new(path)) {
                Some(&found) if found == id => {}
                found => out.push((
                    "path_map",
                    format!("file {id} ({}) maps back to {found:?}", path.display()),
                )),
            }
            let in_dir = path
                .parent()
                .map(|d| self.dirs.files_in(d).iter().filter(|&&f| f == id).count())
                .unwrap_or(1);
            if in_dir != 1 {
                out.push((
                    "dir_index",
                    format!(
                        "file {id} ({}) listed {in_dir} times in its folder",
                        path.display()
                    ),
                ));
            }
        }
        if self.path_to_id.len() != self.live_len() {
            out.push((
                "path_map",
                format!(
                    "{} paths mapped for {} live files",
                    self.path_to_id.len(),
                    self.live_len()
                ),
            ));
        }
        for (path, &id) in &self.path_to_id {
            if self.tombstoned.contains(id) {
                out.push((
                    "path_map",
                    format!("{} maps to removed file {id}", path.display()),
                ));
            }
        }
        let dir_files: usize = self.dirs.nodes.values().map(|n| n.files.len()).sum();
        if dir_files != self.live_len() {
            out.push((
                "dir_index",
                format!(
                    "{dir_files} files in the folder index for {} live files",
                    self.live_len()
                ),
            ));
        }
        if let Some(bad) = self
            .tombstoned
            .iter()
            .find(|&id| id as usize >= self.files.len())
        {
            out.push((
                "tombstones",
                format!("removed id {bad} was never allocated"),
            ));
        }
    }
}

/// Live file ids by parent directory, plus each directory's subdirectories,
/// so a subtree is walked without visiting unrelated paths.
#[derive(Default)]
struct DirIndex {
    nodes: FxHashMap<FastArcPath, DirNode>,
}

#[derive(Default)]
struct DirNode {
    files: Vec<u32>,
    subdirs: Vec<Arc<Path>>,
}

impl DirIndex {
    fn insert(&mut self, path: &Path, id: u32) {
        let Some(parent) = crate::utils::parent_fast(path) else {
            return;
        };
        if let Some(node) = self.nodes.get_mut(FastPath::new(parent)) {
            node.files.push(id);
            return;
        }
        let parent: Arc<Path> = Arc::from(parent);
        self.nodes.insert(
            FastArcPath(parent.clone()),
            DirNode {
                files: vec![id],
                subdirs: Vec::new(),
            },
        );
        // Hook the new directory into its ancestors, creating those that
        // are new as well.
        let mut child = parent;
        while let Some(up) = crate::utils::parent_fast(&child) {
            if let Some(node) = self.nodes.get_mut(FastPath::new(up)) {
                node.subdirs.push(child);
                return;
            }
            let up: Arc<Path> = Arc::from(up);
            self.nodes.insert(
                FastArcPath(up.clone()),
                DirNode {
                    files: Vec::new(),
                    subdirs: vec![child],
                },
            );
            child = up;
        }
    }

    fn remove(&mut self, path: &Path, id: u32) {
        let Some(parent) = crate::utils::parent_fast(path) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(FastPath::new(parent)) else {
            return;
        };
        if let Some(pos) = node.files.iter().position(|&f| f == id) {
            node.files.swap_remove(pos);
        }
        // Drop directories left empty, so renamed-away trees don't linger.
        let mut dir: Arc<Path> = Arc::from(parent);
        loop {
            match self.nodes.get(FastPath::new(&dir)) {
                Some(n) if n.files.is_empty() && n.subdirs.is_empty() => {}
                _ => return,
            }
            self.nodes.remove(FastPath::new(&dir));
            let Some(up) = crate::utils::parent_fast(&dir) else {
                return;
            };
            let Some(node) = self.nodes.get_mut(FastPath::new(up)) else {
                return;
            };
            node.subdirs.retain(|d| **d != *dir);
            dir = Arc::from(up);
        }
    }

    fn subdirs_of(&self, dir: &Path) -> &[Arc<Path>] {
        self.nodes
            .get(FastPath::new(dir))
            .map(|n| &n.subdirs[..])
            .unwrap_or(&[])
    }

    fn files_in(&self, dir: &Path) -> &[u32] {
        self.nodes
            .get(FastPath::new(dir))
            .map(|n| &n.files[..])
            .unwrap_or(&[])
    }

    fn ids_under(&self, dir: &Path) -> Vec<u32> {
        let mut out = Vec::new();
        let Some(root) = self.nodes.get(FastPath::new(dir)) else {
            return out;
        };
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            out.extend_from_slice(&node.files);
            stack.extend(
                node.subdirs
                    .iter()
                    .filter_map(|d| self.nodes.get(FastPath::new(d))),
            );
        }
        out
    }
}

impl Default for LazyFileStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tombstones_hide_removed_ids_and_count_them() {
        let mut t = Tombstones::default();
        assert!(!t.contains(0) && !t.contains(1_000_000));
        for id in [3, 64, 65, 200, 64] {
            t.insert(id);
        }
        assert_eq!(t.len(), 4);
        assert_eq!(t.iter().collect::<Vec<_>>(), vec![3, 64, 65, 200]);
        assert!(t.contains(65) && !t.contains(66) && !t.contains(5_000));
        t.remove(64);
        t.remove(64);
        t.remove(9_999);
        assert_eq!(t.len(), 3);
        assert!(!t.contains(64));
        assert_eq!(t.iter().collect::<Vec<_>>(), vec![3, 65, 200]);
    }
    use std::io::Write;
    use tempfile::TempDir;

    /// A root folder moved aside and replaced by a new one (a deploy-style
    /// swap) must be read from its path, not through the old directory
    /// handle; a removed root must not make its files unreadable.
    #[cfg(unix)]
    #[test]
    fn test_replaced_root_is_read_by_path() {
        let base = TempDir::new().unwrap();
        let root = base.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "old content\n").unwrap();
        let root = root.canonicalize().unwrap();
        let mut store = LazyFileStore::new();
        store.register_root(&root);
        let id = store.register_file(root.join("a.txt"));
        let read = |s: &LazyFileStore| s.with_str_hint(id, None, str::to_string).unwrap();
        assert_eq!(read(&store), "old content\n");

        std::fs::rename(&root, base.path().join("repo.old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "new content\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(ROOT_RECHECK_MS + 100));
        assert_eq!(read(&store), "new content\n");

        // Removed and recreated: the ENOENT check catches it at once.
        let mut store = LazyFileStore::new();
        store.register_root(&root);
        let id = store.register_file(root.join("a.txt"));
        assert_eq!(
            store.with_str_hint(id, None, str::to_string).unwrap(),
            "new content\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "third\n").unwrap();
        assert_eq!(
            store.with_str_hint(id, None, str::to_string).unwrap(),
            "third\n"
        );
    }

    /// A root replaced and its old folder removed, then every file read by
    /// many threads at once (a search reads its candidates in parallel):
    /// each read must succeed. A reader that lost the race to the thread
    /// re-checking the root once got the old handle's "not found" and the
    /// search dropped the file (found by the lifecycle model).
    #[cfg(unix)]
    #[test]
    fn test_replaced_root_is_read_by_every_parallel_reader() {
        let base = TempDir::new().unwrap();
        let root = base.path().join("repo");
        let write = |root: &Path, text: &str| {
            for d in 0..4 {
                std::fs::create_dir_all(root.join(format!("d{d}"))).unwrap();
                for f in 0..16 {
                    std::fs::write(root.join(format!("d{d}/f{f}.txt")), text).unwrap();
                }
            }
        };
        for round in 0..200 {
            let _ = std::fs::remove_dir_all(&root);
            write(&root, "old\n");
            let root = root.canonicalize().unwrap();
            let mut store = LazyFileStore::new();
            store.register_root(&root);
            let ids: Vec<u32> = (0..64)
                .map(|i| store.register_file(root.join(format!("d{}/f{}.txt", i / 16, i % 16))))
                .collect();
            for &id in &ids {
                assert_eq!(
                    store.with_str_hint(id, None, str::to_string).unwrap(),
                    "old\n"
                );
            }
            let aside = base.path().join("repo.old");
            std::fs::rename(&root, &aside).unwrap();
            write(&root, "new\n");
            std::fs::remove_dir_all(&aside).unwrap();
            let store = &store;
            let barrier = std::sync::Barrier::new(8);
            std::thread::scope(|s| {
                for t in 0..8 {
                    let (ids, barrier) = (&ids, &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        for k in 0..ids.len() {
                            let id = ids[(k + t * 8) % ids.len()];
                            let got = store.with_str_hint(id, None, str::to_string);
                            assert_eq!(
                                got.as_deref().ok(),
                                Some("new\n"),
                                "round {round}, file {id}: {got:?}"
                            );
                        }
                    });
                }
            });
        }
    }

    #[test]
    fn test_lazy_mapped_file_new() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("test.txt");
        std::fs::write(&file_path, "hello world").expect("Failed to write test file");

        let lazy = LazyMappedFile::new(&file_path);
        assert_eq!(lazy.as_str().unwrap(), "hello world");
        assert_eq!(lazy.len().unwrap(), 11);
        assert!(!lazy.was_transcoded());
    }

    /// Review 1.10: a suffix lookup only matches whole path components, so
    /// `e/mod.rs` does not resolve to `message/mod.rs`; an empty suffix
    /// resolves to nothing rather than to an arbitrary file.
    #[test]
    fn test_find_by_path_suffix_is_component_aligned() {
        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path().join("message");
        std::fs::create_dir_all(&dir).unwrap();
        let mod_rs = dir.join("mod.rs");
        let bar_extra = dir.join("bar_extra.rs");
        std::fs::write(&mod_rs, "a").unwrap();
        std::fs::write(&bar_extra, "b").unwrap();
        let mut store = LazyFileStore::new();
        let mod_id = store.add_file(&mod_rs).unwrap();
        let bar_id = store.add_file(&bar_extra).unwrap();

        assert_eq!(store.find_by_path_suffix("mod.rs"), Some(mod_id));
        assert_eq!(store.find_by_path_suffix("message/mod.rs"), Some(mod_id));
        assert_eq!(store.find_by_path_suffix("/message/mod.rs"), Some(mod_id));
        assert_eq!(store.find_by_path_suffix("message\\mod.rs"), Some(mod_id));
        assert_eq!(store.find_by_path_suffix("bar_extra.rs"), Some(bar_id));
        let full = mod_rs.canonicalize().unwrap();
        assert_eq!(
            store.find_by_path_suffix(&full.to_string_lossy()),
            Some(mod_id)
        );
        assert_eq!(store.find_by_path_suffix("e/mod.rs"), None);
        assert_eq!(store.find_by_path_suffix("bar.rs"), None);
        assert_eq!(store.find_by_path_suffix(".rs"), None);
        assert_eq!(store.find_by_path_suffix(""), None);
        assert_eq!(store.find_by_path_suffix("/"), None);
    }

    #[test]
    fn test_lazy_file_store_register() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file1 = temp_dir.path().join("file1.txt");
        let file2 = temp_dir.path().join("file2.txt");
        std::fs::write(&file1, "hello").expect("Failed to write file1");
        std::fs::write(&file2, "world").expect("Failed to write file2");

        let mut store = LazyFileStore::new();

        // Register files (should be instant, no I/O)
        let id1 = store.register_file(&file1);
        let id2 = store.register_file(&file2);

        assert_eq!(id1, 0);
        assert_eq!(id2, 1);
        assert_eq!(store.len(), 2);

        // Access one file.
        let f1 = store.get(id1).unwrap();
        assert_eq!(f1.as_str().unwrap(), "hello");
    }

    #[test]
    fn test_lazy_file_store_bulk_register() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let paths: Vec<PathBuf> = (0..100)
            .map(|i| {
                let path = temp_dir.path().join(format!("file{}.txt", i));
                std::fs::write(&path, format!("content {}", i)).unwrap();
                path
            })
            .collect();

        let mut store = LazyFileStore::new();
        let ids = store.register_files_bulk(&paths);

        assert_eq!(ids.len(), 100);
        assert_eq!(store.len(), 100);

        // Access just one file
        let content = store.get(50).unwrap().as_str().unwrap();
        assert_eq!(content, "content 50");
    }

    #[test]
    fn test_lazy_file_store_duplicate_handling() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("test.txt");
        std::fs::write(&file_path, "hello").expect("Failed to write test file");

        let mut store = LazyFileStore::new();
        let id1 = store.register_file(&file_path);
        let id2 = store.register_file(&file_path);

        assert_eq!(id1, id2);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn test_lazy_file_store_get_path() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("test.txt");
        std::fs::write(&file_path, "content").expect("Failed to write test file");

        let mut store = LazyFileStore::new();
        let id = store.register_file(&file_path);

        // get_path works without mapping
        let path = store.get_path(id).expect("Failed to get path");
        assert!(path.ends_with("test.txt"));
    }

    #[test]
    fn test_lazy_file_nonexistent() {
        let lazy = LazyMappedFile::new("/nonexistent/path/to/file.txt");
        assert!(lazy.as_str().is_err());
        assert!(lazy.len().is_err());
    }

    #[test]
    fn test_lazy_file_invalid_utf8() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("binary.bin");

        // Genuinely binary bytes: not valid UTF-8, no BOM, contains null bytes.
        // Even with encoding transcoding enabled, this should be rejected as binary.
        let binary_bytes: &[u8] = &[0x81, 0x82, 0x83, 0x84, 0x00, 0x00, 0x01, 0x02];
        let mut file = std::fs::File::create(&file_path).expect("Failed to create file");
        file.write_all(binary_bytes).unwrap();
        drop(file);

        let lazy = LazyMappedFile::new(&file_path);
        assert!(lazy.as_str().is_err());

        // as_bytes should work
        assert_eq!(lazy.as_bytes().unwrap(), binary_bytes);
    }

    // ---------------------------------------------------------------------------
    // Reads, rewrites and memory footprint
    // ---------------------------------------------------------------------------

    /// Every access reads the file as it is on disk now, whatever its size:
    /// a rewrite is visible immediately and nothing is held between reads.
    #[test]
    fn test_files_are_read_fresh_on_every_access() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("big.txt");
        let first = format!("first {}", "x".repeat(2 * 1024 * 1024));
        std::fs::write(&file_path, &first).unwrap();
        let file = LazyMappedFile::new(&file_path);
        assert_eq!(file.as_str().unwrap().len(), first.len());
        std::fs::write(&file_path, "second content").unwrap();
        assert_eq!(file.as_str().unwrap(), "second content");
        assert_eq!(file.as_bytes().unwrap().as_ref(), b"second content");
        assert_eq!(file.len().unwrap(), 14);
    }

    /// A large file rewritten in place (truncated, then written: what most
    /// tools do to lockfiles, bundles and generated JSON) while searches read
    /// it. Through a memory map the next touch of a page past the new end of
    /// file was a SIGBUS that killed the server (this test process too).
    #[test]
    fn test_large_file_rewritten_in_place_while_read() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("lock.json");
        let content = "\"needle\": 1,\n".repeat(200_000); // ~2.6 MB
        std::fs::write(&file_path, &content).unwrap();
        let file = Arc::new(LazyMappedFile::new(&file_path));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (file, stop) = (Arc::clone(&file), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let mut reads = 0usize;
                    while !stop.load(Ordering::Relaxed) {
                        if let Ok(text) = file.as_str() {
                            std::hint::black_box(text.matches("needle").count());
                        }
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < until {
            let mut f = std::fs::File::create(&file_path).unwrap(); // truncates
            f.write_all(&content.as_bytes()[..4096]).unwrap();
            f.flush().unwrap();
            f.write_all(&content.as_bytes()[4096..]).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            assert!(r.join().unwrap() > 0);
        }
        assert_eq!(file.as_str().unwrap().len(), content.len());
    }

    /// Roadmap 6.3: a path is stored once, shared between the entry and the
    /// path map, and the per-file entry stays small.
    #[test]
    fn test_paths_are_interned_and_entries_are_small() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let p = temp_dir.path().join("a.txt");
        std::fs::write(&p, "x").unwrap();
        let mut store = LazyFileStore::new();
        let id = store.add_file(&p).unwrap();
        let entry = store.get(id).unwrap();
        // One owner in the entry, one in the path map.
        assert_eq!(Arc::strong_count(&entry.path), 2);
        assert_eq!(
            store.find_by_exact_path(&p.canonicalize().unwrap()),
            Some(id)
        );
        // Refreshing and tombstoning keep the map and the entry in sync.
        assert!(store.refresh_file_by_id(id));
        assert_eq!(Arc::strong_count(&store.get(id).unwrap().path), 2);
        store.remove_file_by_id(id);
        assert!(store.get(id).is_none());
        assert_eq!(store.find_by_exact_path(&p.canonicalize().unwrap()), None);
        assert!(
            std::mem::size_of::<LazyMappedFile>() <= 64,
            "per-file entry grew to {} bytes",
            std::mem::size_of::<LazyMappedFile>()
        );
    }

    /// The reason small files are not mapped: truncating a file that a
    /// searcher is reading must not crash the process. With owned reads the
    /// reader simply sees the new content.
    #[test]
    fn test_small_file_survives_concurrent_truncation() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let file_path = temp_dir.path().join("t.txt");
        std::fs::write(&file_path, "a".repeat(8192)).unwrap();
        let lazy = LazyMappedFile::new(&file_path);
        assert_eq!(lazy.as_str().unwrap().len(), 8192);
        std::fs::write(&file_path, "b").unwrap(); // in-place truncate + rewrite
        assert_eq!(lazy.as_str().unwrap(), "b");
    }

    #[test]
    fn test_is_ascii_fast_boundaries() {
        for len in [0, 1, 15, 16, 17, 31, 32, 33, 127, 128, 129, 260] {
            let mut buf = vec![b'a'; len];
            assert!(is_ascii_fast(&buf), "all ASCII len={len}");
            if len > 0 {
                for pos in [0, len / 2, len - 1] {
                    buf[pos] = 0x80;
                    assert!(!is_ascii_fast(&buf), "non-ASCII at {pos} of len={len}");
                    buf[pos] = b'a';
                }
            }
        }
    }

    #[test]
    fn test_with_utf8_or_raw_bom_and_fallback() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let bom_path = temp_dir.path().join("bom.txt");
        std::fs::write(&bom_path, b"\xEF\xBB\xBFhello\nworld\n").unwrap();
        let lazy = LazyMappedFile::new(&bom_path);
        let got = lazy
            .with_utf8_or_raw(|raw| Some(raw.to_vec()), |_| panic!("should use fast path"))
            .unwrap();
        assert_eq!(got, b"hello\nworld\n");

        // When `fast` returns None, `fallback` runs on the decoded/transcoded text.
        let latin1_path = temp_dir.path().join("latin1.txt");
        std::fs::write(&latin1_path, b"caf\xE9\n").unwrap();
        let lazy_l1 = LazyMappedFile::new(&latin1_path);
        let got = lazy_l1
            .with_utf8_or_raw(
                |raw| std::str::from_utf8(raw).ok().map(str::to_string),
                |s| s.to_string(),
            )
            .unwrap();
        assert_eq!(got, "café\n");
    }

    #[test]
    fn test_live_ids_bitmap_matches_live_ids() {
        let mut store = LazyFileStore::new();
        for i in 0..200u32 {
            if i % 17 == 0 {
                store.push_dead_slot();
            } else {
                store.register_file(format!("/tmp/f_{i}.rs"));
            }
        }
        store.remove_file_by_id(5);
        store.remove_file_by_id(63);
        store.remove_file_by_id(64);
        store.remove_file_by_id(199);
        let expected: roaring::RoaringBitmap = store.live_ids().collect();
        assert_eq!(store.live_ids_bitmap(), expected);
    }
}
