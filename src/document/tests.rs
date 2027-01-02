use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::codec::{
    decode_large_slice, detect_eol, encode_windows1252_char, is_altered_on_load, normalize,
    opened_format, whole_chars,
};
use super::io::{DeleteOnDrop, read_dacl, write_in_place};
use super::large::{NormToRawMapper, next_norm_step};
use super::*;
#[test]
fn encoding_and_newlines_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    fs::write(&path, [0xff, 0xfe, b'a', 0, 13, 0, 10, 0, b'b', 0]).unwrap();
    let Opened::Text {
        text,
        format,
        stamp,
    } = open(&path).unwrap()
    else {
        panic!()
    };
    assert_eq!(text, "a\nb");
    assert_eq!(format.label(), "UTF-16 LE");
    assert_eq!(format.eol_label(), "CRLF");
    save(&path, &text, format, Some(&stamp)).unwrap();
    assert_eq!(
        fs::read(path).unwrap(),
        [0xff, 0xfe, b'a', 0, 13, 0, 10, 0, b'b', 0]
    );
}
#[test]
fn bl058_save_keeps_streams_attributes_creation_time_and_permissions() {
    use std::os::windows::fs::{FileTimesExt, MetadataExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    fs::write(&path, "old").unwrap();
    let stream = |name: &str| PathBuf::from(format!("{}:{name}", path.display()));
    fs::write(stream("Zone.Identifier"), "[ZoneTransfer]\r\nZoneId=3").unwrap();
    fs::write(stream("big"), vec![7; 200_000]).unwrap();
    let created = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_created(created))
        .unwrap();
    let run = |program: &str, args: &[&str]| {
        let ok = std::process::Command::new(program)
            .args(args)
            .arg(&path)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "{program}");
    };
    run("attrib", &["+h", "+s"]);

    // First with inherited permissions plus one of its own, then cut off from the folder.
    for extra in [["/deny", "*S-1-5-32-546:(W)"], ["/inheritance:d", "/q"]] {
        let status = std::process::Command::new("icacls")
            .arg(&path)
            .args(extra)
            .output()
            .unwrap()
            .status;
        assert!(status.success());
        let before = read_dacl(&path).unwrap().unwrap();
        let stamp = Stamp::read(&path).unwrap();
        let saved = save(&path, "new text", FileFormat::default(), Some(&stamp)).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new text");
        assert_eq!(saved, Stamp::read(&path).unwrap());
        assert_eq!(
            fs::read(stream("Zone.Identifier")).unwrap(),
            b"[ZoneTransfer]\r\nZoneId=3"
        );
        assert_eq!(fs::read(stream("big")).unwrap(), vec![7; 200_000]);
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.created().unwrap(), created);
        assert_eq!(metadata.file_attributes() & 0x6, 0x6, "hidden and system");
        assert_eq!(read_dacl(&path).unwrap().unwrap(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn bl058_save_writes_through_hard_links() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    let link = dir.path().join("link.txt");
    fs::write(&path, "old").unwrap();
    fs::hard_link(&path, &link).unwrap();
    for text in ["longer than before", "short"] {
        let stamp = Stamp::read(&path).unwrap();
        let saved = save(&path, text, FileFormat::default(), Some(&stamp)).unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), text);
        assert_eq!(saved, Stamp::read(&path).unwrap());
    }
    // The accepted disk state still decides, and nothing is left behind.
    let stale = Stamp::read(&path).unwrap();
    fs::write(&link, "changed elsewhere").unwrap();
    assert!(save(&path, "ours", FileFormat::default(), Some(&stale)).is_err());
    assert!(write_in_place(&path, &mut io::Cursor::new(b"ours"), Some(&stale)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "changed elsewhere");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn bl058_failed_in_place_write_restores_the_old_text() {
    struct Failing(u64);
    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 >= 100_000 {
                return Err(io::Error::other("disk error"));
            }
            self.0 += buf.len() as u64;
            buf.fill(b'n');
            Ok(buf.len())
        }
    }
    impl Seek for Failing {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Ok(300_000)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    let old: Vec<u8> = (0..200_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    fs::write(&path, &old).unwrap();
    let stamp = Stamp::read(&path).unwrap();
    let err = write_in_place(&path, &mut Failing(0), Some(&stamp)).unwrap_err();
    assert_eq!(Stamp::read(&path).unwrap(), stamp);
    assert_eq!(err.to_string(), "disk error");
    assert_eq!(fs::read(&path).unwrap(), old);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn bl058_failed_save_leaves_the_file_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    fs::write(&path, "old").unwrap();
    let stamp = Stamp::read(&path).unwrap();
    for hard_linked in [false, true] {
        if hard_linked {
            fs::hard_link(&path, dir.path().join("link.txt")).unwrap();
        }
        let files = fs::read_dir(dir.path()).unwrap().count();
        let reader = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        assert!(save(&path, "new", FileFormat::default(), Some(&stamp)).is_err());
        drop(reader);
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();
        assert!(save(&path, "new", FileFormat::default(), Some(&stamp)).is_err());
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), files);
    }
}
#[test]
fn bl078_only_characters_richedit_changes_are_detected() {
    let altered = |c: u32| matches!(c, 0x07 | 0x2028 | 0x2029 | 0xfdd0..=0xfdef | 0xfff9..=0xffff);
    for c in (0..0x1_1000).filter_map(char::from_u32) {
        assert_eq!(
            is_altered_on_load(&format!("a{c}b")),
            altered(c as u32),
            "{:x}",
            c as u32
        );
    }
}

#[test]
fn bl060_mixed_line_endings_are_detected_and_the_most_common_wins() {
    for (text, expected) in [
        ("", (Eol::Lf, false)),
        ("a", (Eol::Lf, false)),
        ("a\nb\n", (Eol::Lf, false)),
        ("a\r\nb\r\n", (Eol::CrLf, false)),
        ("a\rb\r", (Eol::Cr, false)),
        ("a\nb\r\nc\r\n", (Eol::CrLf, true)),
        ("a\r\nb\nc\n", (Eol::Lf, true)),
        ("a\r\nb\nc", (Eol::CrLf, true)),
        ("a\nb\r\nc\r", (Eol::Lf, true)),
        ("a\n\r", (Eol::Lf, true)),
        ("a\r\r\nb\r\n", (Eol::CrLf, true)),
    ] {
        assert_eq!(detect_eol(text), expected, "{text:?}");
    }
    let format = opened_format("a\nb\r\nc\r\n", Encoding::Utf8, 0);
    assert_eq!(format.eol_label(), "CRLF (mixed)");
    assert_eq!(format.saved().eol_label(), "CRLF");
    assert_eq!(format.with_eol(Eol::Lf).eol_label(), "LF");
}

#[test]
fn bl060_utf16_without_a_bom_is_saved_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    let bytes = [b'a', 0, 13, 0, 10, 0, b'b', 0];
    fs::write(&path, bytes).unwrap();
    let open = || {
        let Opened::Text { text, format, .. } =
            open_with_preferred_encoding(&path, Some(Encoding::Utf16Le), || false, |_, _| {})
                .unwrap()
        else {
            panic!()
        };
        (text, format)
    };
    let (text, format) = open();
    save(&path, &text, format, None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    save(&path, &text, format.with_encoding(Encoding::Utf16Be), None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0, b'a', 0, 13, 0, 10, 0, b'b']);
    // A format kept through UTF-8 is an ordinary UTF-16 file again.
    let format = format.with_encoding(Encoding::Utf8).saved();
    save(&path, "a", format.with_encoding(Encoding::Utf16Le), None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe, b'a', 0]);
    assert!(!open().1.no_bom);
}

#[test]
fn bl060_format_from_an_older_session_still_loads() {
    let format: FileFormat =
        serde_json::from_str(r#"{"encoding":"utf16le","eol":"crlf"}"#).unwrap();
    assert_eq!(format, FileFormat::new(Encoding::Utf16Le, Eol::CrLf));
}

fn icacls(path: &Path, args: &[&str]) {
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "icacls {args:?}: {output:?}");
}

#[test]
fn bl058_discarding_the_temporary_file_spares_a_renamed_document() {
    let dir = tempfile::tempdir().unwrap();
    let [tmp, doc] = ["t.tmp", "doc.txt"].map(|name| dir.path().join(name));
    fs::write(&tmp, "new text").unwrap();
    let discard = DeleteOnDrop::new(&tmp);
    assert!(discard.file.is_some());
    fs::rename(&tmp, &doc).unwrap();
    drop(discard);
    assert_eq!(fs::read_to_string(&doc).unwrap(), "new text");

    fs::write(&tmp, "unused").unwrap();
    drop(DeleteOnDrop::new(&tmp));
    assert!(!tmp.exists());
}

#[test]
fn bl058_failed_save_leaves_no_temporary_file_when_deleting_is_not_allowed() {
    struct ResetAcl(PathBuf);
    impl Drop for ResetAcl {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls")
                .arg(&self.0)
                .args(["/reset", "/T", "/C", "/Q"])
                .output();
        }
    }
    let user = std::env::var("USERNAME").unwrap();
    for file_rights in ["(RX)", "(RX,W)"] {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let [path, other] = ["x.txt", "other.txt"].map(|name| folder.join(name));
        let _reset = ResetAcl(folder.clone());
        for file in [&path, &other] {
            fs::write(file, "old").unwrap();
            icacls(
                file,
                &[
                    "/inheritance:r",
                    "/grant:r",
                    &format!("{user}:{file_rights}"),
                ],
            );
        }
        icacls(
            &folder,
            &[
                "/inheritance:r",
                "/grant:r",
                &format!("{user}:(RX,WD,AD,WEA,WA)"),
                "*S-1-3-0:(OI)(CI)(IO)F",
            ],
        );
        // An administrator with the restore privilege, as on GitHub's runners, may replace the
        // file whatever its permissions say. Then saving is right to succeed.
        let new = folder.join("new.tmp");
        fs::write(&new, "new").unwrap();
        if fs::rename(&new, &other).is_ok() {
            eprintln!("skipped: this account can replace a file it may not delete");
            return;
        }
        fs::remove_file(&new).unwrap();
        let stamp = Stamp::read(&path).unwrap();
        let stale = Stamp::MISSING;
        for expected in [&stamp, &stale] {
            assert!(save(&path, "new", FileFormat::default(), Some(expected)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "old");
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 2, "{file_rights}");
        }
    }
}

#[test]
fn bl058_backup_is_kept_and_named_when_nothing_else_worked() {
    use windows_sys::Win32::Storage::FileSystem::LockFile;
    /// Locks the target against every write, and the backup against `keep`.
    struct Sabotage {
        path: PathBuf,
        lock: Option<File>,
    }
    impl Read for Sabotage {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let lock = File::open(&self.path)?;
            assert_ne!(
                unsafe { LockFile(lock.as_raw_handle(), 0, 0, u32::MAX, 0) },
                0
            );
            self.lock = Some(lock);
            let backup = backup_in(self.path.parent().unwrap()).unwrap();
            icacls(&backup, &["/deny", "*S-1-1-0:(WA)"]);
            buf[..3].copy_from_slice(b"new");
            Ok(3)
        }
    }
    impl Seek for Sabotage {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Ok(3)
        }
    }
    fn backup_in(dir: &Path) -> Option<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "bak"))
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    fs::write(&path, "old").unwrap();
    let mut new = Sabotage {
        path: path.clone(),
        lock: None,
    };
    let err = write_in_place(&path, &mut new, None).unwrap_err();
    let backup = backup_in(dir.path()).expect("backup kept");
    assert_eq!(fs::read_to_string(&backup).unwrap(), "old");
    assert!(err.to_string().contains(&backup.display().to_string()));
}

#[test]
fn bl060_paged_search_does_not_split_crlf_at_a_chunk_edge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    const MIB: usize = 1024 * 1024;
    let options = crate::search::SearchOptions {
        match_case: true,
        regex: false,
        whole_word: false,
    };
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let unit = if encoding == Encoding::Utf8 { 1 } else { 2 };
        let put = |bytes: &mut Vec<u8>, at: usize, text: &str| {
            for (i, b) in text.bytes().enumerate() {
                let low = if encoding == Encoding::Utf16Be { 1 } else { 0 };
                bytes[at + i * unit + low] = b;
            }
        };
        let mut bytes = Vec::new();
        for _ in 0..(LARGE_FILE_BYTES as usize + MIB) / unit {
            let word = u16::from(b'a');
            match encoding {
                Encoding::Utf8 => bytes.push(b'a'),
                Encoding::Utf16Le => bytes.extend(word.to_le_bytes()),
                _ => bytes.extend(word.to_be_bytes()),
            }
        }
        // Mixed from the start, a CRLF across a chunk edge, and a lone CR at the very end.
        put(&mut bytes, 0, "\r\n\r");
        let edge = 2 * MIB - unit;
        put(&mut bytes, edge, "\r\n");
        put(&mut bytes, 4 * MIB - unit, "\r");
        let last = bytes.len() - unit;
        put(&mut bytes, last, "\r");
        fs::write(&path, &bytes).unwrap();
        let Opened::Large(mut file) =
            open_with_encoding(&path, Some(encoding), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert!(file.format().mixed_eol());
        let all = file
            .find_all_with_progress("\n", options, 10, || false, |_, _| {})
            .unwrap();
        let offsets: Vec<_> = all.matches.iter().map(|m| m.offset as usize).collect();
        let expected = [0, 2 * unit, edge, 4 * MIB - unit, last];
        assert_eq!(offsets, expected, "{encoding:?}");
        let found = file
            .find_with_progress("a\n", 4 * unit as u64, options, || false, |_, _| {})
            .unwrap();
        assert_eq!(
            found,
            Some(((edge - unit) as u64, 3 * unit)),
            "{encoding:?}"
        );
    }
}

#[test]
fn bl060_sample_ending_inside_a_crlf_is_not_mixed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    let mut bytes = b"xx".to_vec();
    bytes.extend(b"abc\r\n".repeat(LARGE_FILE_BYTES as usize / 5 + 1));
    assert_eq!(&bytes[64 * 1024 - 1..64 * 1024 + 1], b"\r\n");
    fs::write(&path, bytes).unwrap();
    let Opened::Large(file) = open(&path).unwrap() else {
        panic!()
    };
    assert_eq!(file.format().eol_label(), "CRLF");
}

#[test]
fn changed_file_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    fs::write(&path, "old").unwrap();
    let Opened::Text { stamp, .. } = open(&path).unwrap() else {
        panic!()
    };
    fs::write(&path, "new contents").unwrap();
    assert!(save(&path, "ours", FileFormat::default(), Some(&stamp)).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "new contents");
}
#[test]
fn large_page_and_search_cross_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    let mut bytes = vec![b'a'; LARGE_FILE_BYTES as usize + 1];
    let at = PAGE_BYTES as usize - 2;
    bytes[at..at + 4].copy_from_slice("😀".as_bytes());
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let first = file.page(0).unwrap();
    let second = file.page(first.end).unwrap();
    assert_eq!(first.end, at as u64);
    assert_eq!(second.start, first.end);
    assert!(second.text.starts_with('😀'));
    assert_eq!(file.find("a😀a", 0, || false).unwrap(), Some(at as u64 - 1));
}
#[test]
fn rejects_binary_and_invalid_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    for bytes in [&b"a\0b"[..], &b"\xff"[..]] {
        fs::write(&path, bytes).unwrap();
        assert!(open(&path).is_err());
    }
}
#[test]
fn utf16_pages_preserve_surrogates_and_crlf() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    let mut bytes = vec![0xff, 0xfe];
    for _ in 0..(PAGE_BYTES / 2 - 1) {
        bytes.extend_from_slice(&[b'a', 0]);
    }
    for word in "😀\r\nnext".encode_utf16() {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.resize(LARGE_FILE_BYTES as usize + 2, 0);
    // Fill the tail with valid UTF-16 text rather than NUL characters.
    let tail = 2 + PAGE_BYTES as usize - 2 + "😀\r\nnext".encode_utf16().count() * 2;
    for pair in bytes[tail..].chunks_exact_mut(2) {
        pair.copy_from_slice(&[b'a', 0]);
    }
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let first = file.page(0).unwrap();
    let second = file.page(first.end).unwrap();
    assert_eq!(first.end, PAGE_BYTES);
    assert!(second.text.starts_with("😀\nnext"));
    assert_eq!(
        file.find("😀\r\nnext", 0, || false).unwrap(),
        Some(first.end)
    );
}
#[test]
fn large_find_all_supports_case_insensitive_search_and_snippets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.xml");
    let mut bytes = vec![b' '; LARGE_FILE_BYTES as usize + 64];
    bytes[100..118].copy_from_slice(b"<item>Alpha</item>");
    let mid = 2 * 1024 * 1024;
    bytes[mid..mid + 18].copy_from_slice(b"<item>ALPHA</item>");
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let insensitive = file
        .find_all_with_progress(
            "alpha",
            crate::search::SearchOptions {
                match_case: false,
                regex: false,
                whole_word: false,
            },
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(insensitive.total, 2);
    assert_eq!(insensitive.matches.len(), 2);
    assert_eq!(insensitive.matches[0].offset, 106);
    assert_eq!(insensitive.matches[1].offset, mid as u64 + 6);
    assert!(insensitive.matches[0].snippet.contains("Alpha"));

    let sensitive = file
        .find_all_with_progress(
            "ALPHA",
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(sensitive.total, 1);
    assert_eq!(sensitive.matches[0].offset, mid as u64 + 6);

    let regex_all = file
        .find_all_with_progress(
            r"<item>alpha</item>",
            crate::search::SearchOptions {
                match_case: false,
                regex: true,
                whole_word: false,
            },
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(regex_all.total, 2);
    assert_eq!(regex_all.matches[0].offset, 100);
    assert_eq!(regex_all.matches[1].offset, mid as u64);
}

#[test]
fn large_file_supports_multiline_block_and_regex_across_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blocks.json");
    let mut bytes = vec![b' '; LARGE_FILE_BYTES as usize + 128];
    // Put CRLF early so file EOL is detected as CRLF.
    bytes[0..2].copy_from_slice(b"\r\n");
    let block_crlf = b"  }\r\n]\r\n\r\n[\r\n  {";
    // Place a block right across the 1 MiB chunk boundary!
    let cross = 1024 * 1024 - 6;
    bytes[cross..cross + block_crlf.len()].copy_from_slice(block_crlf);
    fs::write(&path, bytes).unwrap();

    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let block_lf = "  }\n]\n\n[\n  {";
    let lit = file
        .find_with_progress(
            block_lf,
            0,
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(lit, Some((cross as u64, block_crlf.len())));

    let re = file
        .find_with_progress(
            r"\}\n\]\n\n\[\n\s+\{",
            0,
            crate::search::SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(re, Some(((cross + 2) as u64, block_crlf.len() - 2)));
}

#[test]
fn aud015_latin1_and_win1252_paging_makes_strict_forward_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("latin1.txt");
    let len = LARGE_FILE_BYTES as usize + 1;
    let mut bytes = vec![0xa3; len];
    // Mix CRLF right across the first PAGE_BYTES boundary.
    bytes[PAGE_BYTES as usize - 1] = b'\r';
    bytes[PAGE_BYTES as usize] = b'\n';
    fs::write(&path, &bytes).unwrap();

    let Opened::Large(mut file) =
        open_with_encoding(&path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(file.format().encoding(), Encoding::Latin1);

    let first = file.page(0).unwrap();
    assert_eq!(first.start, 0);
    assert_eq!(first.end, PAGE_BYTES - 1);
    assert_eq!(first.text.chars().count(), PAGE_BYTES as usize - 1);
    assert!(first.text.chars().all(|c| c == '£'));

    let second = file.page(first.end).unwrap();
    assert_eq!(second.start, first.end);
    assert!(second.end > second.start);
    assert!(second.text.starts_with("\n£"));

    // Jumping inside a high-byte run starts at the exact requested offset without backtracking.
    let jumped = file.page(12_345).unwrap();
    assert_eq!(jumped.start, 12_345);
    assert_eq!(jumped.end, 12_345 + PAGE_BYTES);
    assert!(jumped.text.starts_with("£££"));

    // Walk all pages to EOF verifying strict forward progress and complete coverage.
    let mut cursor = 0u64;
    let mut pages = 0usize;
    while cursor < file.len() {
        let p = file.page(cursor).unwrap();
        assert!(p.end > p.start);
        assert!(!p.text.is_empty());
        cursor = p.end;
        pages += 1;
    }
    assert_eq!(cursor, file.len());
    assert!(pages >= 33);

    // Windows-1252 forced open & paging over 0x80..=0x9F bytes.
    let cp_path = dir.path().join("cp1252.txt");
    let mut cp_bytes = vec![0x80; len];
    cp_bytes[1] = 0x93;
    cp_bytes[2] = 0x94;
    fs::write(&cp_path, cp_bytes).unwrap();
    let Opened::Large(mut cp_file) =
        open_with_encoding(&cp_path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(cp_file.format().encoding(), Encoding::Windows1252);
    let cp_page = cp_file.page(0).unwrap();
    assert_eq!(cp_page.end, PAGE_BYTES);
    assert!(cp_page.text.starts_with("€\u{201C}\u{201D}€"));
}

#[test]
fn aud015_truncated_large_file_errors_instead_of_zero_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trunc.txt");
    fs::write(&path, vec![0xa3; LARGE_FILE_BYTES as usize + 1]).unwrap();
    let Opened::Large(mut file) =
        open_with_encoding(&path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    fs::write(&path, b"tiny").unwrap();
    let err = file
        .page(PAGE_BYTES)
        .err()
        .expect("must error on truncation");
    assert!(err.to_string().contains("truncated"));
}

#[test]
fn aud013_map_raw_range_to_utf16_handles_crlf_utf16_astral_and_single_byte() {
    let dir = tempfile::tempdir().unwrap();

    // 1. CRLF duplicate hits
    let crlf_path = dir.path().join("crlf_jump.txt");
    let mut bytes = Vec::new();
    for _ in 0..100 {
        bytes.extend_from_slice(b"x\r\n");
    }
    let first_hit_raw = bytes.len() as u64;
    bytes.extend_from_slice(b"hit hit\r\n");
    bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&crlf_path, bytes).unwrap();
    let Opened::Large(mut crlf_file) = open(&crlf_path).unwrap() else {
        panic!()
    };
    let page = crlf_file.page(0).unwrap();
    let found = crlf_file.find("hit", 0, || false).unwrap().unwrap();
    assert_eq!(found, first_hit_raw);
    assert_eq!(
        crlf_file
            .map_raw_range_to_utf16(&page, first_hit_raw, 3)
            .unwrap(),
        Some((200, 203))
    );
    assert_eq!(
        crlf_file
            .map_raw_range_to_utf16(&page, first_hit_raw + 4, 3)
            .unwrap(),
        Some((204, 207))
    );
    assert_eq!(
        crlf_file
            .map_raw_range_to_utf16(&page, page.end + 10, 3)
            .unwrap(),
        None
    );

    // 2. UTF-16 LE BOM + astral surrogate + CRLF
    let u16_path = dir.path().join("u16_jump.txt");
    let mut u16_bytes = vec![0xff, 0xfe];
    let prefix = "😀\r\nx ";
    for w in prefix.encode_utf16() {
        u16_bytes.extend_from_slice(&w.to_le_bytes());
    }
    let hit1_raw = u16_bytes.len() as u64;
    for w in "hit hit".encode_utf16() {
        u16_bytes.extend_from_slice(&w.to_le_bytes());
    }
    while u16_bytes.len() <= LARGE_FILE_BYTES as usize + 2 {
        u16_bytes.extend_from_slice(&[b' ', 0]);
    }
    fs::write(&u16_path, u16_bytes).unwrap();
    let Opened::Large(mut u16_file) = open(&u16_path).unwrap() else {
        panic!()
    };
    let u16_page = u16_file.page(0).unwrap();
    // "😀\nx " in UTF-16: 2 (😀) + 1 (\n) + 1 (x) + 1 (' ') = 5 code units.
    assert_eq!(
        u16_file
            .map_raw_range_to_utf16(&u16_page, hit1_raw, 6)
            .unwrap(),
        Some((5, 8))
    );
    assert_eq!(
        u16_file
            .map_raw_range_to_utf16(&u16_page, hit1_raw + 8, 6)
            .unwrap(),
        Some((9, 12))
    );

    // 3. UTF-8 astral + CRLF
    let u8_path = dir.path().join("u8_jump.txt");
    let mut u8_bytes = Vec::new();
    u8_bytes.extend_from_slice("😀\r\nhit".as_bytes());
    u8_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&u8_path, u8_bytes).unwrap();
    let Opened::Large(mut u8_file) = open(&u8_path).unwrap() else {
        panic!()
    };
    let u8_page = u8_file.page(0).unwrap();
    assert_eq!(
        u8_file.map_raw_range_to_utf16(&u8_page, 6, 3).unwrap(),
        Some((3, 6))
    );

    // 4. Latin-1 & Windows-1252 with CRLF
    let cp_path = dir.path().join("cp_jump.txt");
    let mut cp_bytes = vec![0x80, b'\r', b'\n', 0x93, b'h', b'i', b't', 0x94];
    cp_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&cp_path, &cp_bytes).unwrap();
    let Opened::Large(mut cp_file) =
        open_with_encoding(&cp_path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    let cp_page = cp_file.page(0).unwrap();
    assert_eq!(
        cp_file.map_raw_range_to_utf16(&cp_page, 4, 3).unwrap(),
        Some((3, 6))
    );

    let Opened::Large(mut l1_file) =
        open_with_encoding(&cp_path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    let l1_page = l1_file.page(0).unwrap();
    assert_eq!(
        l1_file.map_raw_range_to_utf16(&l1_page, 4, 3).unwrap(),
        Some((3, 6))
    );
}

#[test]
fn aud008_regex_respects_file_boundaries_anchors_and_long_cross_chunk_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("regex_bounds.txt");
    let len = LARGE_FILE_BYTES as usize + 1;
    let mut bytes = vec![b'a'; len];
    // Put Q right at the first 1 MiB chunk edge (1,048,575) and 'x' at actual EOF.
    bytes[1_048_575] = b'Q';
    bytes[len - 1] = b'x';
    fs::write(&path, &bytes).unwrap();

    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let opts = crate::search::SearchOptions {
        match_case: true,
        regex: true,
        whole_word: false,
    };
    // Q\z must NOT match at the internal 1 MiB edge!
    assert_eq!(
        file.find_with_progress(r"Q\z", 0, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    assert_eq!(
        file.find_all_with_progress(r"Q\z", opts, 10, || false, |_, _| {})
            .unwrap()
            .total,
        0
    );
    // x\z MUST match at actual EOF.
    assert_eq!(
        file.find_with_progress(r"x\z", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((len as u64 - 1, 1))
    );

    // \A must only match at file start, never at start > bom or internal chunk boundaries.
    let path2 = dir.path().join("regex_anchors.txt");
    let mut b2 = vec![b'z'; len];
    b2[0..5].copy_from_slice(b"first");
    b2[983_040..983_046].copy_from_slice(b"second"); // at 1 MiB - 64 KiB carry boundary
    b2[1_048_575] = b'\n';
    b2[1_048_576..1_048_582].copy_from_slice(b"lineup");
    b2[2_097_150..2_097_157].copy_from_slice(b"tailend");
    b2[2_097_157] = b'X';
    b2[3_145_720..3_145_726].copy_from_slice(b"endlfX");
    b2[3_145_725] = b'\n';
    // Cross-boundary match longer than 64 KiB carry (80,000 bytes spanning 4 MiB edge)
    let cross_start = 4 * 1024 * 1024 - 40_000;
    let cross_end = 4 * 1024 * 1024 + 40_000;
    b2[cross_start] = b'A';
    for byte in &mut b2[cross_start + 1..cross_end] {
        *byte = b'm';
    }
    b2[cross_end] = b'B';
    fs::write(&path2, &b2).unwrap();

    let Opened::Large(mut f2) = open(&path2).unwrap() else {
        panic!()
    };
    assert_eq!(
        f2.find_with_progress(r"\Afirst", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((0, 5))
    );
    assert_eq!(
        f2.find_with_progress(r"\Asecond", 0, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    assert_eq!(
        f2.find_with_progress(r"\Asecond", 983_040, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    assert_eq!(
        f2.find_with_progress(r"\Alineup", 1_048_576, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    // ^lineup is preceded by \n at 1,048,575 -> matches!
    assert_eq!(
        f2.find_with_progress(r"^lineup", 1_048_576, opts, || false, |_, _| {})
            .unwrap(),
        Some((1_048_576, 6))
    );
    // ^second is preceded by 'z' -> does not match!
    assert_eq!(
        f2.find_with_progress(r"^second", 983_040, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    // tailend$ followed by 'X' at 2 MiB boundary -> does NOT match!
    assert_eq!(
        f2.find_with_progress(r"tailend$", 0, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    // endlf$ followed by '\n' -> matches!
    assert_eq!(
        f2.find_with_progress(r"endlf$", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((3_145_720, 5))
    );
    // Cross-boundary match longer than 64 KiB carry (>80,000 bytes).
    assert_eq!(
        f2.find_with_progress(r"Am+B", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((cross_start as u64, cross_end - cross_start + 1))
    );
    let all_long = f2
        .find_all_with_progress(r"Am+B", opts, 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(all_long.total, 1);
    assert_eq!(all_long.matches[0].offset, cross_start as u64);

    // Empty matches (^ on newlines) do not stall or duplicate across chunks.
    let empty_hits = f2
        .find_all_with_progress(r"^", opts, 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(empty_hits.total, 3);
    assert_eq!(empty_hits.matches[0].offset, 0);
    assert_eq!(empty_hits.matches[1].offset, 1_048_576);
    assert_eq!(empty_hits.matches[2].offset, 3_145_726);
}

#[test]
fn windows1252_encoding_eol_and_unrepresentable_counts() {
    assert_eq!(Encoding::ALL.len(), 6);
    assert_eq!(Eol::ALL.len(), 3);
    let fmt = FileFormat::new(Encoding::Windows1252, Eol::CrLf);
    assert_eq!(fmt.encoding(), Encoding::Windows1252);
    assert_eq!(fmt.eol(), Eol::CrLf);
    assert_eq!(fmt.label(), "Windows-1252");
    assert_eq!(fmt.eol_label(), "CRLF");
    assert_eq!(fmt.with_encoding(Encoding::Latin1).label(), "ISO-8859-1");
    assert_eq!(fmt.with_eol(Eol::Lf).eol_label(), "LF");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("win1252.txt");
    // Test full CP1252 special range plus undefined 0x81,0x8D,0x8F,0x90,0x9D.
    let raw = vec![
        0x80, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8e, 0x91, 0x92,
        0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9e, 0x9f, b'\r', b'\n', 0xa3,
        0xff,
    ];
    fs::write(&path, &raw).unwrap();
    let Opened::Text {
        text,
        format,
        stamp,
    } = open_with_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert_eq!(format.eol(), Eol::CrLf);
    assert_eq!(text, "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ\n£ÿ");
    assert_eq!(count_unrepresentable_chars(&text, Encoding::Windows1252), 0);
    // In ISO-8859-1, €..Ÿ (27 chars) are unrepresentable; £ and ÿ are representable.
    assert_eq!(count_unrepresentable_chars(&text, Encoding::Latin1), 27);
    assert_eq!(count_unrepresentable_chars("€😀", Encoding::Windows1252), 1);
    assert_eq!(count_unrepresentable_chars("€😀", Encoding::Utf8), 0);

    // Save back and verify exact byte round-trip.
    save(&path, &text, format, Some(&stamp)).unwrap();
    assert_eq!(fs::read(&path).unwrap(), raw);

    // Undefined 0x81, 0x8D, 0x8F, 0x90, 0x9D consistently decode to U+FFFD and count as unrepresentable.
    let undef_path = dir.path().join("undef.txt");
    fs::write(&undef_path, [0x81, 0x8d, 0x8f, 0x90, 0x9d]).unwrap();
    let Opened::Text { text: undef, .. } = open_with_encoding(
        &undef_path,
        Some(Encoding::Windows1252),
        || false,
        |_, _| {},
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(undef, "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}");
    assert_eq!(
        count_unrepresentable_chars(&undef, Encoding::Windows1252),
        5
    );

    // Large-file declaration sniffing distinguishes Windows-1252 / CP1252 from ISO-8859-1.
    let big_cp = dir.path().join("big_cp1252.html");
    let mut big_bytes = b"<meta charset=windows-1252>\x80".to_vec();
    big_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&big_cp, big_bytes).unwrap();
    let Opened::Large(mut big_f) = open(&big_cp).unwrap() else {
        panic!()
    };
    assert_eq!(big_f.format().encoding(), Encoding::Windows1252);
    assert!(big_f.page(0).unwrap().text.contains('€'));

    let big_cp2 = dir.path().join("big_cp1252_xml.xml");
    let mut big_bytes2 = b"<?xml version='1.0' encoding='cp1252'?>\x80".to_vec();
    big_bytes2.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&big_cp2, big_bytes2).unwrap();
    let Opened::Large(big_f2) = open(&big_cp2).unwrap() else {
        panic!()
    };
    assert_eq!(big_f2.format().encoding(), Encoding::Windows1252);
}

#[test]
fn text_stats_counts_words_chars_utf16_and_lines() {
    assert_eq!(count_text_stats(""), TextStats::default());
    assert_eq!(
        count_text_stats("   \t\n  "),
        TextStats {
            words: 0,
            chars: 7,
            utf16_units: 7,
            lines: 2,
            non_whitespace_chars: 0,
        }
    );
    assert_eq!(
        count_text_stats("Hello, 😀!\r\nSecond\tline e\u{0301}"),
        TextStats {
            words: 5,
            chars: 25,
            utf16_units: 26,
            lines: 2,
            non_whitespace_chars: 20,
        }
    );
}

#[test]
fn bl002_and_bl004_probe_and_open_legacy_and_bomless_utf16() {
    let dir = tempfile::tempdir().unwrap();

    // BL-002: synthetic Windows-1252 smart punctuation + copyright (no BOM, no NUL)
    let win1252_path = dir.path().join("license.txt");
    let raw = b"Don\x92t copy \x93Lightpad\x94 \xA9 2026\r\n";
    fs::write(&win1252_path, raw).unwrap();
    assert!(open(&win1252_path).is_err());
    assert_eq!(
        probe_open_failure(&win1252_path),
        Some(OpenEncodingHint::LegacySingleByte)
    );
    let Opened::Text { text, format, .. } = open_with_encoding(
        &win1252_path,
        Some(Encoding::Windows1252),
        || false,
        |_, _| {},
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert_eq!(
        text,
        "Don\u{2019}t copy \u{201C}Lightpad\u{201D} \u{00A9} 2026\n"
    );
    let saved_path = dir.path().join("license_saved.txt");
    save(&saved_path, &text, format, None).unwrap();
    assert_eq!(fs::read(&saved_path).unwrap(), raw);

    // Valid UTF-8 opens directly
    let utf8_path = dir.path().join("valid.txt");
    fs::write(&utf8_path, "Hello “world” ©\n").unwrap();
    assert!(open(&utf8_path).is_ok());

    // BL-004: BOM-less UTF-16 LE and UTF-16 BE
    let le_path = dir.path().join("bomless_le.txt");
    fs::write(&le_path, [0x48, 0x00, 0x69, 0x00, 0x21, 0x00]).unwrap();
    assert!(open(&le_path).is_err());
    assert_eq!(
        probe_open_failure(&le_path),
        Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Le
        })
    );
    let Opened::Text { text, format, .. } =
        open_with_encoding(&le_path, Some(Encoding::Utf16Le), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf16Le);
    assert_eq!(text, "Hi!");

    let be_path = dir.path().join("bomless_be.txt");
    fs::write(&be_path, [0x00, 0x48, 0x00, 0x69, 0x00, 0x21]).unwrap();
    assert!(open(&be_path).is_err());
    assert_eq!(
        probe_open_failure(&be_path),
        Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Be
        })
    );
    let Opened::Text { text, format, .. } =
        open_with_encoding(&be_path, Some(Encoding::Utf16Be), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf16Be);
    assert_eq!(text, "Hi!");

    // Odd length, malformed surrogates, and binary with NUL words are rejected
    let odd_path = dir.path().join("odd.bin");
    fs::write(&odd_path, [0x48, 0x00, 0x69]).unwrap();
    assert_eq!(probe_open_failure(&odd_path), None);
    assert!(open_with_encoding(&odd_path, Some(Encoding::Utf16Le), || false, |_, _| {}).is_err());

    let bad_surrogate = dir.path().join("bad_surr.bin");
    fs::write(&bad_surrogate, [0xD8, 0xD8, 0x41, 0x00]).unwrap();
    assert_eq!(probe_open_failure(&bad_surrogate), None);
    assert!(
        open_with_encoding(&bad_surrogate, Some(Encoding::Utf16Le), || false, |_, _| {}).is_err()
    );

    let bin_path = dir.path().join("binary.bin");
    fs::write(&bin_path, [0x7F, b'E', b'L', b'F', 0x00, 0x00, 0x01, 0x02]).unwrap();
    assert_eq!(probe_open_failure(&bin_path), None);
}

fn search_opts(regex: bool, whole_word: bool) -> crate::search::SearchOptions {
    crate::search::SearchOptions {
        match_case: false,
        regex,
        whole_word,
    }
}

fn encode_utf16(text: &str, enc: Encoding) -> Vec<u8> {
    text.encode_utf16()
        .flat_map(|w| {
            if enc == Encoding::Utf16Le {
                w.to_le_bytes()
            } else {
                w.to_be_bytes()
            }
        })
        .collect()
}

/// A paged file with a line break or `Needle` split by each 1 MiB chunk edge, and the
/// exact raw offsets where `Needle` was written.
fn chunk_edge_file(enc: Encoding, dir: &Path) -> (LargeFile, Vec<u64>) {
    let utf16 = matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be);
    let enc_bytes = |text: &str| match enc {
        Encoding::Utf16Le | Encoding::Utf16Be => encode_utf16(text, enc),
        Encoding::Windows1252 => text
            .chars()
            .map(|c| encode_windows1252_char(c).unwrap())
            .collect(),
        _ => text.as_bytes().to_vec(),
    };
    let line = enc_bytes("caf\u{e9} plain filler\r\n");
    let hit = enc_bytes("\r\nNeedle\r\n");
    let skip = if utf16 { 4 } else { 2 };
    let mut bytes = match enc {
        Encoding::Utf16Le => vec![0xff, 0xfe],
        Encoding::Utf16Be => vec![0xfe, 0xff],
        _ => Vec::new(),
    };
    let mut offsets = Vec::new();
    let mib = 1024 * 1024;
    let unit = if utf16 { 2 } else { 1 };
    for chunk in 1..=4usize {
        // Shift the hit by one code unit per chunk so CR, LF and the word all get split.
        let at = chunk * mib + bytes.len().min(2) * usize::from(utf16) - unit * chunk;
        while bytes.len() + line.len() <= at {
            bytes.extend_from_slice(&line);
        }
        while bytes.len() < at {
            bytes.extend_from_slice(&enc_bytes(" "));
        }
        offsets.push((bytes.len() + skip) as u64);
        bytes.extend_from_slice(&hit);
        if chunk == 3 && matches!(enc, Encoding::Utf8) {
            bytes.extend_from_slice(b"\xff\xe2\x82 bad \xf0\x9f\r\n");
        }
    }
    while bytes.len() < 4 * mib + 100_000 {
        bytes.extend_from_slice(&line);
    }
    let path = dir.join("edges.log");
    fs::write(&path, bytes).unwrap();
    let file = LargeFile {
        tail: Vec::new(),
        len: fs::metadata(&path).unwrap().len(),
        file: File::open(&path).unwrap(),
        encoding: enc,
        bom: if utf16 { 2 } else { 0 },
        format: FileFormat::new(enc, Eol::CrLf),
    };
    (file, offsets)
}

#[test]
fn bl053_bl054_paged_search_finds_every_match_in_every_encoding_and_mode() {
    for enc in [
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::Utf8,
        Encoding::Windows1252,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, offsets) = chunk_edge_file(enc, dir.path());
        for (needle, opts) in [
            ("needle", search_opts(false, false)),
            ("needle", search_opts(false, true)),
            ("^needle$", search_opts(true, false)),
        ] {
            let all = file
                .find_all_with_progress(needle, opts, 100, || false, |_, _| {})
                .unwrap();
            let found: Vec<_> = all.matches.iter().map(|m| m.offset).collect();
            assert_eq!(found, offsets, "{enc:?} {needle}");
            assert_eq!(all.total, offsets.len());

            let mut from = 0;
            for &offset in &offsets {
                let (at, len) = file
                    .find_with_progress(needle, from, opts, || false, |_, _| {})
                    .unwrap()
                    .unwrap();
                assert_eq!(at, offset, "{enc:?} {needle}");
                from = at + len as u64;
            }
        }
    }
}

#[test]
fn bl054_norm_steps_match_a_full_decode_and_stay_linear() {
    // Every window of awkward bytes must step exactly like decoding the whole buffer.
    let alphabet: [&[u8]; 9] = [
        b"a",
        b"\r",
        b"\n",
        b"\xc3\xa9",
        b"\xe2\x82",
        b"\xf0\x9f\x98\x80",
        b"\xf0\x9f",
        b"\xff",
        b"\xed\xa0\x80",
    ];
    let n = alphabet.len();
    for code in 0..n.pow(4) {
        let mut raw = Vec::new();
        let mut rest = code;
        for _ in 0..4 {
            raw.extend_from_slice(alphabet[rest % n]);
            rest /= n;
        }
        for enc in [Encoding::Utf8, Encoding::Latin1, Encoding::Windows1252] {
            let text = normalize(decode_large_slice(&raw, enc).unwrap().0);
            let (mut ri, mut chars) = (0, text.chars());
            while let Some((step, utf8, utf16)) = next_norm_step(&raw, ri, enc) {
                let ch = chars.next().unwrap();
                assert_eq!((utf8, utf16), (ch.len_utf8(), ch.len_utf16()), "{raw:x?}");
                ri += step;
            }
            assert_eq!((ri, chars.next()), (raw.len(), None), "{raw:x?}");
        }
    }

    // Quadratic stepping needs minutes here; linear stepping needs milliseconds.
    let raw = b"INFO nothing to see here at all\r\n".repeat(64 * 1024);
    let mut mapper = NormToRawMapper::new(&raw, Encoding::Utf8, false);
    let started = std::time::Instant::now();
    let lines = raw.len() / 33;
    for line in (0..=lines).step_by(256) {
        assert_eq!(mapper.advance_to_norm(line * 32), line * 33);
        assert!(started.elapsed() < Duration::from_secs(10), "not linear");
    }
}

#[test]
fn bl054_regex_search_cancels_between_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("many.log");
    fs::write(&path, b"hit\r\n".repeat(LARGE_FILE_BYTES as usize / 5 + 64)).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let polls = std::cell::Cell::new(0);
    let progress = std::cell::Cell::new(0);
    let err = file
        .find_all_with_progress(
            "hit",
            search_opts(false, true),
            10,
            || {
                polls.set(polls.get() + 1);
                polls.get() > 5
            },
            |_, _| progress.set(progress.get() + 1),
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(progress.get(), 0, "cancel waited for the end of a chunk");
}

#[test]
fn bl059_stray_nul_is_not_utf16_and_paged_files_show_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nul.log");
    let log = "2026-12-22 INFO service started ok\n";

    // Small text files with NULs are refused rather than opened as gibberish: RichEdit
    // cannot hold a NUL, so an editable buffer could not be saved back intact.
    for (body, at) in [
        (log.repeat(40).into_bytes(), 300),
        (log.repeat(40).into_bytes(), 301),
        (log.repeat(4000).into_bytes(), 100_000),
        ("Привет, мир: журнал\n".repeat(40).into_bytes(), 200),
        (b"caf\xe9 ferm\xe9 le lundi\n".repeat(40), 21),
    ] {
        let mut body = body;
        let at = at + body[at..].iter().position(|&b| b == b' ').unwrap();
        body[at] = 0;
        if body.len() % 2 == 1 {
            body.push(b'\n');
        }
        fs::write(&path, &body).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(probe_open_failure(&path), None, "{at}");
    }

    // Genuine BOM-less UTF-16 is still recognised, including longer CJK/Hangul lines with <=5% NULs.
    for text in [
        "Hello, world\r\n",
        "这是一个测试文件，里面有中文。\r\n第二行\r\n",
        "这是两个中文测试段落用于验证编码检测准确性\r\n",
        "한국어문서테스트입니다한국어문서테스트입니다\r\n",
        "これはテストです。もののけのことをかんがえていた\r\n",
        "日本語の漢字と平仮名が混在する長い文章のテストです\r\n",
        "Привет, мир: журнал\r\nвторая строка\r\n",
    ] {
        for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
            fs::write(&path, encode_utf16(text, enc)).unwrap();
            assert!(open(&path).is_err());
            assert_eq!(
                probe_open_failure(&path),
                Some(OpenEncodingHint::BomlessUtf16 { suggested: enc }),
                "{enc:?} {text}"
            );
        }
    }

    // The whole of a small file is probed, not just the first 64 KiB.
    let mut late = log.repeat(4000).into_bytes();
    late[100_000] = 0x93;
    fs::write(&path, &late).unwrap();
    assert_eq!(
        probe_open_failure(&path),
        Some(OpenEncodingHint::LegacySingleByte)
    );

    // Paged files are read-only, so NULs show as U+FFFD in the sample and beyond it.
    let mut big = log
        .repeat(LARGE_FILE_BYTES as usize / log.len() + 64)
        .into_bytes();
    let deep = 3 * 1024 * 1024;
    big[300] = 0;
    big[deep] = 0;
    big[deep + 1..deep + 8].copy_from_slice(b"needle ");
    fs::write(&path, &big).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let first = file.page(0).unwrap();
    assert_eq!(first.text.chars().nth(300), Some('\u{fffd}'));
    let page = file.page(deep as u64).unwrap();
    assert!(page.text.starts_with("\u{fffd}needle"));
    assert!(!page.text.contains('\0'));
    assert_eq!(
        file.map_raw_range_to_utf16(&page, deep as u64 + 1, 6)
            .unwrap(),
        Some((1, 7))
    );
    for opts in [search_opts(false, true), search_opts(false, false)] {
        let all = file
            .find_all_with_progress("needle", opts, 10, || false, |_, _| {})
            .unwrap();
        assert_eq!(all.total, 1);
        assert_eq!(all.matches[0].offset, deep as u64 + 1);
        assert!(all.matches[0].snippet.contains("\u{fffd}needle"));
    }

    // Large BOM-less UTF-16 still gets its hint, and mostly-NUL data is still refused.
    fs::write(
        &path,
        encode_utf16(
            &log.repeat(LARGE_FILE_BYTES as usize / 64),
            Encoding::Utf16Le,
        ),
    )
    .unwrap();
    assert!(open(&path).is_err());
    assert_eq!(
        probe_open_failure(&path),
        Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Le
        })
    );
    fs::write(&path, vec![0; LARGE_FILE_BYTES as usize + 2]).unwrap();
    assert!(open(&path).is_err());
    assert_eq!(probe_open_failure(&path), None);
}

#[test]
fn bl005_declared_legacy_encodings_consistent_across_8mib_and_precedence() {
    let dir = tempfile::tempdir().unwrap();

    // XML windows-1252 with 0x93 below and above 8 MiB
    let xml_small = dir.path().join("small_1252.xml");
    let mut small_bytes =
        b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><t>\x93hi\x94</t>".to_vec();
    fs::write(&xml_small, &small_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&xml_small).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert!(text.contains("\u{201C}hi\u{201D}"));

    let xml_large = dir.path().join("large_1252.xml");
    small_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&xml_large, &small_bytes).unwrap();
    let Opened::Large(mut lf) = open(&xml_large).unwrap() else {
        panic!()
    };
    assert_eq!(lf.format().encoding(), Encoding::Windows1252);
    assert!(lf.page(0).unwrap().text.contains("\u{201C}hi\u{201D}"));

    // XML iso-8859-1 with 0xE9 below and above 8 MiB
    let iso_small = dir.path().join("small_iso.xml");
    let mut iso_bytes = b"<?xml version='1.0' encoding='ISO-8859-1'?><t>caf\xe9</t>".to_vec();
    fs::write(&iso_small, &iso_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&iso_small).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Latin1);
    assert!(text.contains("caf\u{00E9}"));

    let iso_large = dir.path().join("large_iso.xml");
    iso_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&iso_large, &iso_bytes).unwrap();
    let Opened::Large(mut iso_lf) = open(&iso_large).unwrap() else {
        panic!()
    };
    assert_eq!(iso_lf.format().encoding(), Encoding::Latin1);
    assert!(iso_lf.page(0).unwrap().text.contains("caf\u{00E9}"));

    // BOM takes precedence over declared XML encoding
    let bom_xml = dir.path().join("bom_wins.xml");
    let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
    bom_bytes.extend_from_slice(
        "<?xml version=\"1.0\" encoding=\"windows-1252\"?><t>café</t>".as_bytes(),
    );
    fs::write(&bom_xml, &bom_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&bom_xml).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8Bom);
    assert!(text.contains("café"));

    // Manual override takes precedence over declared XML encoding
    let Opened::Text { format, .. } =
        open_with_encoding(&xml_small, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Latin1);

    // Plain UTF-8 log mentioning charset=windows-1252 stays UTF-8 below and above 8 MiB
    let log_small = dir.path().join("log_small.log");
    let mut log_bytes =
        "2026-12-20 INFO header Content-Type: text/html; charset=windows-1252 café\n"
            .as_bytes()
            .to_vec();
    fs::write(&log_small, &log_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&log_small).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8);
    assert!(text.contains("café"));

    let log_large = dir.path().join("log_large.log");
    log_bytes.resize(LARGE_FILE_BYTES as usize + 64, b'a');
    fs::write(&log_large, &log_bytes).unwrap();
    let Opened::Large(log_lf) = open(&log_large).unwrap() else {
        panic!()
    };
    assert_eq!(log_lf.format().encoding(), Encoding::Utf8);
}

#[test]
fn bl006_paged_windows1252_ambiguity_before_and_after_sample() {
    let dir = tempfile::tempdir().unwrap();
    let len = LARGE_FILE_BYTES as usize + 64;

    // 1. Undeclared 0x93/0x94 within first 64 KiB fails UTF-8 instead of silently becoming Latin-1
    let early = dir.path().join("early_1252.txt");
    let mut bytes = vec![b'a'; len];
    bytes[100] = 0x93;
    bytes[101] = b'X';
    bytes[102] = 0x94;
    fs::write(&early, &bytes).unwrap();
    assert!(open(&early).is_err());
    assert_eq!(
        probe_open_failure(&early),
        Some(OpenEncodingHint::LegacySingleByte)
    );
    let Opened::Large(mut lf) =
        open_with_encoding(&early, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(lf.format().encoding(), Encoding::Windows1252);
    let p = lf.page(0).unwrap();
    assert!(!p.had_invalid_utf8);
    assert!(p.text.contains("\u{201C}X\u{201D}"));

    // 2. Undeclared 0x93/0x94 after 64 KiB sample flags had_invalid_utf8 on that page
    //    and uses U+FFFD (not Latin-1 C1 control chars); reopening as Windows-1252 makes
    //    display, encoding label, and search consistent.
    let late = dir.path().join("late_1252.txt");
    let mut late_bytes = vec![b'a'; len];
    let pos = (PAGE_BYTES as usize) + 1024;
    late_bytes[pos] = 0x93;
    late_bytes[pos + 1] = b'Q';
    late_bytes[pos + 2] = 0x94;
    fs::write(&late, &late_bytes).unwrap();
    let Opened::Large(mut utf8_lf) = open(&late).unwrap() else {
        panic!()
    };
    assert_eq!(utf8_lf.format().encoding(), Encoding::Utf8);
    let p0 = utf8_lf.page(0).unwrap();
    assert!(!p0.had_invalid_utf8);
    let p_late = utf8_lf.page(pos as u64).unwrap();
    assert!(p_late.had_invalid_utf8);
    assert!(p_late.text.contains("\u{FFFD}Q\u{FFFD}"));
    assert!(!p_late.text.contains('\u{0093}'));

    let Opened::Large(mut cp_lf) =
        open_with_encoding(&late, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(cp_lf.format().encoding(), Encoding::Windows1252);
    let p_cp = cp_lf.page(pos as u64).unwrap();
    assert!(!p_cp.had_invalid_utf8);
    assert!(p_cp.text.contains("\u{201C}Q\u{201D}"));
    let hit = cp_lf.find("\u{201C}Q\u{201D}", 0, || false).unwrap();
    assert_eq!(hit, Some(pos as u64));
}

#[test]
fn bl008_paged_literal_search_does_not_substitute_question_mark() {
    let dir = tempfile::tempdir().unwrap();
    let len = LARGE_FILE_BYTES as usize + 64;

    for enc in [Encoding::Latin1, Encoding::Windows1252] {
        let path = dir.path().join(format!("search_{enc:?}.txt"));
        let mut bytes = vec![b' '; len];
        bytes[100..103].copy_from_slice(b"A?B");
        // "café" in both Latin-1 and Windows-1252 is b"caf\xe9"
        bytes[200..204].copy_from_slice(b"caf\xe9");
        if enc == Encoding::Windows1252 {
            // "€9"
            bytes[300..302].copy_from_slice(&[0x80, b'9']);
        }
        fs::write(&path, &bytes).unwrap();
        let Opened::Large(mut lf) =
            open_with_encoding(&path, Some(enc), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        // Unencodable query must NOT match A?B
        assert_eq!(lf.find("A\u{6F22}B", 0, || false).unwrap(), None);
        let all = lf
            .find_all_with_progress(
                "A\u{6F22}B",
                crate::search::SearchOptions::default(),
                100,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(all.total, 0);
        assert!(all.matches.is_empty());

        // Literal ? still matches A?B
        assert_eq!(lf.find("A?B", 0, || false).unwrap(), Some(100));
        // Supported accented query still matches
        assert_eq!(lf.find("caf\u{00E9}", 0, || false).unwrap(), Some(200));
        if enc == Encoding::Windows1252 {
            assert_eq!(lf.find("\u{20AC}9", 0, || false).unwrap(), Some(300));
        }
    }
}

#[test]
fn bl009_reopen_utf8_bom_as_plain_utf8_strips_signature_only() {
    let dir = tempfile::tempdir().unwrap();

    // Editable file: BOM + interior U+FEFF
    let path = dir.path().join("signed.txt");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice("hello\u{FEFF}world".as_bytes());
    fs::write(&path, &bytes).unwrap();

    let Opened::Text { text, format, .. } =
        open_with_encoding(&path, Some(Encoding::Utf8), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8);
    assert_eq!(text, "hello\u{FEFF}world");
    assert!(!text.starts_with('\u{FEFF}'));

    let saved = dir.path().join("plain.txt");
    save(&saved, &text, format, None).unwrap();
    let written = fs::read(&saved).unwrap();
    assert!(!written.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert_eq!(written, "hello\u{FEFF}world".as_bytes());

    // Paged file: BOM skipped, bom() == 3, page starts at byte 3 without U+FEFF
    let big = dir.path().join("signed_big.txt");
    let mut big_bytes = vec![0xEF, 0xBB, 0xBF];
    big_bytes.extend_from_slice("A\u{FEFF}B".as_bytes());
    big_bytes.resize(LARGE_FILE_BYTES as usize + 64, b'x');
    fs::write(&big, &big_bytes).unwrap();
    let Opened::Large(mut lf) =
        open_with_encoding(&big, Some(Encoding::Utf8), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(lf.format().encoding(), Encoding::Utf8);
    assert_eq!(lf.bom(), 3);
    let p = lf.page(0).unwrap();
    assert_eq!(p.start, 3);
    assert!(p.text.starts_with("A\u{FEFF}B"));
}

#[test]
fn bl007_preferred_encoding_preserves_legacy_and_honors_changed_boms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quotes.txt");
    fs::write(&path, b"\x93smart\x94").unwrap();

    let Opened::Text { text, format, .. } =
        open_with_preferred_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {})
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert_eq!(text, "\u{201C}smart\u{201D}");

    // File externally rewritten with a UTF-8 BOM: BOM wins over previous Windows-1252
    let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
    bom_utf8.extend_from_slice("“smart”".as_bytes());
    fs::write(&path, &bom_utf8).unwrap();
    let Opened::Text { text, format, .. } =
        open_with_preferred_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {})
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8Bom);
    assert_eq!(text, "\u{201C}smart\u{201D}");
}

/// Opens `path` while a writer appends `more` between the size check and the read.
fn open_while_appending(path: &Path, enc: Option<Encoding>, more: &[u8]) -> io::Result<Opened> {
    let mut writer = fs::OpenOptions::new()
        .append(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let mut pending = Some(more);
    open_with_encoding(
        path,
        enc,
        || false,
        |_, _| {
            if let Some(more) = pending.take() {
                writer.write_all(more).unwrap();
            }
        },
    )
}

#[test]
fn bl067_a_log_that_grows_while_opening_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    // The size seen first ends inside the euro sign.
    fs::write(&path, b"one\n\xe2\x82").unwrap();
    let before = Stamp::read(&path).unwrap();
    let opened = open_while_appending(&path, None, b"\xac\ntwo\n").unwrap();
    let Opened::Text { text, stamp, .. } = opened else {
        panic!()
    };
    assert_eq!(text, "one\n");
    // The tab knows it is behind, so a save cannot silently drop the new lines.
    assert_eq!(stamp, before);
    assert!(save(&path, "one\n", FileFormat::default(), Some(&stamp)).is_err());

    // A paged UTF-16 log caught halfway through a code unit.
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(encode_utf16("log line\r\n", Encoding::Utf16Le).repeat(500_000));
    bytes.push(b'x');
    let len = bytes.len() as u64;
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open_while_appending(&path, None, b"\0").unwrap() else {
        panic!()
    };
    assert_eq!(file.len(), len - 1);
    assert!(file.page(len - 201).unwrap().text.ends_with("log line\n"));
}

#[test]
fn bl067_a_file_rewritten_while_opening_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    fs::write(&path, vec![b'a'; 200_000]).unwrap();
    let mut pending = true;
    let result = open_with_encoding(
        &path,
        None,
        || false,
        |done, _| {
            if done > 0 && std::mem::take(&mut pending) {
                fs::write(&path, vec![b'b'; 300_000]).unwrap();
            }
        },
    );
    assert!(result.is_err());
}

#[test]
fn bl067_cut_off_characters_are_left_out() {
    for text in ["a", "é", "€", "😀"] {
        let text = format!("x{text}");
        let bytes = text.as_bytes();
        for len in 2..=bytes.len() {
            let whole = if len == bytes.len() { len } else { 1 };
            assert_eq!(whole_chars(&bytes[..len], Encoding::Utf8), whole, "{text}");
        }
        for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
            let bytes = encode_utf16(&text, enc);
            for len in 2..=bytes.len() {
                let whole = if len == bytes.len() { len } else { 2 };
                assert_eq!(whole_chars(&bytes[..len], enc), whole, "{text}");
            }
        }
    }
    // Bytes that can never become a character stay, to be shown as such.
    assert_eq!(whole_chars(b"a\xff", Encoding::Utf8), 2);
    assert_eq!(whole_chars(b"\x80\x80\x80\x80", Encoding::Utf8), 4);
    assert_eq!(whole_chars(b"", Encoding::Utf8), 0);
}

#[test]
fn bl067_following_shows_added_text_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    for enc in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let bytes = |text: &str| match enc {
            Encoding::Utf8 => text.as_bytes().to_vec(),
            _ => encode_utf16(text, enc),
        };
        let bom: &[u8] = match enc {
            Encoding::Utf16Le => &[0xff, 0xfe],
            Encoding::Utf16Be => &[0xfe, 0xff],
            _ => &[],
        };
        let path = dir.path().join("app.log");
        let mut all = bom.to_vec();
        let line = bytes("log line €\r\n");
        all.extend(line.repeat(LARGE_FILE_BYTES as usize / line.len() + 1));
        fs::write(&path, &all).unwrap();
        let append = |more: &[u8]| {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(more).unwrap();
        };
        let Opened::Large(file) = open(&path).unwrap() else {
            panic!()
        };
        let grown = |followed| match followed {
            Followed::Grown {
                file,
                page,
                restarted,
            } => (file, page, restarted),
            _ => panic!("nothing new"),
        };

        // Jumping to the end shows whole lines and leaves room to grow.
        let from = file.follow_from(0, PAGE_BYTES, true);
        let (file, page, restarted) = grown(follow(&path, &from).unwrap());
        let page = page.unwrap();
        assert!(!restarted && page.end == file.len());
        assert!(page.text.starts_with("log line €\n") && page.text.ends_with("€\n"));
        assert!(page.end - page.start <= PAGE_BYTES / 2);
        let from = file.follow_from(page.start, page.end, true);
        assert!(matches!(follow(&path, &from).unwrap(), Followed::Unchanged));

        // A character that arrives byte by byte appears once it is complete.
        let smile = bytes("😀");
        for at in 0..smile.len() - 1 {
            append(&smile[at..at + 1]);
            assert!(matches!(follow(&path, &from).unwrap(), Followed::Unchanged));
        }
        append(&smile[smile.len() - 1..]);
        let (file, next, _) = grown(follow(&path, &from).unwrap());
        let next = next.unwrap();
        assert_eq!(next.start, page.start);
        assert_eq!(next.text, format!("{}😀", page.text));

        // A view elsewhere only learns the new size.
        let from = file.follow_from(0, PAGE_BYTES, false);
        append(&bytes("\n"));
        let (file, page, _) = grown(follow(&path, &from).unwrap());
        assert!(page.is_none());

        // The page moves on when it is full.
        append(&bytes("more\n").repeat(60_000));
        let from = file.follow_from(next.start, file.len(), true);
        let (file, page, _) = grown(follow(&path, &from).unwrap());
        let page = page.unwrap();
        assert!(page.start > next.start && page.end == file.len());

        // Another file in its place, even a longer one, starts over.
        for text in ["fresh é\n", &"another log\n".repeat(750_000)] {
            let paused = file.follow_from(page.start, page.end, false);
            let from = file.follow_from(page.start, page.end, true);
            fs::rename(&path, dir.path().join("app.1.log")).unwrap();
            assert!(follow(&path, &from).is_err());
            let mut new = bom.to_vec();
            new.extend(bytes(text));
            fs::write(&path, new).unwrap();
            assert!(matches!(
                follow(&path, &paused).unwrap(),
                Followed::Restarted
            ));
            let (file, page, restarted) = grown(follow(&path, &from).unwrap());
            let page = page.unwrap();
            assert!(restarted && page.end == file.len());
            assert!(text.ends_with(&page.text) && !page.text.is_empty());
        }

        // Emptied in place.
        fs::write(&path, "").unwrap();
        let (file, page, restarted) = grown(follow(&path, &from).unwrap());
        assert!(restarted && file.len() == 0 && page.unwrap().text.is_empty());
    }
}

fn paged(bytes: &[u8]) -> (tempfile::TempDir, LargeFile) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paged.txt");
    fs::write(&path, bytes).unwrap();
    match open_paged(&path, None, || false, |_, _| {}).unwrap() {
        Opened::Large(file) => (dir, file),
        Opened::Text { .. } => panic!("not paged"),
    }
}

#[test]
fn bl075_an_unpaired_surrogate_does_not_hide_the_page() {
    let mut bytes = vec![0xFF, 0xFE];
    for word in [b'a' as u16, 0xD800, b'b' as u16, b'\n' as u16] {
        bytes.extend(word.to_le_bytes());
    }
    let (_dir, mut file) = paged(&bytes);
    let page = file.page(0).unwrap();
    assert_eq!(page.text, "a\u{FFFD}b\n");
    assert!(!page.had_invalid_utf8);
    let options = search_opts(true, false);
    let found = file
        .find_with_progress("b$", 0, options, || false, |_, _| {})
        .unwrap();
    assert_eq!(found, Some((6, 2)));
}

#[test]
fn bl110_regex_matches_are_paired_across_chunks() {
    // An odd number of quotes in the text that a chunk repeats would pair up the wrong ones.
    let line = "\"key\": \"some value\", 12\n";
    let count = 2 * 1024 * 1024 / line.len() + 7;
    let (_dir, mut file) = paged(line.repeat(count).as_bytes());
    let all = file
        .find_all_with_progress(
            "\"[^\"]*\"",
            search_opts(true, false),
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(all.total, 2 * count);
}

#[test]
fn bl074_the_missing_line_ending_is_looked_for_once() {
    let text = "ab\r\n".repeat(300_000);
    let (_dir, mut file) = paged(text.as_bytes());
    let started = std::time::Instant::now();
    let all = file
        .find_all_with_progress("ab\n", search_opts(false, false), 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(all.total, 300_000);
    // It took minutes.
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}

#[test]
fn bl143_bom_cap_bare_path_with_encoding_and_single_byte_text() {
    // 1. BOM-only and truncated-BOM files opened paged must never underflow.
    let (_dir, mut bom_only) = paged(&[0xFF, 0xFE]);
    assert_eq!(bom_only.len(), 2);
    assert_eq!(bom_only.bom(), 2);
    assert_eq!(bom_only.page(0).unwrap().text, "");
    let (_dir, mut bom_odd) = paged(&[0xFF, 0xFE, b'a']);
    assert_eq!(bom_odd.len(), 2);
    assert_eq!(bom_odd.page(0).unwrap().text, "");

    // 2. with_encoding clears no_bom when transitioning through a non-UTF-16 encoding even
    // without calling saved().
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no_bom.txt");
    let raw = [b'a', 0, b'b', 0];
    fs::write(&path, raw).unwrap();
    let Opened::Text { format, .. } =
        open_with_preferred_encoding(&path, Some(Encoding::Utf16Le), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert!(format.no_bom);
    let through_utf8 = format
        .with_encoding(Encoding::Utf8)
        .with_encoding(Encoding::Utf16Le);
    assert!(!through_utf8.no_bom);
    save(&path, "ab", through_utf8, None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0xFF, 0xFE, b'a', 0, b'b', 0]);

    // 3. parent_dir resolves bare relative paths to "." for write_in_place backup creation.
    assert_eq!(super::io::parent_dir(Path::new("bare.txt")), Path::new("."));
    assert_eq!(super::io::parent_dir(Path::new("")), Path::new("."));
    assert_eq!(
        super::io::parent_dir(Path::new("dir/file.txt")),
        Path::new("dir")
    );

    // 4. is_single_byte_text accepts Win1252 printable bytes with a stray NUL, rejects
    // dense NULs, undefined Win1252 control slots, and BOM-less UTF-16 CJK/Hangul/Kana text.
    let mut win1252_log = b"caf\xe9 \x80 \x93hello\x94\n".repeat(30);
    win1252_log[12] = 0;
    assert!(super::codec::is_single_byte_text(&win1252_log, false));
    assert!(!super::codec::is_single_byte_text(b"aaaa\0\0", false));
    assert!(!super::codec::is_single_byte_text(
        b"\x81\x8d\x8f\x90\x9d\x00",
        false
    ));
    for utf16_text in [
        "これはテストです。もののけのことをかんがえていた\r\n",
        "한국어문서테스트입니다한국어문서테스트입니다\r\n",
        "这是两个中文测试段落用于验证编码检测准确性\r\n",
        "日本語の漢字と平仮名が混在する長い文章のテストです\r\n",
    ] {
        for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
            assert!(
                !super::codec::is_single_byte_text(&encode_utf16(utf16_text, enc), false),
                "expected UTF-16 {enc:?} to be rejected as single-byte text: {utf16_text}"
            );
        }
    }
}

#[test]
fn bl145_large_match_lengths_and_page_spanning_clamp() {
    let mut bytes = vec![b'x'; PAGE_BYTES as usize - 2];
    bytes.extend_from_slice("ab\r\n😀cd".as_bytes());
    bytes.extend_from_slice(&[b'y'; 64]);
    let (_dir, mut file) = paged(&bytes);

    let lit = file
        .find_all_with_progress("ab\ncd", search_opts(false, false), 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(lit.total, 0);

    let lit_hit = file
        .find_all_with_progress(
            "ab\n😀cd",
            search_opts(false, false),
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(lit_hit.total, 1);
    let m = &lit_hit.matches[0];
    assert_eq!(m.offset, PAGE_BYTES - 2);
    assert_eq!(m.byte_len, "ab\r\n😀cd".len());
    // "ab\n😀cd" in UTF-16: 2 + 1 + 2 + 2 = 7 code units.
    assert_eq!(m.utf16_len, 7);

    let re_hit = file
        .find_all_with_progress(
            r"ab\n😀c+",
            search_opts(true, false),
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(re_hit.total, 1);
    assert_eq!(re_hit.matches[0].byte_len, "ab\r\n😀c".len());
    assert_eq!(re_hit.matches[0].utf16_len, 6);

    // Page-spanning match starting inside page 0 clamps its end to page.end instead of None.
    let page0 = file.page(0).unwrap();
    let clamped = file
        .map_raw_range_to_utf16(&page0, m.offset, m.byte_len)
        .unwrap()
        .expect("page-spanning match must clamp to page end");
    let page_u16_len = page0.text.encode_utf16().count() as i32;
    assert_eq!(clamped.1, page_u16_len);
    assert!(clamped.0 < clamped.1);
    // Match starting strictly past page.end still returns None.
    assert_eq!(
        file.map_raw_range_to_utf16(&page0, page0.end + 1, 2)
            .unwrap(),
        None
    );
}
