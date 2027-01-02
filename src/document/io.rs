use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_CALL_NOT_IMPLEMENTED, ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION,
        ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, FILETIME, INVALID_HANDLE_VALUE,
    },
    Security::{
        DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl,
        SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERITED, SetFileSecurityW,
        SetSecurityDescriptorControl,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_ENCRYPTED,
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_SYSTEM,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FileBasicInfo, FileDispositionInfo, FindClose, FindFirstStreamW, FindNextStreamW,
        FindStreamInfoStandard, GetFileInformationByHandle, SetFileInformationByHandle,
        WIN32_FIND_STREAM_DATA,
    },
};

use crate::editor::wide;

use super::{
    Encoding, Eol, FileFormat, FollowFrom, Followed, LARGE_FILE_BYTES, LargeFile, Opened,
    PAGE_BYTES, Stamp,
    codec::{
        decode, decode_large_slice, decode_with_nuls, detect_bom, encoding,
        forced_encoding_and_bom, is_single_byte_text, normalize, opened_format,
        sniff_declared_encoding, whole_chars,
    },
    interrupted, invalid,
};

#[derive(Clone, Copy)]
enum EncodingHint {
    Auto,
    Forced(Encoding),
    Preferred(Encoding),
}

pub(super) fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn read_up_to(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut used = 0;
    while used < buf.len() {
        let n = file.read(&mut buf[used..])?;
        if n == 0 {
            break;
        }
        used += n;
    }
    Ok(used)
}

/// Whether the file on disk begins with `bytes`.
fn starts_with(file: &mut File, bytes: &[u8]) -> io::Result<bool> {
    file.seek(SeekFrom::Start(0))?;
    let mut chunk = [0u8; 64 * 1024];
    for expected in bytes.chunks(chunk.len()) {
        let read = &mut chunk[..expected.len()];
        match file.read_exact(read) {
            Ok(()) if read == expected => {}
            Err(err) if err.kind() != io::ErrorKind::UnexpectedEof => return Err(err),
            _ => return Ok(false),
        }
    }
    Ok(true)
}

#[cfg(test)]
pub fn open(path: &Path) -> io::Result<Opened> {
    open_with_encoding(path, None, || false, |_, _| {})
}

/// Opens `path` while preserving a previously chosen disk encoding when the file
/// has no conflicting on-disk BOM.
pub fn open_with_preferred_encoding(
    path: &Path,
    preferred_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    let hint = preferred_encoding.map_or(EncodingHint::Auto, EncodingHint::Preferred);
    match open_as(path, hint, false, &cancelled, &mut on_progress) {
        Err(err)
            if err.kind() == io::ErrorKind::InvalidData
                && preferred_encoding.is_some_and(Encoding::is_utf16) =>
        {
            open_as(path, EncodingHint::Auto, false, cancelled, on_progress)
        }
        other => other,
    }
}

pub fn open_with_encoding(
    path: &Path,
    forced_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    let hint = forced_encoding.map_or(EncodingHint::Auto, EncodingHint::Forced);
    open_as(path, hint, false, cancelled, on_progress)
}

/// Opens a file of any size in the read-only paged form.
pub fn open_paged(
    path: &Path,
    encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    let hint = encoding.map_or(EncodingHint::Auto, EncodingHint::Forced);
    open_as(path, hint, true, cancelled, on_progress)
}

fn open_as(
    path: &Path,
    hint: EncodingHint,
    paged: bool,
    cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(u64, u64),
) -> io::Result<Opened> {
    if cancelled() {
        return Err(interrupted("Open cancelled"));
    }
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        return Err(io::Error::other(
            "Directories cannot be opened as text files",
        ));
    }
    let mut file = File::open(path)?;
    let stamp = Stamp::from_metadata(&file.metadata()?);
    on_progress(0, stamp.len);
    let mut prefix = [0u8; 3];
    let n = read_up_to(&mut file, &mut prefix)?;
    if cancelled() {
        return Err(interrupted("Open cancelled"));
    }
    let (enc, bom, allow_sniff) = match hint {
        EncodingHint::Forced(forced) => {
            let (e, b) = forced_encoding_and_bom(&prefix[..n], forced);
            (e, b, false)
        }
        EncodingHint::Preferred(pref) if !pref.is_utf8() && detect_bom(&prefix[..n]).is_none() => {
            (pref, 0, false)
        }
        EncodingHint::Auto | EncodingHint::Preferred(_) => {
            let (e, b) = encoding(&prefix[..n]);
            (e, b, true)
        }
    };
    if paged || stamp.len > LARGE_FILE_BYTES {
        open_large_file(
            file,
            stamp.len,
            enc,
            bom,
            allow_sniff,
            &cancelled,
            &mut on_progress,
        )
    } else {
        open_small_file(
            path,
            file,
            stamp,
            enc,
            bom,
            allow_sniff,
            &cancelled,
            &mut on_progress,
        )
    }
}

fn open_large_file(
    mut file: File,
    len: u64,
    mut enc: Encoding,
    bom: usize,
    allow_sniff: bool,
    cancelled: &impl Fn() -> bool,
    on_progress: &mut impl FnMut(u64, u64),
) -> io::Result<Opened> {
    let bom = bom.min(len as usize);
    file.seek(SeekFrom::Start(bom as u64))?;
    let mut sample = vec![0; (64 * 1024).min(PAGE_BYTES as usize)];
    let n = read_up_to(&mut file, &mut sample)?;
    if cancelled() {
        return Err(interrupted("Open cancelled"));
    }
    sample.truncate(n);
    if allow_sniff && bom == 0 && enc == Encoding::Utf8 {
        if let Some(declared) = sniff_declared_encoding(&sample) {
            enc = declared;
        }
    }
    // A bounded sample can end inside a multi-byte character.
    let mut decoded = None;
    let mut last_err = None;
    for trim in 0..=4.min(sample.len()) {
        match decode_with_nuls(&sample[..sample.len() - trim], enc) {
            Ok(text) => {
                decoded = Some(text);
                break;
            }
            Err(err) => {
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
    }
    let text = match decoded {
        Some(text) => text,
        // The page shows an unpaired surrogate lossily, so it doesn't matter here either.
        None if enc.is_utf16() => decode_large_slice(&sample[..sample.len() & !1], enc)?.0,
        None => return Err(last_err.unwrap_or_else(|| invalid("File is not supported text"))),
    };
    // Pages can show stray NULs, but BOM-less UTF-16 and binaries are not text.
    let utf16 = enc.is_utf16();
    if text.contains('\0') && (utf16 || !is_single_byte_text(&sample, true)) {
        return Err(invalid("Binary files are not supported"));
    }
    // The sample may have cut a CRLF in half.
    let whole_lines = if bom as u64 + (n as u64) < len {
        text.strip_suffix('\r').unwrap_or(&text)
    } else {
        &text
    };
    on_progress(len, len);
    // A writer may be halfway through a UTF-16 unit.
    let odd = if utf16 {
        len.saturating_sub(bom as u64) % 2
    } else {
        0
    };
    let mut opened = LargeFile {
        file,
        len: len - odd,
        encoding: enc,
        bom: bom as u64,
        format: opened_format(whole_lines, enc, bom),
        tail: Vec::new(),
    };
    opened.remember_tail()?;
    Ok(Opened::Large(opened))
}

#[allow(clippy::too_many_arguments)]
fn open_small_file(
    path: &Path,
    mut file: File,
    stamp: Stamp,
    mut enc: Encoding,
    bom: usize,
    allow_sniff: bool,
    cancelled: &impl Fn() -> bool,
    on_progress: &mut impl FnMut(u64, u64),
) -> io::Result<Opened> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(stamp.len as usize + 1);
    let mut chunk = [0u8; 64 * 1024];
    let limit = stamp.len + 1;
    while (bytes.len() as u64) < limit {
        if cancelled() {
            return Err(interrupted("Open cancelled"));
        }
        let remain = (limit - bytes.len() as u64).min(chunk.len() as u64) as usize;
        let read = file.read(&mut chunk[..remain])?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        on_progress((bytes.len() as u64).min(stamp.len), stamp.len);
    }
    // A log that only grew is opened as it was at first. The tab keeps that stamp, so it counts
    // as changed on disk.
    let changed = bytes.len() as u64 != stamp.len || Stamp::read(path)? != stamp;
    if changed {
        bytes.truncate(stamp.len as usize);
        if bytes.len() as u64 != stamp.len || !starts_with(&mut file, &bytes)? {
            return Err(io::Error::other("File changed while opening it"));
        }
    }
    let mut payload = bytes
        .get(bom..)
        .ok_or_else(|| invalid("Missing text after BOM"))?;
    if allow_sniff && bom == 0 && enc == Encoding::Utf8 {
        if let Some(declared) = sniff_declared_encoding(payload) {
            enc = declared;
        }
    }
    if changed {
        payload = &payload[..whole_chars(payload, enc)];
    }
    let text = decode(payload, enc)?;
    let format = opened_format(&text, enc, bom);
    Ok(Opened::Text {
        text: normalize(text),
        format,
        stamp,
    })
}

/// Looks for text added to the file at `path` since `from`. Blocks on the disk.
pub fn follow(path: &Path, from: &FollowFrom) -> io::Result<Followed> {
    const ROOM: u64 = PAGE_BYTES - 16;
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut now = LargeFile {
        file,
        len,
        encoding: from.encoding,
        bom: from.bom,
        format: from.format,
        tail: Vec::new(),
    };
    let seen = from.len.saturating_sub(from.tail.len() as u64);
    let restarted = len < from.len || now.read_at(seen, from.tail.len())? != from.tail;
    if restarted {
        if !from.to_end {
            return Ok(Followed::Restarted);
        }
        let prefix = now.read_at(0, 3)?;
        let (encoding, bom) = detect_bom(&prefix).unwrap_or(match from.encoding {
            Encoding::Utf8Bom => (Encoding::Utf8, 0),
            encoding => (encoding, 0),
        });
        now.encoding = encoding;
        now.bom = (bom as u64).min(now.len);
        now.format = FileFormat {
            no_bom: bom == 0 && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be),
            ..from.format.with_encoding(encoding)
        };
    }
    now.drop_partial_char()?;
    let at_end = from.end >= from.len;
    if !restarted && now.len <= from.len && (at_end || !from.to_end) {
        return Ok(Followed::Unchanged);
    }
    now.remember_tail()?;
    let start = if from.to_end {
        if !restarted && now.len.saturating_sub(from.start) <= ROOM {
            Some(from.start)
        } else if now.len.saturating_sub(now.bom) <= ROOM {
            Some(now.bom)
        } else {
            // Room for more text, so that the page does not change with every new line.
            Some(now.line_start_after(now.len.saturating_sub(PAGE_BYTES / 2))?)
        }
    } else {
        at_end.then_some(from.start)
    };
    let page = start.map(|start| now.page(start)).transpose()?;
    Ok(Followed::Grown {
        file: now,
        page,
        restarted,
    })
}

pub fn save(
    path: &Path,
    text: &str,
    format: FileFormat,
    expected: Option<&Stamp>,
) -> io::Result<Stamp> {
    let resolved;
    let path = if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink()) {
        resolved = fs::canonicalize(path)?;
        resolved.as_path()
    } else {
        path
    };
    let mut tmp = tempfile::NamedTempFile::new_in(parent_dir(path))?;
    let normalized = if text.contains('\r') {
        std::borrow::Cow::Owned(normalize(text.to_owned()))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let contents = match format.eol {
        Eol::Lf => normalized,
        Eol::CrLf => std::borrow::Cow::Owned(normalized.replace('\n', "\r\n")),
        Eol::Cr => std::borrow::Cow::Owned(normalized.replace('\n', "\r")),
    };
    match format.encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            let bom = format.encoding.bom_bytes();
            if !bom.is_empty() {
                tmp.write_all(bom)?;
            }
            tmp.write_all(contents.as_bytes())?;
        }
        Encoding::Latin1 | Encoding::Windows1252 => {
            let bytes: Vec<u8> = contents
                .chars()
                .map(|c| format.encoding.encode_single_byte(c).unwrap_or(b'?'))
                .collect();
            tmp.write_all(&bytes)?;
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if !format.no_bom {
                tmp.write_all(format.encoding.bom_bytes())?;
            }
            let mut writer = BufWriter::new(&mut tmp);
            for word in contents.encode_utf16() {
                writer.write_all(&format.encoding.encode_u16(word))?;
            }
            writer.flush()?;
        }
    }
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    let mut discard = DeleteOnDrop::new(tmp.path());
    // Carried over before the check below, so nothing slow sits between the check and the rename.
    let old = file_info(path).ok();
    let in_place = match &old {
        Some(old) => old.nNumberOfLinks > 1 || carry_metadata(path, old, &tmp).is_err(),
        None => false,
    };
    let saved = match expected.map(|expected| (expected, Stamp::read(path))) {
        // Deleted since it was opened: recreate it, but never over a newcomer.
        Some((_, Err(err))) if err.kind() == io::ErrorKind::NotFound => {
            tmp.persist_noclobber(path).map_err(|e| {
                if e.error.kind() == io::ErrorKind::AlreadyExists {
                    changed_on_disk()
                } else {
                    e.error
                }
            })?
        }
        Some((expected, disk)) if disk.as_ref().ok() != Some(expected) => {
            return Err(changed_on_disk());
        }
        _ if in_place => return write_in_place(path, tmp.as_file_mut(), expected),
        _ => tmp.persist(path).map_err(|e| e.error)?,
    };
    discard.file = None;
    if let Some(old) = &old {
        // The new text is already in place, so failing here must not fail the save.
        let info = FILE_BASIC_INFO {
            CreationTime: filetime(old.ftCreationTime),
            FileAttributes: FILE_ATTRIBUTE_ARCHIVE
                | old.dwFileAttributes
                    & (FILE_ATTRIBUTE_HIDDEN
                        | FILE_ATTRIBUTE_SYSTEM
                        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED),
            ..Default::default()
        };
        unsafe {
            SetFileInformationByHandle(
                saved.as_raw_handle(),
                FileBasicInfo,
                (&raw const info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
    }
    Ok(Stamp::from_metadata(&saved.metadata()?))
}

/// Deletes the temporary file of a failed save. Its handle is opened while the file still has
/// its own permissions, as those copied from the original may not allow deleting it.
pub(super) struct DeleteOnDrop {
    pub(super) file: Option<File>,
    path: PathBuf,
}

impl DeleteOnDrop {
    pub(super) fn new(path: &Path) -> Self {
        Self {
            file: File::options().access_mode(DELETE).open(path).ok(),
            path: path.to_owned(),
        }
    }
}

impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        let Some(file) = &self.file else {
            return;
        };
        // The handle follows a rename. If one took effect but was reported as failed, this file is
        // now the user's document and its temporary name is gone.
        if fs::symlink_metadata(&self.path).is_ok() {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
        }
    }
}

fn changed_on_disk() -> io::Error {
    io::Error::other("File has changed on disk")
}

fn filetime(time: FILETIME) -> i64 {
    (i64::from(time.dwHighDateTime) << 32) | i64::from(time.dwLowDateTime)
}

fn file_info(path: &Path) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    match unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(info),
    }
}

/// Copies what a rename over `path` would lose: named streams and permissions. Fails if
/// something exists but cannot be copied, never because the file system has no such thing.
///
/// ReplaceFileW would do this too, but it renames twice, so a crash in between leaves nothing
/// under the original name.
fn carry_metadata(
    path: &Path,
    old: &BY_HANDLE_FILE_INFORMATION,
    tmp: &tempfile::NamedTempFile,
) -> io::Result<()> {
    if old.dwFileAttributes & FILE_ATTRIBUTE_ENCRYPTED != 0
        && file_info(tmp.path())?.dwFileAttributes & FILE_ATTRIBUTE_ENCRYPTED == 0
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    for name in named_streams(path)? {
        let on = |base: &Path| {
            let mut stream = base.as_os_str().to_owned();
            stream.push(&name);
            PathBuf::from(stream)
        };
        let mut copy = File::create(on(tmp.path()))?;
        io::copy(&mut File::open(on(path))?, &mut copy)?;
        copy.sync_all()?;
    }
    if let Some(mut dacl) = read_dacl(path)? {
        if read_dacl(tmp.path())?.as_ref() != Some(&dacl) {
            write_dacl(tmp.path(), &mut dacl)?;
        }
    }
    Ok(())
}

fn is_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error().map(|code| code as u32),
        Some(
            ERROR_INVALID_FUNCTION
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_PARAMETER
                | ERROR_CALL_NOT_IMPLEMENTED
        )
    )
}

/// The alternate data streams of `path`, as `:name:$DATA`.
pub(super) fn named_streams(path: &Path) -> io::Result<Vec<OsString>> {
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let find = unsafe {
        FindFirstStreamW(
            wide(path).as_ptr(),
            FindStreamInfoStandard,
            (&raw mut data).cast(),
            0,
        )
    };
    let mut names = Vec::new();
    let mut more = find != INVALID_HANDLE_VALUE;
    while more {
        let len = data.cStreamName.iter().position(|&unit| unit == 0);
        let name = OsString::from_wide(&data.cStreamName[..len.unwrap_or(data.cStreamName.len())]);
        if name != "::$DATA" {
            names.push(name);
        }
        more = unsafe { FindNextStreamW(find, (&raw mut data).cast()) } != 0;
    }
    let err = io::Error::last_os_error();
    if find != INVALID_HANDLE_VALUE {
        unsafe { FindClose(find) };
    }
    if err.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) || is_unsupported(&err) {
        Ok(names)
    } else {
        Err(err)
    }
}

/// A security descriptor holding only the permissions of `path`, or `None` where the file
/// system has none.
pub(super) fn read_dacl(path: &Path) -> io::Result<Option<Vec<u64>>> {
    let name = wide(path);
    let mut dacl: Vec<u64> = Vec::new();
    loop {
        let mut needed = 0;
        let size = (dacl.len() * size_of::<u64>()) as u32;
        if unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                dacl.as_mut_ptr().cast(),
                size,
                &mut needed,
            )
        } != 0
        {
            return Ok(Some(dacl));
        }
        let err = io::Error::last_os_error();
        if needed > size {
            dacl = vec![0; (needed as usize).div_ceil(size_of::<u64>())];
        } else if is_unsupported(&err) {
            return Ok(None);
        } else {
            return Err(err);
        }
    }
}

pub(super) fn write_dacl(path: &Path, dacl: &mut [u64]) -> io::Result<()> {
    let descriptor = dacl.as_mut_ptr().cast();
    let (mut control, mut revision) = (0, 0);
    unsafe {
        GetSecurityDescriptorControl(descriptor, &mut control, &mut revision);
        if control & SE_DACL_AUTO_INHERITED != 0 {
            // Without this request the file would stop following its folder's permissions.
            SetSecurityDescriptorControl(
                descriptor,
                SE_DACL_AUTO_INHERIT_REQ,
                SE_DACL_AUTO_INHERIT_REQ,
            );
        }
        if SetFileSecurityW(wide(path).as_ptr(), DACL_SECURITY_INFORMATION, descriptor) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Rewrites `path` itself, for files a rename would detach from their other hard links or
/// strip of metadata. A crash can leave the file half written, so until it is complete both
/// the new text (the caller's temporary file) and the old (a `.bak`) stay on disk beside it.
pub(super) fn write_in_place(
    path: &Path,
    new: &mut (impl Read + Seek),
    expected: Option<&Stamp>,
) -> io::Result<Stamp> {
    let mut file = File::options()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let old = Stamp::from_metadata(&file.metadata()?);
    if expected.is_some_and(|expected| *expected != old) {
        return Err(changed_on_disk());
    }
    let mut prefix = path.file_name().unwrap_or_default().to_owned();
    prefix.push(".");
    let mut backup = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".bak")
        .tempfile_in(parent_dir(path))?;
    io::copy(&mut file, &mut backup)?;
    backup.as_file().sync_all()?;
    let len = new.seek(SeekFrom::End(0))?;
    let mut overwrite = |source: &mut dyn ReadSeek, len: u64, old_len: u64| {
        if len > old_len {
            // Claims the space first, so a full disk is noticed before any text is lost.
            file.set_len(len)?;
        }
        source.rewind()?;
        file.rewind()?;
        io::copy(source, &mut file)?;
        file.set_len(len)?;
        file.sync_all()
    };
    if let Err(err) = overwrite(new, len, old.len) {
        if overwrite(backup.as_file_mut(), old.len, old.len).is_err() {
            // The only copy of the old text, so it stays even if `keep` fails.
            backup.disable_cleanup(true);
            let kept = backup.path().to_owned();
            let _ = backup.keep();
            return Err(io::Error::other(format!(
                "{err}\n\nThe previous contents are in {}",
                kept.display()
            )));
        } else if let Some(modified) = old.modified {
            // The text is what it was, so the tab must not see a changed file.
            let _ = file.set_modified(modified);
        }
        return Err(err);
    }
    Ok(Stamp::from_metadata(&file.metadata()?))
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}
