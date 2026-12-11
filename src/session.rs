use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use crate::{
    document::{FileFormat, Language, Stamp},
    editor::wide,
};

pub const SESSION_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedStamp {
    pub len: u64,
    pub modified_secs: Option<u64>,
    pub modified_nanos: Option<u32>,
}

impl From<&Stamp> for SavedStamp {
    fn from(stamp: &Stamp) -> Self {
        let (len, modified_secs, modified_nanos) = stamp.to_parts();
        Self {
            len,
            modified_secs,
            modified_nanos,
        }
    }
}

impl SavedStamp {
    pub fn to_stamp(&self) -> Stamp {
        Stamp::from_parts(self.len, self.modified_secs, self.modified_nanos)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTab {
    pub draft_id: Option<String>,
    pub path: Option<String>,
    pub label: String,
    pub language: Language,
    pub language_locked: bool,
    pub format: FileFormat,
    pub dirty: bool,
    pub caret_start: i32,
    pub caret_end: i32,
    pub stamp: Option<SavedStamp>,
    pub large_offset: Option<u64>,
    pub large_pretty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub active: usize,
    pub tabs: Vec<SavedTab>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub version: u32,
    pub windows: Vec<SavedWindow>,
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let write_res = (|| -> io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    let src = wide(&tmp);
    let dst = wide(path);
    let ok = unsafe {
        MoveFileExW(
            src.as_ptr(),
            dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

pub fn is_safe_draft_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn new_draft_id(tab_id: u64) -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let pid = std::process::id();
    format!("d-{ms}-{pid}-{tab_id}")
}

fn drafts_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("drafts")
}

fn draft_path(base_dir: &Path, draft_id: &str) -> Option<PathBuf> {
    is_safe_draft_id(draft_id).then(|| drafts_dir(base_dir).join(format!("{draft_id}.txt")))
}

pub fn write_draft(base_dir: &Path, draft_id: &str, text: &str) -> io::Result<()> {
    let Some(path) = draft_path(base_dir, draft_id) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid draft identifier",
        ));
    };
    atomic_write(&path, text.as_bytes())
}

pub fn read_draft(base_dir: &Path, draft_id: &str) -> io::Result<String> {
    let Some(path) = draft_path(base_dir, draft_id) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid draft identifier",
        ));
    };
    fs::read_to_string(path)
}

pub fn delete_draft(base_dir: &Path, draft_id: &str) {
    if let Some(path) = draft_path(base_dir, draft_id) {
        let _ = fs::remove_file(path);
    }
}

pub fn save_session(base_dir: &Path, session: &Session) -> io::Result<()> {
    let path = base_dir.join("session.json");
    let body = serde_json::to_vec_pretty(session).map_err(io::Error::other)?;
    atomic_write(&path, &body)?;

    let mut referenced = HashSet::new();
    for win in &session.windows {
        for tab in &win.tabs {
            if let Some(id) = &tab.draft_id {
                if is_safe_draft_id(id) {
                    referenced.insert(format!("{id}.txt"));
                }
            }
        }
    }
    let dir = drafts_dir(base_dir);
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_file() {
                let keep = entry_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| referenced.contains(name));
                if !keep {
                    let _ = fs::remove_file(entry_path);
                }
            }
        }
    }
    Ok(())
}

pub fn load_session(base_dir: &Path) -> Option<Session> {
    let path = base_dir.join("session.json");
    let raw = fs::read_to_string(path).ok()?;
    let session: Session = serde_json::from_str(&raw).ok()?;
    (session.version == SESSION_VERSION).then_some(session)
}

pub fn clear_session(base_dir: &Path) {
    let _ = fs::remove_file(base_dir.join("session.json"));
    let _ = fs::remove_file(base_dir.join("session.tmp"));
    let dir = drafts_dir(base_dir);
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                let _ = fs::remove_file(p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_draft_ids() {
        assert!(!is_safe_draft_id(""));
        assert!(!is_safe_draft_id("../evil"));
        assert!(!is_safe_draft_id("foo\\bar"));
        assert!(!is_safe_draft_id("a.b"));
        assert!(is_safe_draft_id("d-1700000000000-1234-1"));
        assert!(write_draft(Path::new("."), "../bad", "x").is_err());
        assert!(read_draft(Path::new("."), "bad/id").is_err());
    }

    #[test]
    fn round_trips_all_tab_states_and_prunes_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let id1 = new_draft_id(1);
        let id2 = new_draft_id(2);
        let orphan = "d-orphan-999-1";
        write_draft(base, &id1, "untitled draft text").unwrap();
        write_draft(base, &id2, "modified saved text").unwrap();
        write_draft(base, orphan, "stale text").unwrap();

        let orig_stamp = Stamp::from_parts(123, Some(1_700_000_000), Some(42));
        let session = Session {
            version: SESSION_VERSION,
            windows: vec![SavedWindow {
                active: 2,
                tabs: vec![
                    SavedTab {
                        draft_id: Some(id1.clone()),
                        path: None,
                        label: "Untitled".into(),
                        language: Language::Plain,
                        language_locked: false,
                        format: FileFormat::default(),
                        dirty: true,
                        caret_start: 4,
                        caret_end: 8,
                        stamp: None,
                        large_offset: None,
                        large_pretty: false,
                    },
                    SavedTab {
                        draft_id: None,
                        path: Some(r"C:\Temp\clean.json".into()),
                        label: "clean.json".into(),
                        language: Language::Json,
                        language_locked: true,
                        format: FileFormat::default(),
                        dirty: false,
                        caret_start: 10,
                        caret_end: 10,
                        stamp: None,
                        large_offset: None,
                        large_pretty: false,
                    },
                    SavedTab {
                        draft_id: Some(id2.clone()),
                        path: Some(r"C:\Temp\dirty.xml".into()),
                        label: "dirty.xml".into(),
                        language: Language::Xml,
                        language_locked: true,
                        format: FileFormat::default(),
                        dirty: true,
                        caret_start: 2,
                        caret_end: 5,
                        stamp: Some(SavedStamp::from(&orig_stamp)),
                        large_offset: None,
                        large_pretty: false,
                    },
                    SavedTab {
                        draft_id: None,
                        path: Some(r"C:\Temp\huge.xml".into()),
                        label: "huge.xml".into(),
                        language: Language::Xml,
                        language_locked: true,
                        format: FileFormat::default(),
                        dirty: false,
                        caret_start: 0,
                        caret_end: 0,
                        stamp: None,
                        large_offset: Some(262_144),
                        large_pretty: true,
                    },
                ],
            }],
        };

        save_session(base, &session).unwrap();
        let loaded = load_session(base).unwrap();
        assert_eq!(loaded, session);
        assert_eq!(read_draft(base, &id1).unwrap(), "untitled draft text");
        assert_eq!(read_draft(base, &id2).unwrap(), "modified saved text");
        // Orphan draft file was pruned on save.
        assert!(read_draft(base, orphan).is_err());

        clear_session(base);
        assert!(load_session(base).is_none());
        assert!(read_draft(base, &id1).is_err());
    }
}
