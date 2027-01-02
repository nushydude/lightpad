#[cfg(not(test))]
use std::sync::OnceLock;
use std::{
    fs, io,
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::w;

use crate::{editor::VisualAids, format::Indent, update::UpdateChannel};

const MAX_RECENT_FILES: usize = 12;

/// Default monospace editor font family.
pub const DEFAULT_FONT_FAMILY: &str = "Consolas";

/// Curated monospace font families offered in the Preferences dialog.
pub const FONT_FAMILIES: &[&str] = &[
    "Consolas",
    "Cascadia Mono",
    "Cascadia Code",
    "Courier New",
    "Lucida Console",
];

pub const DEFAULT_TAB_WIDTH: u8 = 4;
pub const MIN_TAB_WIDTH: u8 = 1;
pub const MAX_TAB_WIDTH: u8 = 16;

/// Marker file placed next to `lightpad.exe` to enable portable mode (`<exe_dir>\data`).
pub const PORTABLE_MARKER: &str = "lightpad.portable";
/// Subdirectory next to `lightpad.exe` used when [`PORTABLE_MARKER`] is present.
pub const PORTABLE_DATA_DIR: &str = "data";

/// Validates a font family name against [`FONT_FAMILIES`] (case-insensitive), returning the
/// canonical display name or falling back to [`DEFAULT_FONT_FAMILY`].
pub fn validate_font_family(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.chars().any(char::is_control) {
        return DEFAULT_FONT_FAMILY.to_string();
    }
    FONT_FAMILIES
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(trimmed))
        .unwrap_or(DEFAULT_FONT_FAMILY)
        .to_string()
}

/// Clamps editor tab width to the supported safe range (`1..=16`).
pub fn clamp_tab_width(width: u8) -> u8 {
    width.clamp(MIN_TAB_WIDTH, MAX_TAB_WIDTH)
}

/// Persisted top-level window placement. `width`/`height` are 96-DPI logical units;
/// `x`/`y` are virtual-screen coordinates when present.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowPlacement {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

impl Default for WindowPlacement {
    fn default() -> Self {
        Self {
            x: None,
            y: None,
            width: 980,
            height: 680,
            maximized: false,
        }
    }
}

/// Result of resolving Lightpad's data directory (portable or per-user `%APPDATA%\Lightpad`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataDirResolution {
    pub dir: PathBuf,
    pub portable: bool,
    pub fallback_reason: Option<String>,
}

/// Returns `true` when the `lightpad.portable` marker file exists inside `exe_dir`.
pub fn is_portable_marker_present(exe_dir: &Path) -> bool {
    exe_dir.join(PORTABLE_MARKER).exists()
}

/// Pure path-resolution helper for portable vs per-user data directories.
///
/// When `lightpad.portable` exists inside `exe_dir`, resolves to `exe_dir/data`.
/// Otherwise resolves to `appdata/Lightpad`.
pub fn resolve_data_dir(
    exe_dir: Option<&Path>,
    appdata: Option<&Path>,
) -> Option<DataDirResolution> {
    if let Some(dir) = exe_dir.filter(|d| is_portable_marker_present(d)) {
        return Some(DataDirResolution {
            dir: dir.join(PORTABLE_DATA_DIR),
            portable: true,
            fallback_reason: None,
        });
    }
    appdata.map(|dir| DataDirResolution {
        dir: dir.join("Lightpad"),
        portable: false,
        fallback_reason: None,
    })
}

/// Verifies that `dir` can be created and written to using a short-lived probe file.
/// Using a real write probe catches NTFS ACLs and read-only media where `readonly()` can lie.
pub fn ensure_dir_writable(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let seq = WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".lightpad-write-probe-{}-{seq}",
        std::process::id()
    ));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// Resolves the data directory and verifies writeability when portable mode is active.
/// If `exe_dir/data` is read-only or cannot be created, falls back to `appdata/Lightpad`
/// and records a user-facing `fallback_reason`.
pub fn resolve_writable_data_dir(
    exe_dir: Option<&Path>,
    appdata: Option<&Path>,
) -> Option<DataDirResolution> {
    let resolved = resolve_data_dir(exe_dir, appdata)?;
    if !resolved.portable {
        return Some(resolved);
    }
    match ensure_dir_writable(&resolved.dir) {
        Ok(()) => Some(resolved),
        Err(err) => {
            let reason = format!(
                "Portable data folder ({}) is not writable ({err}); using per-user folder instead.",
                resolved.dir.display()
            );
            appdata.map(|dir| DataDirResolution {
                dir: dir.join("Lightpad"),
                portable: false,
                fallback_reason: Some(reason),
            })
        }
    }
}

static WRITE_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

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
    pub font_family: String,
    pub tab_width: u8,
    pub line_numbers: bool,
    pub syntax_highlight: bool,
    pub show_whitespace: bool,
    pub highlight_current_line: bool,
    pub highlight_brackets: bool,
    pub highlight_occurrences: bool,
    pub always_on_top: bool,
    pub markdown_preview: bool,
    pub indent: Indent,
    pub format_on_save: bool,
    pub restore_session: bool,
    pub live_diagnostics: bool,
    pub update_channel: UpdateChannel,
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub window_width: i32,
    pub window_height: i32,
    pub window_maximized: bool,
    pub recent_files: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        let aids = VisualAids::default();
        let placement = WindowPlacement::default();
        Self {
            theme: ThemeMode::System,
            wrap: false,
            zoom: 100,
            font_family: DEFAULT_FONT_FAMILY.to_string(),
            tab_width: DEFAULT_TAB_WIDTH,
            line_numbers: true,
            syntax_highlight: true,
            show_whitespace: aids.show_whitespace,
            highlight_current_line: aids.highlight_current_line,
            highlight_brackets: aids.highlight_brackets,
            highlight_occurrences: aids.highlight_occurrences,
            always_on_top: false,
            markdown_preview: false,
            indent: Indent::Spaces2,
            format_on_save: false,
            restore_session: true,
            live_diagnostics: false,
            update_channel: UpdateChannel::Stable,
            window_x: placement.x,
            window_y: placement.y,
            window_width: placement.width,
            window_height: placement.height,
            window_maximized: placement.maximized,
            recent_files: Vec::new(),
        }
    }
}

impl Settings {
    pub fn visual_aids(&self) -> VisualAids {
        VisualAids {
            highlight_current_line: self.highlight_current_line,
            show_whitespace: self.show_whitespace,
            highlight_brackets: self.highlight_brackets,
            highlight_occurrences: self.highlight_occurrences,
        }
    }

    #[cfg(test)]
    pub fn window_placement(&self) -> WindowPlacement {
        WindowPlacement {
            x: self.window_x,
            y: self.window_y,
            width: self.window_width,
            height: self.window_height,
            maximized: self.window_maximized,
        }
    }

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

    pub(crate) fn sanitize(&mut self) {
        self.zoom = self.zoom.clamp(50, 250);
        self.font_family = validate_font_family(&self.font_family);
        self.tab_width = clamp_tab_width(self.tab_width);
        self.window_width = self.window_width.clamp(600, 3840);
        self.window_height = self.window_height.clamp(360, 2160);
        if self.window_x.is_none() || self.window_y.is_none() {
            self.window_x = None;
            self.window_y = None;
        }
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
static RESOLVED_DATA_DIR: OnceLock<Option<DataDirResolution>> = OnceLock::new();

#[cfg(not(test))]
pub fn data_dir_resolution() -> Option<&'static DataDirResolution> {
    RESOLVED_DATA_DIR
        .get_or_init(|| {
            let exe_path = std::env::current_exe().ok();
            let exe_dir = exe_path.as_deref().and_then(Path::parent);
            let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
            resolve_writable_data_dir(exe_dir, appdata.as_deref())
        })
        .as_ref()
}

#[cfg(not(test))]
pub fn data_dir() -> Option<PathBuf> {
    data_dir_resolution().map(|r| r.dir.clone())
}

#[cfg(not(test))]
pub fn is_portable() -> bool {
    data_dir_resolution().is_some_and(|r| r.portable)
}

#[cfg(test)]
pub fn is_portable() -> bool {
    false
}

#[cfg(not(test))]
fn settings_path() -> Option<PathBuf> {
    data_dir().map(|dir| crate::session::StoragePaths::under(&dir).settings)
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
            font_family: "Cascadia Mono".into(),
            tab_width: 8,
            line_numbers: false,
            show_whitespace: true,
            highlight_current_line: false,
            highlight_brackets: false,
            highlight_occurrences: false,
            always_on_top: true,
            format_on_save: true,
            window_x: Some(120),
            window_y: Some(80),
            window_width: 1280,
            window_height: 760,
            window_maximized: false,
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
        assert_eq!(
            loaded.visual_aids(),
            VisualAids {
                highlight_current_line: false,
                show_whitespace: true,
                highlight_brackets: false,
                highlight_occurrences: false,
            }
        );
        assert_eq!(
            loaded.window_placement(),
            WindowPlacement {
                x: Some(120),
                y: Some(80),
                width: 1280,
                height: 760,
                maximized: false,
            }
        );
    }

    #[test]
    fn legacy_settings_json_defaults_all_new_fields() {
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
        assert_eq!(loaded.font_family, DEFAULT_FONT_FAMILY);
        assert_eq!(loaded.tab_width, DEFAULT_TAB_WIDTH);
        assert_eq!(loaded.visual_aids(), VisualAids::default());
        assert_eq!(loaded.window_x, None);
        assert_eq!(loaded.window_y, None);
        assert_eq!(loaded.window_width, 980);
        assert_eq!(loaded.window_height, 680);
        assert!(!loaded.window_maximized);
    }

    #[test]
    fn font_family_and_tab_width_are_validated_and_clamped() {
        assert_eq!(validate_font_family("consolas"), "Consolas");
        assert_eq!(validate_font_family("  cascadia code  "), "Cascadia Code");
        assert_eq!(validate_font_family("Courier New"), "Courier New");
        assert_eq!(validate_font_family(""), DEFAULT_FONT_FAMILY);
        assert_eq!(validate_font_family("   "), DEFAULT_FONT_FAMILY);
        assert_eq!(validate_font_family("bad\0font"), DEFAULT_FONT_FAMILY);
        assert_eq!(
            validate_font_family("Unknown Fancy Font"),
            DEFAULT_FONT_FAMILY
        );
        assert_eq!(validate_font_family(&"A".repeat(100)), DEFAULT_FONT_FAMILY);

        assert_eq!(clamp_tab_width(0), 1);
        assert_eq!(clamp_tab_width(1), 1);
        assert_eq!(clamp_tab_width(4), 4);
        assert_eq!(clamp_tab_width(16), 16);
        assert_eq!(clamp_tab_width(255), 16);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let bad_json = r#"{
            "font_family": "not-installed-xyz",
            "tab_width": 99,
            "window_x": 150
        }"#;
        fs::write(&path, bad_json).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.font_family, DEFAULT_FONT_FAMILY);
        assert_eq!(loaded.tab_width, MAX_TAB_WIDTH);
        // Half-specified coordinates are discarded cleanly.
        assert_eq!(loaded.window_x, None);
        assert_eq!(loaded.window_y, None);
    }

    #[test]
    fn portable_mode_path_resolution_with_and_without_marker() {
        let exe_dir = tempfile::tempdir().unwrap();
        let appdata = tempfile::tempdir().unwrap();

        // Without marker: per-user %APPDATA%\Lightpad.
        assert!(!is_portable_marker_present(exe_dir.path()));
        let standard = resolve_data_dir(Some(exe_dir.path()), Some(appdata.path())).unwrap();
        assert!(!standard.portable);
        assert_eq!(standard.dir, appdata.path().join("Lightpad"));
        assert_eq!(standard.fallback_reason, None);

        // With marker: portable <exe_dir>\data.
        fs::write(exe_dir.path().join(PORTABLE_MARKER), b"").unwrap();
        assert!(is_portable_marker_present(exe_dir.path()));
        let portable = resolve_data_dir(Some(exe_dir.path()), Some(appdata.path())).unwrap();
        assert!(portable.portable);
        assert_eq!(portable.dir, exe_dir.path().join(PORTABLE_DATA_DIR));
        assert_eq!(portable.fallback_reason, None);

        // Writable portable directory succeeds without fallback.
        let writable =
            resolve_writable_data_dir(Some(exe_dir.path()), Some(appdata.path())).unwrap();
        assert!(writable.portable);
        assert_eq!(writable.dir, exe_dir.path().join(PORTABLE_DATA_DIR));
        assert_eq!(writable.fallback_reason, None);
        assert!(writable.dir.is_dir());

        // When portable data path is blocked by a regular file, falls back to %APPDATA%\Lightpad.
        let blocked_exe_dir = tempfile::tempdir().unwrap();
        fs::write(blocked_exe_dir.path().join(PORTABLE_MARKER), b"").unwrap();
        fs::write(blocked_exe_dir.path().join(PORTABLE_DATA_DIR), b"blocker").unwrap();
        let fallback =
            resolve_writable_data_dir(Some(blocked_exe_dir.path()), Some(appdata.path())).unwrap();
        assert!(!fallback.portable);
        assert_eq!(fallback.dir, appdata.path().join("Lightpad"));
        assert!(
            fallback
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("not writable"))
        );

        // Without fallback APPDATA, blocked portable mode returns None.
        assert_eq!(
            resolve_writable_data_dir(Some(blocked_exe_dir.path()), None),
            None
        );

        // Missing exe_dir uses APPDATA; missing both returns None.
        let no_exe = resolve_data_dir(None, Some(appdata.path())).unwrap();
        assert!(!no_exe.portable);
        assert_eq!(no_exe.dir, appdata.path().join("Lightpad"));
        assert_eq!(resolve_data_dir(None, None), None);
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
