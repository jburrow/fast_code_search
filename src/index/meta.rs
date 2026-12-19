//! The metadata section of the index file (format v16), written and read
//! by hand.
//!
//! Until v15 this section was bincode 1.x, which is no longer maintained
//! (RUSTSEC-2025-0141). The encoding here has no dependencies and no
//! `unsafe` beyond [`super::pod`]'s byte blocks:
//!
//! ```text
//! SECTIONS  each section's bytes, back to back
//! TOC       count × { tag:u32, offset:u64, len:u64 }   (offsets from META's start)
//! count:u32
//! ```
//!
//! Inside a section every number is little-endian. A count or a byte
//! length is a `u64`; a string or a path is its length then its bytes; an
//! integer table is one byte block ([`super::pod`]). The table of contents
//! sits at the end so a save can stream each section without knowing its
//! length first.
//!
//! The reader checks every length against the bytes that are left before
//! it allocates or slices, rejects unknown, repeated or overlapping
//! sections, and requires each section to be read to its last byte. A
//! damaged file is therefore an error naming the section, never a panic
//! or an outsized allocation (`tests` below flip every byte of a sample).

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::persistence::{
    DirStamp, DirStamps, PersistedFileMetadata, PersistedIndex, PersistedSymbolNames,
    PersistedTrigramIndex,
};
use super::pod::{from_le_bytes, to_le_bytes, Pod};
use crate::symbols::extractor::PackedRef;
use crate::symbols::PersistedSymbols;

/// Section tags. Each appears at most once; the two marked optional may
/// be absent (the field is then `None`).
const HEAD: u32 = 1;
const FILES: u32 = 2;
const SYMBOLS: u32 = 3;
const EDGES: u32 = 4;
const PENDING_IMPORTS: u32 = 5;
const REFERENCE_NAMES: u32 = 6;
const REFERENCES: u32 = 7;
/// Optional.
const SYMBOL_NAMES: u32 = 8;
/// Optional.
const DIR_STAMPS: u32 = 9;
const DEAD_SLOTS: u32 = 10;

fn section_name(tag: u32) -> &'static str {
    match tag {
        HEAD => "head",
        FILES => "files",
        SYMBOLS => "symbols",
        EDGES => "dependency edges",
        PENDING_IMPORTS => "pending imports",
        REFERENCE_NAMES => "reference names",
        REFERENCES => "references",
        SYMBOL_NAMES => "symbol names",
        DIR_STAMPS => "folder stamps",
        DEAD_SLOTS => "empty slots",
        _ => "unknown",
    }
}

const TOC_ENTRY_LEN: usize = 4 + 8 + 8;

/// "No configured root" in the file table's root column.
const NO_ROOT: u32 = u32::MAX;

// ------------------------------------------------------------------ write

struct Out<W: Write> {
    w: W,
    pos: u64,
}

impl<W: Write> Out<W> {
    fn bytes(&mut self, b: &[u8]) -> io::Result<()> {
        self.w.write_all(b)?;
        self.pos += b.len() as u64;
        Ok(())
    }
    fn u32(&mut self, v: u32) -> io::Result<()> {
        self.bytes(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> io::Result<()> {
        self.bytes(&v.to_le_bytes())
    }
    fn len(&mut self, n: usize) -> io::Result<()> {
        self.u64(n as u64)
    }
    fn blob(&mut self, b: &[u8]) -> io::Result<()> {
        self.len(b.len())?;
        self.bytes(b)
    }
    fn str(&mut self, s: &str) -> io::Result<()> {
        self.blob(s.as_bytes())
    }
    fn strs(&mut self, v: &[String]) -> io::Result<()> {
        self.len(v.len())?;
        v.iter().try_for_each(|s| self.str(s))
    }
    fn path(&mut self, p: &Path) -> io::Result<()> {
        self.blob(&path_to_bytes(p))
    }
    fn pod<T: Pod>(&mut self, v: &[T]) -> io::Result<()> {
        self.blob(&to_le_bytes(v))
    }
    /// A column of `u64`s as one block of `8 * n` bytes, batched through a
    /// stack buffer to avoid a `write_all` call per element.
    fn u64s(&mut self, v: impl ExactSizeIterator<Item = u64>) -> io::Result<()> {
        self.len(v.len() * 8)?;
        let mut buf = [0u8; 2048];
        let mut used = 0usize;
        for x in v {
            buf[used..used + 8].copy_from_slice(&x.to_le_bytes());
            used += 8;
            if used == buf.len() {
                self.bytes(&buf)?;
                used = 0;
            }
        }
        if used > 0 {
            self.bytes(&buf[..used])?;
        }
        Ok(())
    }
    fn section(
        &mut self,
        toc: &mut Vec<(u32, u64, u64)>,
        tag: u32,
        body: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        let start = self.pos;
        body(self)?;
        toc.push((tag, start, self.pos - start));
        Ok(())
    }
}

/// Write `idx`'s metadata (everything but the posting lists) to `w`;
/// returns the number of bytes written.
pub(crate) fn write<W: Write>(idx: &PersistedIndex, w: W) -> io::Result<u64> {
    let mut out = Out { w, pos: 0 };
    let mut toc = Vec::with_capacity(10);
    out.section(&mut toc, HEAD, |o| {
        o.u32(idx.version)?;
        o.str(&idx.config_fingerprint)?;
        o.strs(&idx.indexed_paths)
    })?;
    out.section(&mut toc, FILES, |o| write_files(o, &idx.files))?;
    out.section(&mut toc, SYMBOLS, |o| {
        let s = &idx.symbols;
        o.str(&s.names)?;
        o.pod(&s.name_starts)?;
        o.pod(&s.file_ranges)?;
        o.pod(&s.symbols)
    })?;
    out.section(&mut toc, EDGES, |o| {
        o.len(idx.dependency_edges.len() * 8)?;
        let mut buf = [0u8; 2048];
        let mut used = 0usize;
        for &(a, b) in &idx.dependency_edges {
            buf[used..used + 4].copy_from_slice(&a.to_le_bytes());
            buf[used + 4..used + 8].copy_from_slice(&b.to_le_bytes());
            used += 8;
            if used == buf.len() {
                o.bytes(&buf)?;
                used = 0;
            }
        }
        if used > 0 {
            o.bytes(&buf[..used])?;
        }
        Ok(())
    })?;
    out.section(&mut toc, PENDING_IMPORTS, |o| {
        o.len(idx.pending_imports.len())?;
        for (pos, path, imports) in &idx.pending_imports {
            o.u32(*pos)?;
            o.path(path)?;
            o.strs(imports)?;
        }
        Ok(())
    })?;
    out.section(&mut toc, REFERENCE_NAMES, |o| o.strs(&idx.reference_names))?;
    out.section(&mut toc, REFERENCES, |o| {
        // Counts per file, then every file's references in one block.
        let counts: Vec<u32> = idx
            .references
            .iter()
            .map(|r| u32::try_from(r.len()).map_err(|_| too_large("references of one file")))
            .collect::<io::Result<_>>()?;
        o.pod(&counts)?;
        let total: usize = idx.references.iter().map(Vec::len).sum();
        o.len(total * std::mem::size_of::<PackedRef>())?;
        idx.references
            .iter()
            .try_for_each(|r| o.bytes(&to_le_bytes(r)))
    })?;
    if let Some(n) = &idx.symbol_names {
        out.section(&mut toc, SYMBOL_NAMES, |o| {
            o.str(&n.text)?;
            o.pod(&n.starts)?;
            o.pod(&n.file_ranges)?;
            o.pod(&n.files)?;
            o.pod(&n.kinds)?;
            o.pod(&n.stale)
        })?;
    }
    if let Some(d) = &idx.dir_stamps {
        out.section(&mut toc, DIR_STAMPS, |o| {
            o.u64(d.global)?;
            o.len(d.dirs.len())?;
            for s in &d.dirs {
                o.path(&s.path)?;
                o.u64(s.mtime_ns)?;
                o.u64(s.ignores)?;
                o.u32(s.files)?;
            }
            Ok(())
        })?;
    }
    out.section(&mut toc, DEAD_SLOTS, |o| o.pod(&idx.dead_slots))?;

    for &(tag, offset, len) in &toc {
        out.u32(tag)?;
        out.u64(offset)?;
        out.u64(len)?;
    }
    out.u32(toc.len() as u32)?;
    Ok(out.pos)
}

/// The file table as columns: path lengths, all path bytes, mtimes,
/// sizes, then the distinct configured roots and each file's root.
fn write_files<W: Write>(o: &mut Out<W>, files: &[PersistedFileMetadata]) -> io::Result<()> {
    o.len(files.len())?;
    let paths: Vec<std::borrow::Cow<'_, [u8]>> =
        files.iter().map(|f| path_to_bytes(&f.path)).collect();
    let lens: Vec<u32> = paths
        .iter()
        .map(|p| u32::try_from(p.len()).map_err(|_| too_large("path")))
        .collect::<io::Result<_>>()?;
    o.pod(&lens)?;
    o.len(paths.iter().map(|p| p.len()).sum())?;
    paths.iter().try_for_each(|p| o.bytes(p))?;
    o.u64s(files.iter().map(|f| f.mtime))?;
    o.u64s(files.iter().map(|f| f.size))?;

    // A handful of roots shared by every file: stored once each.
    let mut roots: Vec<&str> = Vec::new();
    let mut root_of: Vec<u32> = Vec::with_capacity(files.len());
    for f in files {
        root_of.push(match f.source_base_path.as_deref() {
            None => NO_ROOT,
            Some(r) => match roots.iter().rposition(|&x| x == r) {
                Some(i) => i as u32,
                None => {
                    roots.push(r);
                    (roots.len() - 1) as u32
                }
            },
        });
    }
    o.len(roots.len())?;
    roots.iter().try_for_each(|r| o.str(r))?;
    o.pod(&root_of)
}

fn too_large(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{what} too large for the index format"),
    )
}

/// A path's bytes on disk: raw on Unix, so a non-UTF-8 name round-trips;
/// UTF-8 of the lossy string elsewhere.
fn path_to_bytes(p: &Path) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::borrow::Cow::Borrowed(p.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        match p.to_string_lossy() {
            std::borrow::Cow::Borrowed(s) => std::borrow::Cow::Borrowed(s.as_bytes()),
            std::borrow::Cow::Owned(s) => std::borrow::Cow::Owned(s.into_bytes()),
        }
    }
}

fn path_from_bytes(b: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(b))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(b).into_owned())
    }
}

// ------------------------------------------------------------------- read

/// Why the metadata section could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    section: &'static str,
    what: String,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "metadata section `{}`: {}", self.section, self.what)
    }
}

impl std::error::Error for DecodeError {}

type Result<T> = std::result::Result<T, DecodeError>;

/// A bounds-checked cursor over one section.
struct In<'a> {
    b: &'a [u8],
    pos: usize,
    section: &'static str,
}

impl<'a> In<'a> {
    fn new(b: &'a [u8], section: &'static str) -> Self {
        Self { b, pos: 0, section }
    }
    fn err(&self, what: impl Into<String>) -> DecodeError {
        DecodeError {
            section: self.section,
            what: what.into(),
        }
    }
    fn left(&self) -> usize {
        self.b.len() - self.pos
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.left() {
            return Err(self.err(format!(
                "needs {n} bytes at offset {}, only {} left",
                self.pos,
                self.left()
            )));
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }
    fn u32(&mut self) -> Result<u32> {
        self.array().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Result<u64> {
        self.array().map(u64::from_le_bytes)
    }
    /// A count of items each at least `min_item` bytes long, checked
    /// against what is left so a damaged count cannot drive an allocation.
    fn count(&mut self, min_item: usize) -> Result<usize> {
        let at = self.pos;
        let n = self.u64()?;
        match usize::try_from(n) {
            Ok(n) if n.saturating_mul(min_item.max(1)) <= self.left() => Ok(n),
            _ => Err(self.err(format!(
                "count {n} at offset {at} is more than the {} bytes left hold",
                self.left()
            ))),
        }
    }
    fn blob(&mut self) -> Result<&'a [u8]> {
        let n = self.count(1)?;
        self.take(n)
    }
    fn string(&mut self) -> Result<String> {
        let at = self.pos;
        let b = self.blob()?;
        let ascii = if b.len() < 32 {
            b.is_ascii()
        } else {
            crate::index::lazy_file_store::is_ascii_fast(b)
        };
        if ascii {
            // SAFETY: checked every byte is `< 0x80`.
            return Ok(unsafe { String::from_utf8_unchecked(b.to_vec()) });
        }
        let s = std::str::from_utf8(b)
            .map_err(|_| self.err(format!("text at offset {at} is not UTF-8")))?;
        Ok(s.to_owned())
    }
    fn strings(&mut self) -> Result<Vec<String>> {
        let n = self.count(8)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.string()?);
        }
        Ok(out)
    }
    fn path(&mut self) -> Result<PathBuf> {
        self.blob().map(path_from_bytes)
    }
    fn pod<T: Pod>(&mut self) -> Result<Vec<T>> {
        let at = self.pos;
        let b = self.blob()?;
        from_le_bytes(b).ok_or_else(|| {
            self.err(format!(
                "table at offset {at} is {} bytes, not a whole number of {}-byte values",
                b.len(),
                std::mem::size_of::<T>()
            ))
        })
    }
    /// A column of exactly `n` little-endian `u32`s, borrowed directly from the buffer.
    fn u32_chunks(&mut self, n: usize, label: &str) -> Result<&'a [[u8; 4]]> {
        let at = self.pos;
        let b = self.blob()?;
        if b.len() != n.saturating_mul(4) {
            return Err(self.err(format!(
                "{label} at offset {at} is {} bytes, expected {n} values",
                b.len()
            )));
        }
        Ok(b.as_chunks::<4>().0)
    }
    /// A column of exactly `n` little-endian `u64`s, borrowed directly from the buffer.
    fn u64_chunks(&mut self, n: usize) -> Result<&'a [[u8; 8]]> {
        let at = self.pos;
        let b = self.blob()?;
        if b.len() != n.saturating_mul(8) {
            return Err(self.err(format!(
                "column at offset {at} is {} bytes, expected {n} values",
                b.len()
            )));
        }
        Ok(b.as_chunks::<8>().0)
    }
    fn finish(self) -> Result<()> {
        if self.left() != 0 {
            return Err(self.err(format!("{} unread bytes at the end", self.left())));
        }
        Ok(())
    }
}

/// Read the metadata written by [`write`]. The returned index has no
/// posting lists (`trigram_index` is empty).
pub(crate) fn read(meta: &[u8]) -> Result<PersistedIndex> {
    let sections = table_of_contents(meta)?;
    let get = |tag: u32| sections[tag as usize].map(|b| In::new(b, section_name(tag)));
    let need = |tag: u32| {
        get(tag).ok_or_else(|| DecodeError {
            section: section_name(tag),
            what: "missing".into(),
        })
    };

    let decode_head_files_edges = || -> Result<_> {
        let mut r = need(HEAD)?;
        let version = r.u32()?;
        let config_fingerprint = r.string()?;
        let indexed_paths = r.strings()?;
        r.finish()?;

        let mut r = need(FILES)?;
        let files = read_files(&mut r)?;
        r.finish()?;

        let mut r = need(EDGES)?;
        let dependency_edges = r
            .pod::<[u32; 2]>()?
            .into_iter()
            .map(|[a, b]| (a, b))
            .collect();
        r.finish()?;

        let dir_stamps = match get(DIR_STAMPS) {
            None => None,
            Some(mut r) => {
                let global = r.u64()?;
                let n = r.count(8 + 8 + 8 + 4)?;
                let mut dirs = Vec::with_capacity(n);
                for _ in 0..n {
                    dirs.push(DirStamp {
                        path: r.path()?,
                        mtime_ns: r.u64()?,
                        ignores: r.u64()?,
                        files: r.u32()?,
                    });
                }
                r.finish()?;
                Some(DirStamps { global, dirs })
            }
        };

        let mut r = need(DEAD_SLOTS)?;
        let dead_slots = r.pod()?;
        r.finish()?;

        Ok((
            version,
            config_fingerprint,
            indexed_paths,
            files,
            dependency_edges,
            dir_stamps,
            dead_slots,
        ))
    };

    let decode_symbols = || -> Result<_> {
        let mut r = need(SYMBOLS)?;
        let symbols = PersistedSymbols {
            names: r.string()?,
            name_starts: r.pod()?,
            file_ranges: r.pod()?,
            symbols: r.pod()?,
        };
        r.finish()?;

        let symbol_names = match get(SYMBOL_NAMES) {
            None => None,
            Some(mut r) => {
                let n = PersistedSymbolNames {
                    text: r.string()?,
                    starts: r.pod()?,
                    file_ranges: r.pod()?,
                    files: r.pod()?,
                    kinds: r.pod()?,
                    stale: r.pod()?,
                };
                r.finish()?;
                Some(n)
            }
        };
        Ok((symbols, symbol_names))
    };

    let decode_refs_and_imports = || -> Result<_> {
        let mut r = need(PENDING_IMPORTS)?;
        let n = r.count(4 + 8 + 8)?;
        let mut pending_imports = Vec::with_capacity(n);
        for _ in 0..n {
            pending_imports.push((r.u32()?, r.path()?, r.strings()?));
        }
        r.finish()?;

        let mut r = need(REFERENCE_NAMES)?;
        let reference_names = r.strings()?;
        r.finish()?;

        let mut r = need(REFERENCES)?;
        let references = read_references(&mut r)?;
        r.finish()?;

        Ok((pending_imports, reference_names, references))
    };

    let (head_res, sym_res, ref_res) =
        if meta.len() >= 1024 * 1024 && rayon::current_num_threads() > 1 {
            let (h, (s, r)) = rayon::join(decode_head_files_edges, || {
                rayon::join(decode_symbols, decode_refs_and_imports)
            });
            (h, s, r)
        } else {
            (
                decode_head_files_edges(),
                decode_symbols(),
                decode_refs_and_imports(),
            )
        };

    let (
        version,
        config_fingerprint,
        indexed_paths,
        files,
        dependency_edges,
        dir_stamps,
        dead_slots,
    ) = head_res?;
    let (symbols, symbol_names) = sym_res?;
    let (pending_imports, reference_names, references) = ref_res?;

    Ok(PersistedIndex {
        version,
        config_fingerprint,
        indexed_paths,
        files,
        trigram_index: PersistedTrigramIndex::default(),
        symbols,
        dependency_edges,
        pending_imports,
        reference_names,
        references,
        symbol_names,
        dir_stamps,
        dead_slots,
    })
}

/// Each known section's bytes, by tag (`None` where absent).
fn table_of_contents(meta: &[u8]) -> Result<[Option<&[u8]>; 11]> {
    let toc_err = |what: String| DecodeError {
        section: "table of contents",
        what,
    };
    let Some(count_at) = meta.len().checked_sub(4) else {
        return Err(toc_err(format!("section is only {} bytes", meta.len())));
    };
    let count = u32::from_le_bytes(meta[count_at..].try_into().expect("4 bytes")) as usize;
    let Some(toc_at) = count
        .checked_mul(TOC_ENTRY_LEN)
        .and_then(|n| count_at.checked_sub(n))
    else {
        return Err(toc_err(format!(
            "{count} sections do not fit in {} bytes",
            meta.len()
        )));
    };
    let mut sections: [Option<&[u8]>; 11] = [None; 11];
    let mut end = 0u64;
    let mut r = In::new(&meta[toc_at..count_at], "table of contents");
    for _ in 0..count {
        let tag = r.u32()?;
        let offset = r.u64()?;
        let len = r.u64()?;
        let name = section_name(tag);
        let slot = sections
            .get_mut(tag as usize)
            .filter(|_| tag != 0)
            .ok_or_else(|| toc_err(format!("unknown section tag {tag}")))?;
        if slot.is_some() {
            return Err(toc_err(format!("section `{name}` appears twice")));
        }
        // Back to back, in order, before the table: no overlap, no gaps.
        if offset != end || offset.checked_add(len).is_none_or(|e| e > toc_at as u64) {
            return Err(toc_err(format!(
                "section `{name}` at {offset}+{len} is out of place (expected at {end}, before {toc_at})"
            )));
        }
        end = offset + len;
        *slot = Some(&meta[offset as usize..end as usize]);
    }
    if end != toc_at as u64 {
        return Err(toc_err(format!(
            "{} bytes between the last section and the table",
            toc_at as u64 - end
        )));
    }
    Ok(sections)
}

fn read_files(r: &mut In<'_>) -> Result<Vec<PersistedFileMetadata>> {
    // Each file costs at least 4 (length) + 8 (mtime) + 8 (size) + 4
    // (root) bytes.
    let n = r.count(24)?;
    let lens = r.u32_chunks(n, "path lengths")?;
    let paths = r.blob()?;
    if lens
        .iter()
        .map(|c| u32::from_le_bytes(*c) as u64)
        .sum::<u64>()
        != paths.len() as u64
    {
        return Err(r.err("path lengths do not add up to the path bytes"));
    }
    let mtimes = r.u64_chunks(n)?;
    let sizes = r.u64_chunks(n)?;
    let roots = r.strings()?;
    let root_of = r.u32_chunks(n, "roots")?;
    let mut files = Vec::with_capacity(n);
    let mut at = 0usize;
    for i in 0..n {
        let len = u32::from_le_bytes(lens[i]) as usize;
        let end = at + len;
        let source_base_path = match u32::from_le_bytes(root_of[i]) {
            NO_ROOT => None,
            k => Some(
                roots
                    .get(k as usize)
                    .ok_or_else(|| r.err(format!("file {i} names root {k} of {}", roots.len())))?
                    .clone(),
            ),
        };
        files.push(PersistedFileMetadata {
            path: path_from_bytes(&paths[at..end]),
            mtime: u64::from_le_bytes(mtimes[i]),
            size: u64::from_le_bytes(sizes[i]),
            source_base_path,
        });
        at = end;
    }
    Ok(files)
}

fn read_references(r: &mut In<'_>) -> Result<Vec<Vec<PackedRef>>> {
    const SIZE: usize = std::mem::size_of::<PackedRef>();
    let counts: Vec<u32> = r.pod()?;
    let at = r.pos;
    let all = r.blob()?;
    if counts.iter().map(|&c| c as u64 * SIZE as u64).sum::<u64>() != all.len() as u64 {
        return Err(r.err(format!(
            "per-file counts do not add up to the {} bytes of references at offset {at}",
            all.len()
        )));
    }
    // Each file's references straight from the bytes: one copy, no
    // intermediate table.
    let mut rest = all;
    Ok(counts
        .iter()
        .map(|&c| {
            let (mine, tail) = rest.split_at(c as usize * SIZE);
            rest = tail;
            from_le_bytes(mine).expect("whole number of references")
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::extractor::RefKind;

    fn sample() -> PersistedIndex {
        let mut idx = PersistedIndex::new(
            "fingerprint".into(),
            vec!["/a".into(), "/b".into()],
            vec![
                PersistedFileMetadata {
                    path: "/a/x.rs".into(),
                    mtime: 1,
                    size: 2,
                    source_base_path: Some("/a".into()),
                },
                PersistedFileMetadata {
                    path: "/b/y.py".into(),
                    mtime: u64::MAX,
                    size: 0,
                    source_base_path: Some("/b".into()),
                },
                PersistedFileMetadata {
                    path: "".into(),
                    mtime: 0,
                    size: 0,
                    source_base_path: None,
                },
            ],
            PersistedSymbols::default(),
            vec![(0, 1), (1, 0)],
            vec![(1, "/b/y.py".into(), vec!["os".into(), "missing".into()])],
            vec!["f".into(), "g".into()],
            vec![
                vec![PackedRef::new(0, 1, 2, RefKind::Call)],
                vec![],
                vec![
                    PackedRef::new(1, 3, 4, RefKind::Call),
                    PackedRef::new(0, 5, 6, RefKind::Call),
                ],
            ],
        )
        .unwrap();
        idx.symbol_names = Some(PersistedSymbolNames {
            text: "f\ng\n".into(),
            starts: vec![0, 2],
            file_ranges: vec![0, 1, 2],
            files: vec![0, 2],
            kinds: vec![1, 2],
            stale: vec![],
        });
        idx.dir_stamps = Some(DirStamps {
            global: 9,
            dirs: vec![DirStamp {
                path: "/a".into(),
                mtime_ns: 3,
                ignores: 4,
                files: 1,
            }],
        });
        idx.dead_slots = vec![2];
        idx
    }

    fn encode(idx: &PersistedIndex) -> Vec<u8> {
        let mut v = Vec::new();
        let n = write(idx, &mut v).unwrap();
        assert_eq!(n as usize, v.len());
        v
    }

    fn assert_same(a: &PersistedIndex, b: &PersistedIndex) {
        assert_eq!(a.version, b.version);
        assert_eq!(a.config_fingerprint, b.config_fingerprint);
        assert_eq!(a.indexed_paths, b.indexed_paths);
        assert_eq!(a.files.len(), b.files.len());
        for (x, y) in a.files.iter().zip(&b.files) {
            assert_eq!(
                (&x.path, x.mtime, x.size, &x.source_base_path),
                (&y.path, y.mtime, y.size, &y.source_base_path)
            );
        }
        assert_eq!(a.symbols, b.symbols);
        assert_eq!(a.dependency_edges, b.dependency_edges);
        assert_eq!(a.pending_imports, b.pending_imports);
        assert_eq!(a.reference_names, b.reference_names);
        assert_eq!(a.references, b.references);
        assert_eq!(a.symbol_names, b.symbol_names);
        assert_eq!(a.dir_stamps, b.dir_stamps);
        assert_eq!(a.dead_slots, b.dead_slots);
    }

    #[test]
    fn round_trips_every_field() {
        let idx = sample();
        assert_same(&read(&encode(&idx)).unwrap(), &idx);
    }

    #[test]
    fn round_trips_empty_and_absent_sections() {
        let idx = PersistedIndex::new(
            String::new(),
            vec![],
            vec![],
            PersistedSymbols::default(),
            vec![],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let back = read(&encode(&idx)).unwrap();
        assert_same(&back, &idx);
        assert!(back.symbol_names.is_none() && back.dir_stamps.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_round_trip_everywhere() {
        use std::os::unix::ffi::OsStringExt;
        let weird = PathBuf::from(std::ffi::OsString::from_vec(b"/a/\xe9\xff.rs".to_vec()));
        let mut idx = sample();
        idx.files[0].path = weird.clone();
        idx.pending_imports[0].1 = weird.clone();
        idx.dir_stamps.as_mut().unwrap().dirs[0].path = weird.clone();
        assert_same(&read(&encode(&idx)).unwrap(), &idx);
    }

    /// Every truncation and every single-byte change of a valid section
    /// is either read or refused with an error: never a panic, and never
    /// an allocation larger than the input allows.
    #[test]
    fn damaged_bytes_never_panic() {
        let good = encode(&sample());
        for len in 0..good.len() {
            assert!(read(&good[..len]).is_err(), "truncated to {len} was read");
        }
        for pos in 0..good.len() {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[pos] ^= flip;
                let _ = read(&bad);
            }
        }
    }

    #[test]
    fn errors_name_the_section() {
        let mut bytes = encode(&sample());
        // Corrupt the files count (first u64 of the second section).
        let files_at = {
            let mut v = Vec::new();
            let mut o = Out { w: &mut v, pos: 0 };
            let idx = sample();
            o.u32(idx.version).unwrap();
            o.str(&idx.config_fingerprint).unwrap();
            o.strs(&idx.indexed_paths).unwrap();
            o.pos as usize
        };
        bytes[files_at..files_at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        let err = read(&bytes).err().expect("must be refused").to_string();
        assert!(err.contains("`files`") && err.contains("count"), "{err}");
    }

    #[test]
    fn rejects_bad_table_of_contents() {
        let good = encode(&sample());
        let count_at = good.len() - 4;
        // An absurd section count.
        let mut bad = good.clone();
        bad[count_at..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read(&bad)
            .err()
            .expect("must be refused")
            .to_string()
            .contains("table of contents"));
        // A missing required section: drop the last entry (empty slots).
        let mut bad = good[..count_at - TOC_ENTRY_LEN].to_vec();
        let n = u32::from_le_bytes(good[count_at..].try_into().unwrap()) - 1;
        bad.extend_from_slice(&n.to_le_bytes());
        assert!(read(&bad).is_err());
        // An unknown tag.
        let toc_at = count_at - (n as usize + 1) * TOC_ENTRY_LEN;
        let mut bad = good.clone();
        bad[toc_at..toc_at + 4].copy_from_slice(&99u32.to_le_bytes());
        assert!(read(&bad)
            .err()
            .expect("must be refused")
            .to_string()
            .contains("unknown"));
    }
}
