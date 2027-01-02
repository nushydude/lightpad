use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::super::codec::whole_chars;
use super::super::{
    Encoding, FileFormat, Followed, LARGE_FILE_BYTES, Opened, PAGE_BYTES, Stamp, follow, open,
    open_with_encoding, save,
};
use super::encode_utf16;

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
