//! Unit and integration tests for `crate::document`, split by domain.

mod codec;
mod follow;
mod io_save;
mod large_file;
mod large_search;

use std::fs;

use super::{Encoding, LargeFile, Opened, open_paged};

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

fn paged(bytes: &[u8]) -> (tempfile::TempDir, LargeFile) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paged.txt");
    fs::write(&path, bytes).unwrap();
    match open_paged(&path, None, || false, |_, _| {}).unwrap() {
        Opened::Large(file) => (dir, file),
        Opened::Text { .. } => panic!("not paged"),
    }
}
