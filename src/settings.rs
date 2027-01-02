use std::{
    fs,
    path::Path,
    ptr::null_mut,
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::w;

use crate::{format::Indent, update::UpdateChannel};

const MAX_RECENT_FILES: usize = 12;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn is_dark(self) -> bool {
        match self {
            Self::Light => false,
            Self::Dark => true,
            Self::System => system_prefers_dark(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeMode,
    pub wrap: bool,
    pub zoom: usize,
    pub line_numbers: bool,
    pub syntax_highlight: bool,
    pub always_on_top: bool,
    pub markdown_preview: bool,
    pub indent: Indent,
    pub format_on_save: bool,
    pub restore_session: bool,
    pub live_diagnostics: bool,
    pub update_channel: UpdateChannel,
    pub window_width: i32,
    pub window_height: i32,
    pub window_maximized: bool,
    pub recent_files: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            wrap: false,
            zoom: 100,
            line_numbers: true,
            syntax_highlight: true,
            always_on_top: false,
            markdown_preview: false,
            indent: Indent::Spaces2,
            format_on_save: false,
            restore_session: true,
            live_diagnostics: false,
            update_channel: UpdateChannel::Stable,
            window_width: 980,
            window_height: 680,
            window_maximized: false,
            recent_files: Vec::new(),
        }
    }
}

impl Settings {
    #[cfg(not(test))]
    pub fn load() -> Self {
        let Some(path) = settings_path() else {
            return Self::default();
        };
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let mut parsed: Self = match serde_json::from_slice(&bytes) {
            Ok(parsed) => parsed,
            Err(_) => {
                backup_corrupt_settings(path, &bytes);
                return Self::default();
            }
        };
        parsed.sanitize();
        parsed
    }

    #[cfg(not(test))]
    pub fn save(&self) {
        if let Some(path) = settings_path() {
            let _ = self.save_to(&path);
        }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let body = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        crate::session::atomic_write(path, body.as_bytes())
    }

    pub fn push_recent(&mut self, path: &Path) {
        let display = path.to_string_lossy().into_owned();
        if display.is_empty() {
            return;
        }
        self.recent_files
            .retain(|existing| !existing.eq_ignore_ascii_case(&display));
        self.recent_files.insert(0, display);
        self.recent_files.truncate(MAX_RECENT_FILES);
    }

    pub fn clear_recent(&mut self) {
        self.recent_files.clear();
    }

    fn sanitize(&mut self) {
        self.zoom = self.zoom.clamp(50, 250);
        self.window_width = self.window_width.clamp(600, 3840);
        self.window_height = self.window_height.clamp(360, 2160);
        self.recent_files.truncate(MAX_RECENT_FILES);
    }
}

static CORRUPT_BACKUP_SEQ: AtomicU64 = AtomicU64::new(1);

fn backup_corrupt_settings(path: &Path, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("settings");
    let prefix = format!("{stem}.corrupt-backup");
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let matches = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".json"));
            if matches && fs::read(entry.path()).ok().as_deref() == Some(bytes) {
                return;
            }
        }
    }
    let primary = parent.join(format!("{prefix}.json"));
    let dest = if primary.exists() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let seq = CORRUPT_BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
        parent.join(format!("{prefix}-{ms}-{seq}.json"))
    } else {
        primary
    };
    let _ = crate::session::atomic_write(&dest, bytes);
}

#[cfg(not(test))]
pub fn data_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|dir| std::path::PathBuf::from(dir).join("Lightpad"))
}

#[cfg(not(test))]
fn settings_path() -> Option<std::path::PathBuf> {
    data_dir().map(|dir| dir.join("settings.json"))
}

fn system_prefers_dark() -> bool {
    let mut value: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut value as *mut u32 as *mut _,
            &mut size,
        )
    };
    status == 0 && value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_recent_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut cfg = Settings {
            theme: ThemeMode::Dark,
            wrap: true,
            zoom: 120,
            line_numbers: false,
            always_on_top: true,
            format_on_save: true,
            ..Settings::default()
        };
        cfg.push_recent(Path::new(r"C:\Temp\Alpha.json"));
        cfg.push_recent(Path::new(r"C:\Temp\Beta.xml"));
        cfg.push_recent(Path::new(r"c:\temp\alpha.json"));
        assert_eq!(cfg.recent_files.len(), 2);
        assert_eq!(cfg.recent_files[0], r"c:\temp\alpha.json");

        cfg.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn live_diagnostics_defaults_false_including_legacy_json() {
        assert!(!Settings::default().live_diagnostics);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let legacy_json = r#"{
            "theme": "dark",
            "wrap": true,
            "zoom": 110,
            "restore_session": true
        }"#;
        fs::write(&path, legacy_json).unwrap();

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.theme, ThemeMode::Dark);
        assert!(loaded.wrap);
        assert_eq!(loaded.zoom, 110);
        assert!(!loaded.live_diagnostics);
    }

    #[test]
    fn save_to_writes_atomically_and_preserves_existing_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested").join("settings.json");

        let cfg = Settings {
            live_diagnostics: true,
            ..Settings::default()
        };
        cfg.save_to(&nested).unwrap();
        assert!(!nested.with_extension("tmp").exists());
        assert!(Settings::load_from(&nested).live_diagnostics);

        // If target is a directory, atomic replacement fails without leaving a stray .tmp file.
        let blocked = dir.path().join("blocked.json");
        fs::create_dir(&blocked).unwrap();
        assert!(cfg.save_to(&blocked).is_err());
        assert!(!blocked.with_extension("tmp").exists());
    }

    #[test]
    fn corrupt_settings_are_backed_up_before_falling_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let corrupt_one = b"{not valid json";
        fs::write(&path, corrupt_one).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded, Settings::default());
        let primary = dir.path().join("settings.corrupt-backup.json");
        assert_eq!(fs::read(&primary).unwrap(), corrupt_one);

        // Reloading identical corrupt bytes does not spam extra backups.
        assert_eq!(Settings::load_from(&path), Settings::default());
        let count_after_repeat = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("settings.corrupt-backup")
            })
            .count();
        assert_eq!(count_after_repeat, 1);

        // Different corrupt bytes (including invalid UTF-8) create a second backup.
        let corrupt_two = b"\xff\xfe\x00broken";
        fs::write(&path, corrupt_two).unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("settings.corrupt-backup")
            })
            .collect();
        assert_eq!(backups.len(), 2);
        assert_eq!(fs::read(&primary).unwrap(), corrupt_one);

        // Repeating the second corrupt payload deduplicates against existing timestamped backups.
        assert_eq!(Settings::load_from(&path), Settings::default());
        let count_after_second_repeat = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("settings.corrupt-backup")
            })
            .count();
        assert_eq!(count_after_second_repeat, 2);

        // Back-to-back distinct corrupt payloads within the same millisecond get unique sequence suffixes.
        let corrupt_three = b"{corrupt payload 3";
        let corrupt_four = b"{corrupt payload 4";
        fs::write(&path, corrupt_three).unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
        fs::write(&path, corrupt_four).unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
        let final_backups: Vec<Vec<u8>> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("settings.corrupt-backup")
            })
            .map(|e| fs::read(e.path()).unwrap())
            .collect();
        assert_eq!(final_backups.len(), 4);
        for expected in [
            &corrupt_one[..],
            &corrupt_two[..],
            &corrupt_three[..],
            &corrupt_four[..],
        ] {
            assert!(final_backups.iter().any(|b| b.as_slice() == expected));
        }
    }
}
