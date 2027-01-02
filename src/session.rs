use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use crate::{
    document::{Encoding, FileFormat, Language, Stamp},
    editor::wide,
};

pub const SESSION_VERSION: u32 = 1;

/// Resolved storage layout under a Lightpad data directory (portable `<exe_dir>\data` or
/// per-user `%APPDATA%\Lightpad`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoragePaths {
    pub settings: PathBuf,
    pub session: PathBuf,
    pub drafts: PathBuf,
    pub crash_log: PathBuf,
}

impl StoragePaths {
    pub fn under(base_dir: &Path) -> Self {
        Self {
            settings: base_dir.join("settings.json"),
            session: base_dir.join("session.json"),
            drafts: base_dir.join("drafts"),
            crash_log: base_dir.join("crash.log"),
        }
    }
}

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
    /// `path` as last resolved, to recognise the file before the tab has been read again.
    #[serde(default)]
    pub canonical: Option<String>,
    pub label: String,
    pub language: Language,
    pub language_locked: bool,
    pub format: FileFormat,
    #[serde(default)]
    pub disk_encoding: Option<Encoding>,
    pub dirty: bool,
    pub caret_start: i32,
    pub caret_end: i32,
    pub stamp: Option<SavedStamp>,
    pub large_offset: Option<u64>,
    pub large_pretty: bool,
    #[serde(default)]
    pub pinned: bool,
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

/// Replaces `path` in one step with `sync_all` and AV sharing-violation retries.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_file(path, bytes, true)
}

/// Like `atomic_write`, and the bytes are on the disk before the new name is.
fn durable_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_file(path, bytes, true)
}

const MAX_REPLACE_RETRIES: usize = 5;

fn is_retryable_replace_error(err: &io::Error, dst: &Path) -> bool {
    match err.raw_os_error() {
        // ERROR_SHARING_VIOLATION (32) and ERROR_LOCK_VIOLATION (33) are transient AV/indexer locks.
        Some(32 | 33) => true,
        // ERROR_ACCESS_DENIED (5) can be transient from AV unless the destination is a directory.
        Some(5) => !dst.is_dir(),
        _ => false,
    }
}

fn replace_with_retry<F>(dst: &Path, mut move_once: F) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
{
    let mut delay = std::time::Duration::from_millis(10);
    for attempt in 0..=MAX_REPLACE_RETRIES {
        match move_once() {
            Ok(()) => return Ok(()),
            Err(err) if attempt < MAX_REPLACE_RETRIES && is_retryable_replace_error(&err, dst) => {
                std::thread::sleep(delay);
                delay = delay.saturating_mul(2);
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn replace_file(path: &Path, bytes: &[u8], flush: bool) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let pid = std::process::id();
    let seq = NEXT_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("lightpad"));
    tmp_name.push(format!(".{pid}.{seq}.tmp"));
    let tmp = path.with_file_name(tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        if flush {
            file.sync_all()?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    let src = wide(&tmp);
    let dst = wide(path);
    let move_res = replace_with_retry(path, || {
        let ok = unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    });
    if let Err(err) = move_res {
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

static NEXT_UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_millis_and_seq() -> (u128, u64) {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    (ms, NEXT_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed))
}

pub fn new_draft_id(tab_id: u64) -> String {
    let (ms, seq) = now_millis_and_seq();
    let pid = std::process::id();
    format!("d-{ms}-{pid}-{tab_id}-{seq}")
}

pub fn new_crash_draft_id(tab_id: u64) -> String {
    let (ms, seq) = now_millis_and_seq();
    let pid = std::process::id();
    format!("d-crash-{ms:x}-{pid:x}-{tab_id:x}-{seq:x}")
}

pub const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;

pub fn append_crash_log(base_dir: &Path, entry: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(base_dir)?;
    let path = StoragePaths::under(base_dir).crash_log;
    if fs::metadata(&path).is_ok_and(|meta| meta.len() >= MAX_CRASH_LOG_BYTES) {
        let rotated = base_dir.join("crash.log.1");
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
    }
    write_raw_crash_log(&path, entry.as_bytes())?;
    Ok(path)
}

pub fn write_raw_crash_log(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Writes emergency crash drafts into `drafts/` without touching or pruning `session.json`.
/// On next launch `list_draft_ids` automatically surfaces them in the recovery banner.
pub fn emergency_flush_drafts(base_dir: &Path, drafts: &[(u64, String)]) -> Vec<String> {
    let mut written = Vec::new();
    for (tab_id, text) in drafts {
        let id = new_crash_draft_id(*tab_id);
        if write_draft(base_dir, &id, text).is_ok() {
            written.push(id);
        }
    }
    written
}

fn drafts_dir(base_dir: &Path) -> PathBuf {
    StoragePaths::under(base_dir).drafts
}

fn draft_path(base_dir: &Path, draft_id: &str) -> Option<PathBuf> {
    is_safe_draft_id(draft_id).then(|| drafts_dir(base_dir).join(format!("{draft_id}.txt")))
}

fn require_draft_path(base_dir: &Path, draft_id: &str) -> io::Result<PathBuf> {
    draft_path(base_dir, draft_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid draft identifier"))
}

fn draft_id_from_path(path: &Path) -> Option<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".txt"))
}

pub fn write_draft(base_dir: &Path, draft_id: &str, text: &str) -> io::Result<()> {
    let path = require_draft_path(base_dir, draft_id)?;
    durable_write(&path, text.as_bytes())
}

pub fn read_draft(base_dir: &Path, draft_id: &str) -> io::Result<String> {
    fs::read_to_string(require_draft_path(base_dir, draft_id)?)
}

pub fn delete_draft(base_dir: &Path, draft_id: &str) {
    if let Some(path) = draft_path(base_dir, draft_id) {
        let _ = fs::remove_file(path);
    }
}

/// Removes the draft of work that was saved or given up. Until the next snapshot, the session still
/// names the draft, so a marker says that nothing was lost.
pub fn retire_draft(base_dir: &Path, draft_id: &str) {
    if let Some(path) = draft_path(base_dir, draft_id) {
        if fs::rename(&path, path.with_extension("done")).is_err() {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn draft_is_retired(base_dir: &Path, draft_id: &str) -> bool {
    draft_path(base_dir, draft_id).is_some_and(|path| path.with_extension("done").is_file())
}

pub fn draft_exists(base_dir: &Path, draft_id: &str) -> bool {
    draft_path(base_dir, draft_id).is_some_and(|path| path.is_file())
}

/// Whether the draft does not exist, as opposed to not being readable at the moment.
pub fn draft_is_gone(base_dir: &Path, draft_id: &str) -> bool {
    draft_path(base_dir, draft_id).is_none_or(|path| {
        fs::metadata(path).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    })
}

pub fn list_draft_ids(base_dir: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    let dir = drafts_dir(base_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return ids;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if entry_path.is_file() {
            if let Some(id) = draft_id_from_path(&entry_path).filter(|id| is_safe_draft_id(id)) {
                ids.insert(id.to_string());
            }
        }
    }
    ids
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotOutcome {
    Ok,
    StorageUnavailable,
    DraftWriteFailed(Vec<String>),
    ManifestWriteFailed(String),
}

pub struct NewDraft {
    pub id: String,
    pub label: String,
    pub text: String,
}

/// One snapshot, ready to be written on any thread.
pub struct Checkpoint {
    pub base_dir: PathBuf,
    pub session: Session,
    pub drafts: Vec<NewDraft>,
    pub preserve: HashSet<String>,
}

impl Checkpoint {
    /// Writes the new drafts, then the manifest naming them, then prunes what it replaced. A
    /// failure leaves the previous snapshot as it was.
    pub fn write(self) -> SnapshotOutcome {
        let mut errors = Vec::new();
        for draft in &self.drafts {
            if let Err(err) = write_draft(&self.base_dir, &draft.id, &draft.text) {
                errors.push(format!("{}: {err}", draft.label));
            }
        }
        let outcome = if errors.is_empty() {
            match save_session_preserving(&self.base_dir, &self.session, &self.preserve) {
                Ok(()) => return SnapshotOutcome::Ok,
                Err(err) => SnapshotOutcome::ManifestWriteFailed(err.to_string()),
            }
        } else {
            SnapshotOutcome::DraftWriteFailed(errors)
        };
        for draft in &self.drafts {
            delete_draft(&self.base_dir, &draft.id);
        }
        outcome
    }
}

pub fn save_session_preserving(
    base_dir: &Path,
    session: &Session,
    preserve_drafts: &HashSet<String>,
) -> io::Result<()> {
    let path = StoragePaths::under(base_dir).session;
    let body = serde_json::to_vec_pretty(session).map_err(io::Error::other)?;
    durable_write(&path, &body)?;

    let mut keep = preserve_drafts.clone();
    keep.extend(
        session
            .windows
            .iter()
            .flat_map(|win| &win.tabs)
            .filter_map(|tab| tab.draft_id.clone()),
    );
    prune_drafts(base_dir, &keep);
    Ok(())
}

fn prune_drafts(base_dir: &Path, keep: &HashSet<String>) {
    let Ok(entries) = fs::read_dir(drafts_dir(base_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let kept = draft_id_from_path(&path).is_some_and(|id| keep.contains(id));
        if !kept && path.is_file() {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
pub fn save_session(base_dir: &Path, session: &Session) -> io::Result<()> {
    save_session_preserving(base_dir, session, &HashSet::new())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionLoad {
    Missing,
    Loaded(Session),
    Unreadable(String),
    Malformed(String),
    UnsupportedVersion(u32),
}

pub fn load_session_status(base_dir: &Path) -> SessionLoad {
    let path = StoragePaths::under(base_dir).session;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return SessionLoad::Missing,
        Err(err) => return SessionLoad::Unreadable(err.to_string()),
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => return SessionLoad::Malformed(err.to_string()),
    };
    if let Some(version) = value.get("version").and_then(serde_json::Value::as_u64) {
        if version != u64::from(SESSION_VERSION) {
            return match u32::try_from(version) {
                Ok(ver) => SessionLoad::UnsupportedVersion(ver),
                Err(_) => SessionLoad::Malformed("Session version out of range".to_string()),
            };
        }
    }
    match serde_json::from_value::<Session>(value) {
        Ok(session) => SessionLoad::Loaded(session),
        Err(err) => SessionLoad::Malformed(err.to_string()),
    }
}

#[cfg(test)]
pub fn load_session(base_dir: &Path) -> Option<Session> {
    match load_session_status(base_dir) {
        SessionLoad::Loaded(session) => Some(session),
        SessionLoad::Missing
        | SessionLoad::Unreadable(_)
        | SessionLoad::Malformed(_)
        | SessionLoad::UnsupportedVersion(_) => None,
    }
}

pub fn quarantine_manifest(base_dir: &Path) -> io::Result<Option<PathBuf>> {
    match load_session_status(base_dir) {
        SessionLoad::Missing | SessionLoad::Loaded(_) => return Ok(None),
        SessionLoad::Unreadable(_)
        | SessionLoad::Malformed(_)
        | SessionLoad::UnsupportedVersion(_) => {}
    }
    backup_manifest(base_dir)
}

pub fn backup_manifest(base_dir: &Path) -> io::Result<Option<PathBuf>> {
    let src = base_dir.join("session.json");
    let bytes = match fs::read(&src) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };

    for existing in backup_paths(base_dir) {
        if fs::read(&existing).ok().as_deref() == Some(bytes.as_slice()) {
            return Ok(Some(existing));
        }
    }
    let primary = base_dir.join("session.recovered-backup.json");
    let dest = if primary.exists() {
        let (ms, seq) = now_millis_and_seq();
        base_dir.join(format!("session.recovered-backup-{ms}-{seq}.json"))
    } else {
        primary
    };
    durable_write(&dest, &bytes)?;
    Ok(Some(dest))
}

fn backup_paths(base_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.starts_with("session.recovered-backup") && name.ends_with(".json")
            })
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort_by(|a, b| {
        let a_name = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let b_name = b.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let a_primary = a_name == "session.recovered-backup.json";
        let b_primary = b_name == "session.recovered-backup.json";
        b_primary.cmp(&a_primary).then_with(|| a_name.cmp(b_name))
    });
    paths
}

pub fn delete_backups(base_dir: &Path) {
    for path in backup_paths(base_dir) {
        let _ = fs::remove_file(path);
    }
}

/// Tab details by draft ID from every backed-up manifest, skipping whatever doesn't parse.
pub fn backup_tabs(base_dir: &Path) -> HashMap<String, SavedTab> {
    let mut found = HashMap::new();
    for path in backup_paths(base_dir) {
        let Some(manifest) = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            continue;
        };
        let windows = manifest["windows"].as_array().into_iter().flatten();
        for tab in windows.flat_map(|win| win["tabs"].as_array().into_iter().flatten()) {
            if let Ok(tab) = SavedTab::deserialize(tab) {
                if let Some(id) = tab.draft_id.clone() {
                    found.insert(id, tab);
                }
            }
        }
    }
    found
}

pub fn clear_session(base_dir: &Path, preserve_drafts: &HashSet<String>) {
    let _ = fs::remove_file(base_dir.join("session.json"));
    // Legacy temp filename used by earlier builds before per-PID atomic temp names.
    let _ = fs::remove_file(base_dir.join("session.tmp"));
    prune_drafts(base_dir, preserve_drafts);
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
                        canonical: None,
                        label: "Untitled".into(),
                        language: Language::Plain,
                        language_locked: false,
                        format: FileFormat::default(),
                        disk_encoding: None,
                        dirty: true,
                        caret_start: 4,
                        caret_end: 8,
                        stamp: None,
                        large_offset: None,
                        large_pretty: false,
                        pinned: false,
                    },
                    SavedTab {
                        draft_id: None,
                        path: Some(r"C:\Temp\clean.json".into()),
                        canonical: None,
                        label: "clean.json".into(),
                        language: Language::Json,
                        language_locked: true,
                        format: FileFormat::default(),
                        disk_encoding: None,
                        dirty: false,
                        caret_start: 10,
                        caret_end: 10,
                        stamp: None,
                        large_offset: None,
                        large_pretty: false,
                        pinned: false,
                    },
                    SavedTab {
                        draft_id: Some(id2.clone()),
                        path: Some(r"C:\Temp\dirty.xml".into()),
                        canonical: None,
                        label: "dirty.xml".into(),
                        language: Language::Xml,
                        language_locked: true,
                        format: FileFormat::default(),
                        disk_encoding: None,
                        dirty: true,
                        caret_start: 2,
                        caret_end: 5,
                        stamp: Some(SavedStamp::from(&orig_stamp)),
                        large_offset: None,
                        large_pretty: false,
                        pinned: false,
                    },
                    SavedTab {
                        draft_id: None,
                        path: Some(r"C:\Temp\huge.xml".into()),
                        canonical: None,
                        label: "huge.xml".into(),
                        language: Language::Xml,
                        language_locked: true,
                        format: FileFormat::default(),
                        disk_encoding: None,
                        dirty: false,
                        caret_start: 0,
                        caret_end: 0,
                        stamp: None,
                        large_offset: Some(262_144),
                        large_pretty: true,
                        pinned: false,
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

        clear_session(base, &HashSet::new());
        assert!(load_session(base).is_none());
        assert!(read_draft(base, &id1).is_err());
    }

    #[test]
    fn new_draft_id_is_unique_and_safe_on_rapid_calls() {
        let mut ids = HashSet::new();
        for _ in 0..256 {
            let id = new_draft_id(42);
            assert!(is_safe_draft_id(&id), "unsafe draft id: {id}");
            assert!(ids.insert(id), "duplicate draft id generated");
        }
    }

    #[test]
    fn list_draft_ids_scans_only_valid_txt_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let id1 = new_draft_id(1);
        let id2 = new_draft_id(2);
        write_draft(base, &id1, "one").unwrap();
        write_draft(base, &id2, "two").unwrap();
        fs::write(drafts_dir(base).join("bad.name.txt"), "ignored").unwrap();
        fs::write(drafts_dir(base).join(format!("{id1}.tmp")), "ignored").unwrap();
        fs::create_dir_all(drafts_dir(base).join("nested.txt")).unwrap();

        let found = list_draft_ids(base);
        assert_eq!(found, HashSet::from([id1, id2]));
    }

    #[test]
    fn load_session_status_distinguishes_missing_unreadable_malformed_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        assert_eq!(load_session_status(base), SessionLoad::Missing);
        assert!(load_session(base).is_none());

        fs::write(base.join("session.json"), "{").unwrap();
        assert!(matches!(
            load_session_status(base),
            SessionLoad::Malformed(_)
        ));
        assert!(load_session(base).is_none());

        fs::write(base.join("session.json"), b"\xff\xfe{").unwrap();
        assert!(matches!(
            load_session_status(base),
            SessionLoad::Malformed(_)
        ));

        fs::write(
            base.join("session.json"),
            r#"{"version": 99, "future": true}"#,
        )
        .unwrap();
        assert_eq!(
            load_session_status(base),
            SessionLoad::UnsupportedVersion(99)
        );
        assert!(load_session(base).is_none());

        fs::remove_file(base.join("session.json")).unwrap();
        fs::create_dir(base.join("session.json")).unwrap();
        assert!(matches!(
            load_session_status(base),
            SessionLoad::Unreadable(_)
        ));
        assert!(load_session(base).is_none());
    }

    #[test]
    fn save_session_preserving_keeps_listed_orphans_and_prunes_only_after_commit() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let active_id = new_draft_id(1);
        let kept_orphan = new_draft_id(2);
        let pruned_orphan = new_draft_id(3);
        write_draft(base, &active_id, "active").unwrap();
        write_draft(base, &kept_orphan, "kept orphan").unwrap();
        write_draft(base, &pruned_orphan, "pruned orphan").unwrap();

        let session = Session {
            version: SESSION_VERSION,
            windows: vec![SavedWindow {
                active: 0,
                tabs: vec![SavedTab {
                    draft_id: Some(active_id.clone()),
                    path: None,
                    canonical: None,
                    label: "Untitled".into(),
                    language: Language::Plain,
                    language_locked: false,
                    format: FileFormat::default(),
                    disk_encoding: None,
                    dirty: true,
                    caret_start: 0,
                    caret_end: 0,
                    stamp: None,
                    large_offset: None,
                    large_pretty: false,
                    pinned: false,
                }],
            }],
        };
        let preserve = HashSet::from([kept_orphan.clone()]);

        // Block session.json replacement with a directory so manifest commit fails.
        fs::create_dir(base.join("session.json")).unwrap();
        assert!(save_session_preserving(base, &session, &preserve).is_err());
        assert_eq!(read_draft(base, &active_id).unwrap(), "active");
        assert_eq!(read_draft(base, &kept_orphan).unwrap(), "kept orphan");
        assert_eq!(read_draft(base, &pruned_orphan).unwrap(), "pruned orphan");

        // Once session.json can commit, listed orphan survives and unlisted orphan is pruned.
        fs::remove_dir(base.join("session.json")).unwrap();
        save_session_preserving(base, &session, &preserve).unwrap();
        assert_eq!(load_session(base).unwrap(), session);
        assert_eq!(read_draft(base, &active_id).unwrap(), "active");
        assert_eq!(read_draft(base, &kept_orphan).unwrap(), "kept orphan");
        assert!(read_draft(base, &pruned_orphan).is_err());
    }

    #[test]
    fn quarantine_manifest_preserves_malformed_and_unsupported_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        assert_eq!(quarantine_manifest(base).unwrap(), None);

        let valid = Session {
            version: SESSION_VERSION,
            windows: vec![],
        };
        save_session(base, &valid).unwrap();
        assert_eq!(quarantine_manifest(base).unwrap(), None);

        let corrupt = b"{not-valid-json";
        fs::write(base.join("session.json"), corrupt).unwrap();
        let backup = quarantine_manifest(base).unwrap().unwrap();
        assert_eq!(backup, base.join("session.recovered-backup.json"));
        assert_eq!(fs::read(&backup).unwrap(), corrupt);

        // Calling again with unchanged manifest reuses existing backup without failing.
        assert_eq!(quarantine_manifest(base).unwrap().as_ref(), Some(&backup));

        // Unreadable manifest returns an I/O error rather than silently succeeding.
        fs::remove_file(base.join("session.json")).unwrap();
        fs::create_dir(base.join("session.json")).unwrap();
        assert!(quarantine_manifest(base).is_err());
    }

    #[test]
    fn replace_with_retry_retries_sharing_violation_and_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("target.json");
        let mut attempts = 0usize;
        replace_with_retry(&dst, || {
            attempts += 1;
            if attempts < 3 {
                Err(io::Error::from_raw_os_error(32))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);
    }

    #[test]
    fn replace_with_retry_does_not_retry_non_transient_or_directory_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file_dst = dir.path().join("missing.json");
        let mut attempts = 0usize;
        let err = replace_with_retry(&file_dst, || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(2))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(2));
        assert_eq!(attempts, 1);

        let dir_dst = dir.path().join("blocked");
        fs::create_dir(&dir_dst).unwrap();
        let mut dir_attempts = 0usize;
        let err = replace_with_retry(&dir_dst, || {
            dir_attempts += 1;
            Err(io::Error::from_raw_os_error(5))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5));
        assert_eq!(dir_attempts, 1);
    }

    #[test]
    fn new_crash_draft_id_is_safe_and_compact() {
        let id = new_crash_draft_id(u64::MAX);
        assert!(is_safe_draft_id(&id), "unsafe crash draft id: {id}");
        assert!(id.starts_with("d-crash-"));
    }

    #[test]
    fn append_crash_log_writes_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let log_path = append_crash_log(base, "first\n").unwrap();
        append_crash_log(base, "second\n").unwrap();
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "first\nsecond\n");

        // Force rotation by exceeding MAX_CRASH_LOG_BYTES.
        fs::write(&log_path, vec![b'x'; MAX_CRASH_LOG_BYTES as usize]).unwrap();
        append_crash_log(base, "after-rotate\n").unwrap();
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "after-rotate\n");
        assert_eq!(
            fs::metadata(base.join("crash.log.1")).unwrap().len(),
            MAX_CRASH_LOG_BYTES
        );
    }

    #[test]
    fn emergency_flush_drafts_writes_without_touching_session_json() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let session = Session {
            version: SESSION_VERSION,
            windows: vec![],
        };
        save_session(base, &session).unwrap();
        let manifest_before = fs::read(base.join("session.json")).unwrap();

        let written = emergency_flush_drafts(base, &[(7, "dirty buffer".into())]);
        assert_eq!(written.len(), 1);
        assert_eq!(read_draft(base, &written[0]).unwrap(), "dirty buffer");
        assert!(list_draft_ids(base).contains(&written[0]));
        assert_eq!(
            fs::read(base.join("session.json")).unwrap(),
            manifest_before
        );
    }

    #[test]
    fn storage_paths_layout_matches_portable_and_per_user_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join(crate::settings::PORTABLE_DATA_DIR);
        let paths = StoragePaths::under(&data);
        assert_eq!(paths.settings, data.join("settings.json"));
        assert_eq!(paths.session, data.join("session.json"));
        assert_eq!(paths.drafts, data.join("drafts"));
        assert_eq!(paths.crash_log, data.join("crash.log"));
        assert_eq!(paths.drafts, drafts_dir(&data));
    }
}
