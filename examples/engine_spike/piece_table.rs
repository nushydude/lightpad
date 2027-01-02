//! Read-only memory-mapped file + append-only piece table with lazy line-start index,
//! O(1) undo/redo deltas, and exact UTF-8 <-> UTF-16 offset conversion.

use std::{
    ffi::OsStr, io, ops::Range, os::windows::ffi::OsStrExt, path::Path, ptr::null_mut, slice,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileSizeEx, OPEN_EXISTING,
    },
    System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READONLY, UnmapViewOfFile,
    },
};

/// Read-only Win32 file mapping (`CreateFileMappingW` + `MapViewOfFile`) with RAII cleanup.
pub struct MappedFile {
    file: HANDLE,
    mapping: HANDLE,
    view: *const u8,
    len: usize,
}

// SAFETY: The mapped view is strictly read-only (`PAGE_READONLY` / `FILE_MAP_READ`) and
// the OS handles remain valid until `Drop`. Concurrent mutation by an external process
// is a documented caveat in ADR-0012 (the same risk any mmap-based editor accepts unless
// copying/locking the file).
unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    /// Opens `path` read-only and maps its entire contents without reading/copying bytes.
    /// Zero-byte files return an empty mapping without calling `CreateFileMappingW`.
    pub fn open(path: &Path) -> io::Result<Self> {
        let wide = to_wide_null(path.as_os_str());
        let file = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null_mut(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE || file.is_null() {
            return Err(io::Error::last_os_error());
        }

        let mut size: i64 = 0;
        let ok = unsafe { GetFileSizeEx(file, &mut size) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(file) };
            return Err(err);
        }
        if size < 0 {
            unsafe { CloseHandle(file) };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "negative file size",
            ));
        }
        let len = usize::try_from(size).map_err(|_| {
            unsafe { CloseHandle(file) };
            io::Error::new(
                io::ErrorKind::InvalidData,
                "file exceeds address space size",
            )
        })?;

        if len == 0 {
            return Ok(Self {
                file,
                mapping: null_mut(),
                view: null_mut(),
                len: 0,
            });
        }

        let mapping =
            unsafe { CreateFileMappingW(file, null_mut(), PAGE_READONLY, 0, 0, null_mut()) };
        if mapping.is_null() {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(file) };
            return Err(err);
        }

        let addr = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        if addr.Value.is_null() {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(mapping);
                CloseHandle(file);
            }
            return Err(err);
        }

        Ok(Self {
            file,
            mapping,
            view: addr.Value as *const u8,
            len,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        if self.len == 0 || self.view.is_null() {
            &[]
        } else {
            unsafe { slice::from_raw_parts(self.view, self.len) }
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        unsafe {
            if !self.view.is_null() {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view as *mut core::ffi::c_void,
                });
                self.view = null_mut();
            }
            if !self.mapping.is_null() {
                CloseHandle(self.mapping);
                self.mapping = null_mut();
            }
            if !self.file.is_null() && self.file != INVALID_HANDLE_VALUE {
                CloseHandle(self.file);
                self.file = null_mut();
            }
        }
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Backing store for the original (read-only) buffer.
pub enum OriginalBuffer {
    Mapped(MappedFile),
    Owned(Vec<u8>),
}

impl OriginalBuffer {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Mapped(m) => m.as_bytes(),
            Self::Owned(v) => v.as_slice(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Original,
    Add,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub source: Source,
    pub start: usize,
    pub len: usize,
}

#[derive(Clone, Debug)]
struct UndoEntry {
    /// Index range inside `pieces` that was replaced.
    piece_range: Range<usize>,
    old_pieces: Vec<Piece>,
    new_pieces: Vec<Piece>,
    old_len: usize,
    new_len: usize,
    edit_byte_offset: usize,
}

/// Lazy byte-offset index of line starts.
///
/// Opening a 100 MB file does zero scanning (`indexed_up_to = 0`, `line_starts = [0]`).
/// Lines are scanned incrementally with `memchr` only as far as callers query, and edits
/// invalidate only the cached suffix at or after the edit byte offset.
struct LineIndex {
    /// Sorted document byte offsets where each line starts (`line_starts[0] == 0`).
    starts: Vec<usize>,
    /// Exclusive document byte offset scanned so far.
    indexed_up_to: usize,
}

impl LineIndex {
    fn new() -> Self {
        Self {
            starts: vec![0],
            indexed_up_to: 0,
        }
    }

    fn invalidate_from(&mut self, byte_offset: usize) {
        if byte_offset >= self.indexed_up_to {
            return;
        }
        // Keep all line starts strictly <= byte_offset so line_starts[0] == 0 remains valid.
        let keep = self.starts.partition_point(|&start| start <= byte_offset);
        let new_len = keep.max(1);
        self.starts.truncate(new_len);
        self.indexed_up_to = self.starts[new_len - 1];
    }
}

/// Memory-mapped Piece Table with append-only add buffer, undo/redo history, and lazy line index.
pub struct PieceTable {
    original: OriginalBuffer,
    add: Vec<u8>,
    pieces: Vec<Piece>,
    total_len: usize,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    line_index: LineIndex,
    revision: u64,
}

impl PieceTable {
    /// Opens a file via `CreateFileMappingW` / `MapViewOfFile` in O(1) time without scanning it.
    pub fn open_file(path: &Path) -> io::Result<Self> {
        let mapped = MappedFile::open(path)?;
        let len = mapped.len();
        let pieces = if len > 0 {
            vec![Piece {
                source: Source::Original,
                start: 0,
                len,
            }]
        } else {
            Vec::new()
        };
        Ok(Self {
            original: OriginalBuffer::Mapped(mapped),
            add: Vec::new(),
            pieces,
            total_len: len,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            line_index: LineIndex::new(),
            revision: 0,
        })
    }

    /// Creates an in-memory piece table (for tests and fallback buffers).
    pub fn from_string(text: impl Into<String>) -> Self {
        let bytes = text.into().into_bytes();
        let len = bytes.len();
        let pieces = if len > 0 {
            vec![Piece {
                source: Source::Original,
                start: 0,
                len,
            }]
        } else {
            Vec::new()
        };
        Self {
            original: OriginalBuffer::Owned(bytes),
            add: Vec::new(),
            pieces,
            total_len: len,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            line_index: LineIndex::new(),
            revision: 0,
        }
    }

    pub fn len_bytes(&self) -> usize {
        self.total_len
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    #[allow(dead_code)]
    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    #[allow(dead_code)]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[allow(dead_code)]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    #[allow(dead_code)]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn buffer(&self, source: Source) -> &[u8] {
        match source {
            Source::Original => self.original.as_bytes(),
            Source::Add => self.add.as_slice(),
        }
    }

    fn piece_bytes(&self, piece: Piece) -> &[u8] {
        let buf = self.buffer(piece.source);
        &buf[piece.start..piece.start + piece.len]
    }

    /// Inserts UTF-8 text at `byte_offset` (clamped to document length).
    /// Returns the byte offset immediately after the inserted text.
    pub fn insert(&mut self, byte_offset: usize, text: &str) -> usize {
        if text.is_empty() {
            return byte_offset.min(self.total_len);
        }
        let pos = byte_offset.min(self.total_len);
        let add_start = self.add.len();
        self.add.extend_from_slice(text.as_bytes());
        let added = Piece {
            source: Source::Add,
            start: add_start,
            len: text.len(),
        };

        let (idx, local) = self.locate_piece(pos);
        let (piece_range, old_pieces, new_pieces) = if self.pieces.is_empty() {
            (0..0, Vec::new(), vec![added])
        } else if local == 0 {
            // Insert directly before `pieces[idx]` (or append when `idx == pieces.len()`).
            // Fast path: coalesce consecutive appends to the end of the add buffer.
            if idx > 0 {
                let prev = self.pieces[idx - 1];
                if prev.source == Source::Add && prev.start + prev.len == add_start {
                    let merged = Piece {
                        source: Source::Add,
                        start: prev.start,
                        len: prev.len + added.len,
                    };
                    (idx - 1..idx, vec![prev], vec![merged])
                } else {
                    (idx..idx, Vec::new(), vec![added])
                }
            } else {
                (0..0, Vec::new(), vec![added])
            }
        } else {
            // Split `pieces[idx]` into `[left, added, right]`.
            let orig = self.pieces[idx];
            let left = Piece {
                source: orig.source,
                start: orig.start,
                len: local,
            };
            let right = Piece {
                source: orig.source,
                start: orig.start + local,
                len: orig.len - local,
            };
            (idx..idx + 1, vec![orig], vec![left, added, right])
        };

        let old_len = self.total_len;
        let new_len = old_len + text.len();
        self.apply_splice(piece_range.clone(), &new_pieces, new_len, pos);
        self.undo_stack.push(UndoEntry {
            piece_range,
            old_pieces,
            new_pieces,
            old_len,
            new_len,
            edit_byte_offset: pos,
        });
        self.redo_stack.clear();
        pos + text.len()
    }

    /// Deletes the byte range `[start, end)` (clamped to document length).
    /// Returns the actual number of bytes deleted.
    pub fn delete(&mut self, start: usize, end: usize) -> usize {
        let s = start.min(self.total_len);
        let e = end.min(self.total_len);
        if s >= e {
            return 0;
        }
        let (start_idx, start_local) = self.locate_piece(s);
        let (end_idx, end_local) = self.locate_piece(e);

        let mut replace_end = end_idx;
        let mut new_pieces = Vec::with_capacity(2);

        if start_idx == end_idx {
            let p = self.pieces[start_idx];
            if start_local > 0 {
                new_pieces.push(Piece {
                    source: p.source,
                    start: p.start,
                    len: start_local,
                });
            }
            if end_local < p.len {
                new_pieces.push(Piece {
                    source: p.source,
                    start: p.start + end_local,
                    len: p.len - end_local,
                });
            }
            replace_end = start_idx + 1;
        } else {
            let first = self.pieces[start_idx];
            if start_local > 0 {
                new_pieces.push(Piece {
                    source: first.source,
                    start: first.start,
                    len: start_local,
                });
            }
            if end_local > 0 && end_idx < self.pieces.len() {
                let last = self.pieces[end_idx];
                if end_local < last.len {
                    new_pieces.push(Piece {
                        source: last.source,
                        start: last.start + end_local,
                        len: last.len - end_local,
                    });
                }
                replace_end = end_idx + 1;
            }
        }

        let piece_range = start_idx..replace_end;
        let old_pieces = self.pieces[piece_range.clone()].to_vec();
        let old_len = self.total_len;
        let deleted = e - s;
        let new_len = old_len - deleted;

        self.apply_splice(piece_range.clone(), &new_pieces, new_len, s);
        self.undo_stack.push(UndoEntry {
            piece_range,
            old_pieces,
            new_pieces,
            old_len,
            new_len,
            edit_byte_offset: s,
        });
        self.redo_stack.clear();
        deleted
    }

    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo_stack.pop() else {
            return false;
        };
        let undo_range = entry.piece_range.start..entry.piece_range.start + entry.new_pieces.len();
        self.apply_splice(
            undo_range,
            &entry.old_pieces,
            entry.old_len,
            entry.edit_byte_offset,
        );
        self.redo_stack.push(entry);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.redo_stack.pop() else {
            return false;
        };
        let redo_range = entry.piece_range.start..entry.piece_range.start + entry.old_pieces.len();
        self.apply_splice(
            redo_range,
            &entry.new_pieces,
            entry.new_len,
            entry.edit_byte_offset,
        );
        self.undo_stack.push(entry);
        true
    }

    fn apply_splice(
        &mut self,
        range: Range<usize>,
        replacement: &[Piece],
        new_len: usize,
        edit_byte_offset: usize,
    ) {
        self.pieces.splice(range, replacement.iter().copied());
        self.total_len = new_len;
        self.line_index.invalidate_from(edit_byte_offset);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Locates `(piece_index, byte_offset_within_piece)` for document byte offset `pos`.
    /// When `pos == total_len`, returns `(pieces.len(), 0)`.
    fn locate_piece(&self, pos: usize) -> (usize, usize) {
        if pos >= self.total_len {
            return (self.pieces.len(), 0);
        }
        let mut cursor = 0usize;
        for (i, p) in self.pieces.iter().enumerate() {
            if pos < cursor + p.len {
                return (i, pos - cursor);
            }
            cursor += p.len;
        }
        (self.pieces.len(), 0)
    }

    /// Reads raw bytes from `[start, end)` into `out`.
    pub fn copy_bytes_range(&self, start: usize, end: usize, out: &mut Vec<u8>) {
        let s = start.min(self.total_len);
        let e = end.min(self.total_len);
        if s >= e {
            return;
        }
        out.reserve(e - s);
        let mut doc_off = 0usize;
        for &p in &self.pieces {
            let p_end = doc_off + p.len;
            if p_end <= s {
                doc_off = p_end;
                continue;
            }
            if doc_off >= e {
                break;
            }
            let copy_start = s.saturating_sub(doc_off);
            let copy_end = (e - doc_off).min(p.len);
            let bytes = self.piece_bytes(p);
            out.extend_from_slice(&bytes[copy_start..copy_end]);
            doc_off = p_end;
        }
    }

    /// Materializes a byte slice as a lossy UTF-8 `String`.
    pub fn slice_string(&self, start: usize, end: usize) -> String {
        let mut buf = Vec::new();
        self.copy_bytes_range(start, end, &mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Materializes the entire document as a `String` (intended for small documents / tests).
    #[allow(dead_code)]
    pub fn to_string_lossy(&self) -> String {
        self.slice_string(0, self.total_len)
    }

    /// Ensures the lazy line index has scanned at least through `target_line` (0-based)
    /// or EOF. Never scans past the next `\n` after `target_line`.
    pub fn ensure_line_indexed(&mut self, target_line: usize) {
        while self.line_index.starts.len() <= target_line
            && self.line_index.indexed_up_to < self.total_len
        {
            if !self.scan_next_line_start() {
                break;
            }
        }
    }

    /// Scans the entire document for line starts (used by `--benchmark` to report honest
    /// total-line-count cost separately from O(1) lazy open).
    pub fn index_all_lines(&mut self) -> usize {
        let mut start = self.line_index.indexed_up_to;
        if start >= self.total_len {
            return self.line_index.starts.len();
        }
        let original = self.original.as_bytes();
        let add = self.add.as_slice();
        let starts = &mut self.line_index.starts;
        let mut doc_off = 0usize;
        for &p in &self.pieces {
            let p_end = doc_off + p.len;
            if p_end <= start {
                doc_off = p_end;
                continue;
            }
            let local_start = start.saturating_sub(doc_off);
            let buf = match p.source {
                Source::Original => original,
                Source::Add => add,
            };
            let slice = &buf[p.start + local_start..p.start + p.len];
            for rel in memchr::memchr_iter(b'\n', slice) {
                let next_start = doc_off + local_start + rel + 1;
                starts.push(next_start);
            }
            doc_off = p_end;
            start = doc_off;
        }
        self.line_index.indexed_up_to = self.total_len;
        starts.len()
    }

    /// Scans forward from `line_index.indexed_up_to` until the next `b'\n'` or EOF.
    fn scan_next_line_start(&mut self) -> bool {
        let start = self.line_index.indexed_up_to;
        if start >= self.total_len {
            return false;
        }
        let mut doc_off = 0usize;
        for &p in &self.pieces {
            let p_end = doc_off + p.len;
            if p_end <= start {
                doc_off = p_end;
                continue;
            }
            let local_start = start.saturating_sub(doc_off);
            let slice = &self.piece_bytes(p)[local_start..];
            if let Some(rel) = memchr::memchr(b'\n', slice) {
                let next_start = doc_off + local_start + rel + 1;
                self.line_index.starts.push(next_start);
                self.line_index.indexed_up_to = next_start;
                return true;
            }
            doc_off = p_end;
        }
        self.line_index.indexed_up_to = self.total_len;
        false
    }

    /// Returns the starting byte offset of 0-based `line`, scanning lazily if needed.
    pub fn line_start_byte(&mut self, line: usize) -> Option<usize> {
        self.ensure_line_indexed(line);
        self.line_index.starts.get(line).copied()
    }

    /// Returns the number of lines currently indexed (always >= 1).
    #[allow(dead_code)]
    pub fn indexed_line_count(&self) -> usize {
        self.line_index.starts.len()
    }

    /// Returns the 0-based line index containing `byte_offset`.
    #[allow(dead_code)]
    pub fn line_at_byte(&mut self, byte_offset: usize) -> usize {
        let clamped = byte_offset.min(self.total_len);
        while self.line_index.indexed_up_to <= clamped
            && self.line_index.indexed_up_to < self.total_len
        {
            if !self.scan_next_line_start() {
                break;
            }
        }
        let idx = self.line_index.starts.partition_point(|&s| s <= clamped);
        idx.saturating_sub(1)
    }

    /// Extracts lines `[first_line, first_line + count)` joined with `\n` (stripping `\r`).
    pub fn viewport_text(&mut self, first_line: usize, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        self.ensure_line_indexed(first_line + count);
        let Some(&start) = self.line_index.starts.get(first_line) else {
            return String::new();
        };
        let next_start = self.line_index.starts.get(first_line + count).copied();
        let end = next_start.unwrap_or(self.total_len);
        let mut raw = Vec::new();
        self.copy_bytes_range(start, end, &mut raw);
        if next_start.is_some() && raw.ends_with(b"\n") {
            raw.pop();
        }
        let s = String::from_utf8_lossy(&raw);
        let mut out = String::with_capacity(s.len());
        for (idx, line) in s.split('\n').enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line.strip_suffix('\r').unwrap_or(line));
        }
        out
    }

    /// Extracts a single line (0-based) without trailing `\r\n` or `\n`.
    #[allow(dead_code)]
    pub fn line_text(&mut self, line: usize) -> Option<String> {
        let start = self.line_start_byte(line)?;
        let end = self.line_start_byte(line + 1).unwrap_or(self.total_len);
        let mut raw = Vec::new();
        self.copy_bytes_range(start, end, &mut raw);
        while raw.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
            raw.pop();
        }
        Some(String::from_utf8_lossy(&raw).into_owned())
    }

    /// Converts a document byte offset to a UTF-16 code unit offset (walking pieces).
    /// Best suited for small/bounded spans or tests; large files should convert relative
    /// to the active viewport base.
    pub fn byte_to_utf16(&self, byte_offset: usize) -> usize {
        let target = byte_offset.min(self.total_len);
        let mut utf16 = 0usize;
        let mut remaining = target;
        for &p in &self.pieces {
            if remaining == 0 {
                break;
            }
            let take = remaining.min(p.len);
            let slice = &self.piece_bytes(p)[..take];
            utf16 += byte_to_utf16_in_bytes(slice);
            remaining -= take;
        }
        utf16
    }

    /// Converts a UTF-16 code unit offset to a document byte offset (walking pieces).
    #[allow(dead_code)]
    pub fn utf16_to_byte(&self, utf16_offset: usize) -> usize {
        let mut byte_off = 0usize;
        let mut remaining = utf16_offset;
        for &p in &self.pieces {
            if remaining == 0 {
                break;
            }
            let bytes = self.piece_bytes(p);
            let (used_bytes, used_u16) = advance_utf16_in_bytes(bytes, remaining);
            byte_off += used_bytes;
            remaining -= used_u16;
            if used_bytes < bytes.len() {
                break;
            }
        }
        byte_off
    }
}

/// Counts UTF-16 code units represented by a UTF-8 byte slice (lossy-safe for invalid bytes).
pub fn byte_to_utf16_in_bytes(bytes: &[u8]) -> usize {
    let mut u16_len = 0usize;
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                u16_len += valid.encode_utf16().count();
                break;
            }
            Err(err) => {
                let valid = &rest[..err.valid_up_to()];
                if let Ok(s) = std::str::from_utf8(valid) {
                    u16_len += s.encode_utf16().count();
                }
                let invalid_len = err.error_len().unwrap_or(rest.len() - err.valid_up_to());
                // U+FFFD replacement char occupies 1 UTF-16 code unit.
                u16_len += 1;
                rest = &rest[err.valid_up_to() + invalid_len..];
            }
        }
    }
    u16_len
}

/// Advances up to `max_utf16` UTF-16 code units through a UTF-8 byte slice.
/// Never splits a UTF-16 surrogate pair across the boundary (stops before the 4-byte char
/// if only 1 UTF-16 code unit remains).
pub fn advance_utf16_in_bytes(bytes: &[u8], max_utf16: usize) -> (usize, usize) {
    let mut byte_off = 0usize;
    let mut u16_off = 0usize;
    let mut rest = bytes;
    while !rest.is_empty() && u16_off < max_utf16 {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                for ch in valid.chars() {
                    let w = ch.len_utf16();
                    if u16_off + w > max_utf16 {
                        return (byte_off, u16_off);
                    }
                    u16_off += w;
                    byte_off += ch.len_utf8();
                }
                break;
            }
            Err(err) => {
                let valid = &rest[..err.valid_up_to()];
                if let Ok(s) = std::str::from_utf8(valid) {
                    for ch in s.chars() {
                        let w = ch.len_utf16();
                        if u16_off + w > max_utf16 {
                            return (byte_off, u16_off);
                        }
                        u16_off += w;
                        byte_off += ch.len_utf8();
                    }
                }
                let invalid_len = err.error_len().unwrap_or(rest.len() - err.valid_up_to());
                if u16_off + 1 > max_utf16 {
                    return (byte_off, u16_off);
                }
                u16_off += 1;
                byte_off += invalid_len;
                rest = &rest[err.valid_up_to() + invalid_len..];
            }
        }
    }
    (byte_off, u16_off)
}

/// Converts a byte offset within a valid UTF-8 `&str` to its UTF-16 code unit offset.
#[allow(dead_code)]
pub fn byte_to_utf16_str(s: &str, byte_off: usize) -> usize {
    let mut clamped = byte_off.min(s.len());
    while clamped > 0 && !s.is_char_boundary(clamped) {
        clamped -= 1;
    }
    s[..clamped].encode_utf16().count()
}

/// Converts a UTF-16 code unit offset within a valid UTF-8 `&str` to its byte offset.
#[allow(dead_code)]
pub fn utf16_to_byte_str(s: &str, utf16_off: usize) -> usize {
    advance_utf16_in_bytes(s.as_bytes(), utf16_off).0
}
