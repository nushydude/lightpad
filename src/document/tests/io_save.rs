use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, LockFile};

use super::super::io::{DeleteOnDrop, read_dacl, write_in_place};
use super::super::{FileFormat, Opened, Stamp, open, save};

fn icacls(path: &Path, args: &[&str]) {
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "icacls {args:?}: {output:?}");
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
