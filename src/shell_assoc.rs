//! Per-user Windows file-type associations, custom document icons, and Explorer integration.
//!
//! Writes strictly under `HKEY_CURRENT_USER` (no elevation required) using per-language ProgIDs
//! (`Lightpad.<type>`), `OpenWithProgids`, `Applications\<exe>`, and
//! `Software\Lightpad\Capabilities` + `RegisteredApplications` so Lightpad appears cleanly in
//! Windows Settings → Default apps without overwriting any existing user defaults.

use std::{
    mem::size_of,
    path::Path,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HWND},
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WRITE, REG_NONE, REG_OPTION_NON_VOLATILE,
            REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW,
            RegGetValueW, RegOpenKeyExW, RegSetValueExW,
        },
    },
    UI::{
        Shell::{
            Common::ITEMIDLIST, ILCreateFromPathW, ILFree, SHCNE_ASSOCCHANGED, SHCNF_IDLIST,
            SHChangeNotify, SHOpenFolderAndSelectItems, ShellExecuteW,
        },
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};
use windows_sys::w;

use crate::{document::Language, editor::wide};

pub const APP_ICON_ID: u16 = 1;

const APP_NAME: &str = "Lightpad";
const DEFAULT_APP_EXE_NAME: &str = "lightpad.exe";
const APP_DESCRIPTION: &str = "Lightpad — Native Windows Text Editor";
const CONTEXT_MENU_LABEL: &str = "Open with Lightpad";

#[derive(Clone, Copy, Debug)]
struct FileTypeSpec {
    #[cfg_attr(not(test), allow(dead_code))]
    language: Language,
    icon_id: u16,
    prog_id: &'static str,
    friendly_name: &'static str,
    extensions: &'static [&'static str],
}

macro_rules! file_type {
    ($lang:ident, $icon:expr, $prog:expr, $name:expr, [$($ext:expr),+ $(,)?]) => {
        FileTypeSpec {
            language: Language::$lang,
            icon_id: $icon,
            prog_id: $prog,
            friendly_name: $name,
            extensions: &[$($ext),+],
        }
    };
}

const FILE_TYPES: &[FileTypeSpec] = &[
    file_type!(
        Plain,
        101,
        "Lightpad.txt",
        "Text Document",
        [".txt", ".log", ".ini", ".cfg", ".conf", ".env", ".csv"]
    ),
    file_type!(
        Markdown,
        102,
        "Lightpad.md",
        "Markdown Document",
        [".md", ".markdown"]
    ),
    file_type!(Json, 103, "Lightpad.json", "JSON File", [".json"]),
    file_type!(
        Jsonc,
        104,
        "Lightpad.jsonc",
        "JSON with Comments File",
        [".jsonc"]
    ),
    file_type!(Xml, 105, "Lightpad.xml", "XML Document", [".xml", ".svg"]),
    file_type!(
        Html,
        106,
        "Lightpad.html",
        "HTML Document",
        [".html", ".htm"]
    ),
    file_type!(Css, 107, "Lightpad.css", "CSS Stylesheet", [".css"]),
    file_type!(
        JavaScript,
        108,
        "Lightpad.js",
        "JavaScript File",
        [".js", ".jsx", ".mjs", ".cjs"]
    ),
    file_type!(
        TypeScript,
        109,
        "Lightpad.ts",
        "TypeScript File",
        [".ts", ".tsx", ".mts", ".cts"]
    ),
    file_type!(Rust, 110, "Lightpad.rs", "Rust Source File", [".rs"]),
    file_type!(Python, 111, "Lightpad.py", "Python Script", [".py"]),
    file_type!(
        Toml,
        112,
        "Lightpad.toml",
        "TOML Configuration File",
        [".toml"]
    ),
    file_type!(
        Yaml,
        113,
        "Lightpad.yaml",
        "YAML Document",
        [".yaml", ".yml"]
    ),
    file_type!(
        Shell,
        114,
        "Lightpad.sh",
        "Shell Script",
        [".sh", ".bash", ".zsh"]
    ),
    file_type!(Sql, 115, "Lightpad.sql", "SQL Script", [".sql"]),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrationState {
    Unregistered,
    RegisteredCurrent,
    RegisteredElsewhere(String),
}

#[derive(Clone, Copy)]
struct RegRoots<'a> {
    classes_root: &'a str,
    capabilities_key: &'a str,
    registered_apps_key: &'a str,
    notify_shell: bool,
}

const LIVE_ROOTS: RegRoots<'static> = RegRoots {
    classes_root: r"Software\Classes",
    capabilities_key: r"Software\Lightpad\Capabilities",
    registered_apps_key: r"Software\RegisteredApplications",
    notify_shell: true,
};

#[cfg(test)]
fn spec_for(language: Language) -> &'static FileTypeSpec {
    FILE_TYPES
        .iter()
        .find(|spec| spec.language == language)
        .unwrap_or(&FILE_TYPES[0])
}

pub fn registration_state(current_exe: &Path) -> RegistrationState {
    registration_state_in(LIVE_ROOTS, current_exe)
}

pub fn is_context_menu_enabled() -> bool {
    context_menu_exe_in(LIVE_ROOTS).is_some()
}

pub fn register_file_types(exe_path: &Path) -> Result<(), String> {
    register_file_types_in(LIVE_ROOTS, exe_path)
}

pub fn unregister_file_types() -> Result<(), String> {
    unregister_file_types_in(LIVE_ROOTS)
}

pub fn set_context_menu(enabled: bool, exe_path: &Path) -> Result<(), String> {
    set_context_menu_in(LIVE_ROOTS, enabled, exe_path)
}

/// Selects a file in its Explorer folder, and returns whether that worked. Needs a thread of its
/// own, because it initialises COM and a dead share can take minutes.
pub fn reveal_in_explorer(path: &Path) -> bool {
    unsafe {
        if CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) < 0 {
            return false;
        }
        let item = shell_item(path);
        let shown = !item.is_null() && {
            // With no child items, the item itself is selected in its parent folder.
            let result = SHOpenFolderAndSelectItems(item, 0, null(), 0);
            ILFree(item);
            result >= 0
        };
        CoUninitialize();
        shown
    }
}

/// Strips Windows verbatim path prefixes (`\\?\UNC\` -> `\\`, `\\?\` -> ``).
fn strip_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    }
}

/// The shell's name for an existing file, or null. Free it with `ILFree`.
fn shell_item(path: &Path) -> *mut ITEMIDLIST {
    // The shell does not accept forward slashes or `\\?\` verbatim prefixes.
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = strip_verbatim_prefix(&path);
    unsafe { ILCreateFromPathW(wide(&cleaned).as_ptr()) }
}

pub fn open_default_apps_settings(hwnd: HWND) -> bool {
    [
        "ms-settings:defaultapps?registeredAppUser=Lightpad",
        "ms-settings:defaultapps",
    ]
    .into_iter()
    .any(|uri| {
        let uri_w = wide(uri);
        (unsafe {
            ShellExecuteW(
                hwnd,
                w!("open"),
                uri_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as usize)
            > 32
    })
}

/// Runs moved-EXE registration healing on a background thread so disconnected network shares
/// never block startup first paint.
#[cfg_attr(any(test, debug_assertions), allow(dead_code))]
pub fn heal_registration_if_moved(current_exe: &Path) {
    let exe = current_exe.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("lightpad-heal-assoc".into())
        .spawn(move || {
            heal_registration_if_moved_in(LIVE_ROOTS, &exe);
        });
}

fn heal_registration_if_moved_in(roots: RegRoots<'_>, current_exe: &Path) {
    let silent = RegRoots {
        notify_shell: false,
        ..roots
    };
    let mut healed = false;
    if let RegistrationState::RegisteredElsewhere(old_exe) =
        registration_state_in(roots, current_exe)
    {
        if !Path::new(&old_exe).exists() && register_file_types_in(silent, current_exe).is_ok() {
            let old_app_key = applications_key(roots.classes_root, Path::new(&old_exe));
            let new_app_key = applications_key(roots.classes_root, current_exe);
            if !old_app_key.eq_ignore_ascii_case(&new_app_key) {
                let _ = delete_tree_if_exists(&old_app_key);
            }
            healed = true;
        }
    }
    if let Some(old_ctx_exe) = context_menu_exe_in(roots) {
        let current = strip_verbatim_prefix(current_exe);
        if !old_ctx_exe.eq_ignore_ascii_case(&current)
            && !Path::new(&old_ctx_exe).exists()
            && set_context_menu_in(silent, true, current_exe).is_ok()
        {
            healed = true;
        }
    }
    if healed && roots.notify_shell {
        notify_assoc_changed();
    }
}

fn registered_exe_in(roots: RegRoots<'_>) -> Option<String> {
    let cmd_key = format!(r"{}\Lightpad.txt\shell\open\command", roots.classes_root);
    let cmd = read_sz(&cmd_key, None)?;
    extract_exe_from_command(&cmd)
}

fn registration_state_in(roots: RegRoots<'_>, current_exe: &Path) -> RegistrationState {
    let reg_cap = read_sz(roots.registered_apps_key, Some(APP_NAME));
    if reg_cap.as_deref() != Some(roots.capabilities_key) {
        return RegistrationState::Unregistered;
    }
    let Some(registered_exe) = registered_exe_in(roots) else {
        return RegistrationState::Unregistered;
    };
    let current = strip_verbatim_prefix(current_exe);
    if registered_exe.eq_ignore_ascii_case(&current) {
        RegistrationState::RegisteredCurrent
    } else {
        RegistrationState::RegisteredElsewhere(registered_exe)
    }
}

fn context_menu_exe_in(roots: RegRoots<'_>) -> Option<String> {
    let cmd_key = format!(r"{}\*\shell\OpenWithLightpad\command", roots.classes_root);
    let cmd = read_sz(&cmd_key, None)?;
    extract_exe_from_command(&cmd)
}

fn register_file_types_in(roots: RegRoots<'_>, exe_path: &Path) -> Result<(), String> {
    let previous_exe = registered_exe_in(roots);
    let exe = strip_verbatim_prefix(exe_path);
    let open_command = open_command_for(&exe);
    let app_icon = icon_ref(&exe, APP_ICON_ID);

    for spec in FILE_TYPES {
        let prog_key = format!(r"{}\{}", roots.classes_root, spec.prog_id);
        write_sz(&prog_key, None, spec.friendly_name)?;
        write_sz(
            &format!(r"{prog_key}\DefaultIcon"),
            None,
            &icon_ref(&exe, spec.icon_id),
        )?;
        write_sz(
            &format!(r"{prog_key}\shell\open\command"),
            None,
            &open_command,
        )?;
        let app_subkey = format!(r"{prog_key}\Application");
        let app_key = create_key(&app_subkey)?;
        app_key.set_sz(Some("ApplicationName"), APP_NAME)?;
        app_key.set_sz(Some("ApplicationIcon"), &app_icon)?;

        for ext in spec.extensions {
            let open_with_key = format!(r"{}\{ext}\OpenWithProgids", roots.classes_root);
            write_none(&open_with_key, Some(spec.prog_id))?;
        }
    }

    let app_exe_key = applications_key(roots.classes_root, exe_path);
    if let Some(prev) = previous_exe {
        let prev_key = applications_key(roots.classes_root, Path::new(&prev));
        if !prev_key.eq_ignore_ascii_case(&app_exe_key) {
            let _ = delete_tree_if_exists(&prev_key);
        }
    }
    write_sz(&app_exe_key, Some("FriendlyAppName"), APP_NAME)?;
    write_sz(&format!(r"{app_exe_key}\DefaultIcon"), None, &app_icon)?;
    write_sz(
        &format!(r"{app_exe_key}\shell\open\command"),
        None,
        &open_command,
    )?;
    let supported_types_key = format!(r"{app_exe_key}\SupportedTypes");
    let supported_types = create_key(&supported_types_key)?;
    for spec in FILE_TYPES {
        for ext in spec.extensions {
            supported_types.set_sz(Some(ext), "")?;
        }
    }

    let capabilities = create_key(roots.capabilities_key)?;
    capabilities.set_sz(Some("ApplicationName"), APP_NAME)?;
    capabilities.set_sz(Some("ApplicationDescription"), APP_DESCRIPTION)?;
    capabilities.set_sz(Some("ApplicationIcon"), &app_icon)?;
    let file_assocs_key = format!(r"{}\FileAssociations", roots.capabilities_key);
    let file_assocs = create_key(&file_assocs_key)?;
    for spec in FILE_TYPES {
        for ext in spec.extensions {
            file_assocs.set_sz(Some(ext), spec.prog_id)?;
        }
    }

    write_sz(
        roots.registered_apps_key,
        Some(APP_NAME),
        roots.capabilities_key,
    )?;

    if roots.notify_shell {
        notify_assoc_changed();
    }
    Ok(())
}

fn unregister_file_types_in(roots: RegRoots<'_>) -> Result<(), String> {
    let registered_exe = registered_exe_in(roots);
    delete_value_if_exists(roots.registered_apps_key, Some(APP_NAME))?;
    delete_tree_if_exists(roots.capabilities_key)?;
    if let Some(exe) = registered_exe.as_deref() {
        delete_tree_if_exists(&applications_key(roots.classes_root, Path::new(exe)))?;
    }
    let default_key = format!(
        r"{}\Applications\{DEFAULT_APP_EXE_NAME}",
        roots.classes_root
    );
    delete_tree_if_exists(&default_key)?;

    for spec in FILE_TYPES {
        for ext in spec.extensions {
            let open_with_key = format!(r"{}\{ext}\OpenWithProgids", roots.classes_root);
            delete_value_if_exists(&open_with_key, Some(spec.prog_id))?;
        }
        let prog_key = format!(r"{}\{}", roots.classes_root, spec.prog_id);
        delete_tree_if_exists(&prog_key)?;
    }

    if roots.notify_shell {
        notify_assoc_changed();
    }
    Ok(())
}

fn set_context_menu_in(roots: RegRoots<'_>, enabled: bool, exe_path: &Path) -> Result<(), String> {
    let verb_key = format!(r"{}\*\shell\OpenWithLightpad", roots.classes_root);
    if enabled {
        let exe = strip_verbatim_prefix(exe_path);
        let verb = create_key(&verb_key)?;
        verb.set_sz(None, CONTEXT_MENU_LABEL)?;
        verb.set_sz(Some("Icon"), &icon_ref(&exe, APP_ICON_ID))?;
        write_sz(
            &format!(r"{verb_key}\command"),
            None,
            &open_command_for(&exe),
        )?;
    } else {
        delete_tree_if_exists(&verb_key)?;
    }
    if roots.notify_shell {
        notify_assoc_changed();
    }
    Ok(())
}

fn notify_assoc_changed() {
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null());
    }
}

/// Derives the lowercase executable name for `Applications\<exe>`, falling back to
/// `lightpad.exe` when `exe_path` has no file name.
fn applications_exe_name(exe_path: &Path) -> String {
    let cleaned = strip_verbatim_prefix(exe_path);
    Path::new(&cleaned)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| DEFAULT_APP_EXE_NAME.to_owned(), str::to_ascii_lowercase)
}

fn applications_key(classes_root: &str, exe_path: &Path) -> String {
    format!(
        r"{classes_root}\Applications\{}",
        applications_exe_name(exe_path)
    )
}

fn open_command_for(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

fn icon_ref(exe: &str, icon_id: u16) -> String {
    format!("\"{exe}\",-{icon_id}")
}

fn extract_exe_from_command(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = &rest[..end];
        if exe.is_empty() {
            None
        } else {
            Some(exe.to_owned())
        }
    } else {
        trimmed.split_whitespace().next().map(str::to_owned)
    }
}

struct RegKey<'a> {
    handle: HKEY,
    subkey: &'a str,
}

impl Drop for RegKey<'_> {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                RegCloseKey(self.handle);
            }
        }
    }
}

fn create_key(subkey: &str) -> Result<RegKey<'_>, String> {
    let subkey_w = wide(subkey);
    let mut handle: HKEY = null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut handle,
            null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to open or create registry key '{subkey}' (error {status})."
        ));
    }
    Ok(RegKey { handle, subkey })
}

impl RegKey<'_> {
    fn set_raw(
        &self,
        value_name: Option<&str>,
        kind: u32,
        bytes: &[u8],
        noun: &str,
    ) -> Result<(), String> {
        let name_w = value_name.map(wide);
        let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
        let data_ptr = if bytes.is_empty() {
            null()
        } else {
            bytes.as_ptr()
        };
        let status =
            unsafe { RegSetValueExW(self.handle, name_ptr, 0, kind, data_ptr, bytes.len() as u32) };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "Failed to write registry {noun} in '{}' (error {status}).",
                self.subkey
            ));
        }
        Ok(())
    }

    fn set_sz(&self, value_name: Option<&str>, data: &str) -> Result<(), String> {
        let data_w = wide(data);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                data_w.as_ptr().cast::<u8>(),
                data_w.len() * size_of::<u16>(),
            )
        };
        self.set_raw(value_name, REG_SZ, bytes, "value")
    }

    fn set_none(&self, value_name: Option<&str>) -> Result<(), String> {
        self.set_raw(value_name, REG_NONE, &[], "marker")
    }
}

fn write_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
    create_key(subkey)?.set_sz(value_name, data)
}

fn write_none(subkey: &str, value_name: Option<&str>) -> Result<(), String> {
    create_key(subkey)?.set_none(value_name)
}

fn read_sz(subkey: &str, value_name: Option<&str>) -> Option<String> {
    let subkey_w = wide(subkey);
    let name_w = value_name.map(wide);
    let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
    let mut size: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            name_ptr,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || size < size_of::<u16>() as u32 {
        return None;
    }
    let len_u16 = (size as usize).div_ceil(size_of::<u16>());
    let mut buf = vec![0u16; len_u16];
    let mut actual_size = (buf.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            name_ptr,
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut actual_size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let chars = (actual_size as usize) / size_of::<u16>();
    let end = buf[..chars.min(buf.len())]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(chars.min(buf.len()));
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn delete_value_if_exists(subkey: &str, value_name: Option<&str>) -> Result<(), String> {
    let subkey_w = wide(subkey);
    let mut handle: HKEY = null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut handle,
        )
    };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to open registry key '{subkey}' for cleanup (error {status})."
        ));
    }
    let guard = RegKey { handle, subkey };
    let name_w = value_name.map(wide);
    let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
    let del_status = unsafe { RegDeleteValueW(guard.handle, name_ptr) };
    if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "Failed to remove registry value in '{subkey}' (error {del_status})."
        ));
    }
    Ok(())
}

fn delete_tree_if_exists(subkey: &str) -> Result<(), String> {
    let subkey_w = wide(subkey);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    Err(format!(
        "Failed to remove registry key '{subkey}' (error {status})."
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use super::*;

    struct TestSubtree {
        base: String,
        classes_root: String,
        capabilities_key: String,
        registered_apps_key: String,
    }

    impl TestSubtree {
        fn new(name: &str) -> Self {
            let pid = std::process::id();
            let base = format!(r"Software\Lightpad_UnitTest_{pid}_{name}");
            let _ = delete_tree_if_exists(&base);
            Self {
                classes_root: format!(r"{base}\Classes"),
                capabilities_key: format!(r"{base}\Lightpad\Capabilities"),
                registered_apps_key: format!(r"{base}\RegisteredApplications"),
                base,
            }
        }

        fn roots(&self) -> RegRoots<'_> {
            RegRoots {
                classes_root: &self.classes_root,
                capabilities_key: &self.capabilities_key,
                registered_apps_key: &self.registered_apps_key,
                notify_shell: false,
            }
        }
    }

    impl Drop for TestSubtree {
        fn drop(&mut self) {
            let _ = delete_tree_if_exists(&self.base);
        }
    }

    #[test]
    fn specs_cover_all_languages_with_unique_ids_progids_and_extensions() {
        let mut icon_ids = HashSet::new();
        let mut prog_ids = HashSet::new();
        let mut exts = HashSet::new();

        assert_eq!(FILE_TYPES.len(), 15);
        for spec in FILE_TYPES {
            assert!(
                (101..=115).contains(&spec.icon_id),
                "unexpected icon id {}",
                spec.icon_id
            );
            assert!(
                icon_ids.insert(spec.icon_id),
                "duplicate icon id {}",
                spec.icon_id
            );
            assert!(
                prog_ids.insert(spec.prog_id),
                "duplicate prog_id {}",
                spec.prog_id
            );
            assert!(spec.prog_id.starts_with("Lightpad."));
            assert!(!spec.extensions.is_empty());
            for &ext in spec.extensions {
                assert!(ext.starts_with('.'));
                assert!(exts.insert(ext), "duplicate extension {ext}");
                let detected = Language::detect(Path::new(&format!("sample{ext}")));
                assert_eq!(
                    detected, spec.language,
                    "Language::detect mismatch for {ext}"
                );
            }
        }
        assert_eq!(spec_for(Language::Json).icon_id, 103);
        assert_eq!(spec_for(Language::Rust).prog_id, "Lightpad.rs");
    }

    #[test]
    fn path_and_command_helpers_handle_unc_prefix_and_spaces() {
        let real = Path::new(r"\\?\C:\Program Files\Lightpad App\lightpad.exe");
        let clean = strip_verbatim_prefix(real);
        assert_eq!(clean, r"C:\Program Files\Lightpad App\lightpad.exe");

        let cmd = open_command_for(&clean);
        assert_eq!(cmd, r#""C:\Program Files\Lightpad App\lightpad.exe" "%1""#);
        assert_eq!(
            extract_exe_from_command(&cmd).as_deref(),
            Some(clean.as_str())
        );

        assert_eq!(
            icon_ref(&clean, 103),
            r#""C:\Program Files\Lightpad App\lightpad.exe",-103"#
        );
    }

    #[test]
    fn registry_roundtrip_register_heal_context_menu_and_unregister() {
        let subtree = TestSubtree::new("roundtrip");
        let roots = subtree.roots();
        let exe1 = PathBuf::from(r"C:\NonExistent_Lightpad_Old\lightpad.exe");
        let exe2 = PathBuf::from(r"C:\Apps With Spaces\lightpad.exe");

        assert_eq!(
            registration_state_in(roots, &exe1),
            RegistrationState::Unregistered
        );
        assert!(context_menu_exe_in(roots).is_none());

        register_file_types_in(roots, &exe1).expect("register should succeed");
        assert_eq!(
            registration_state_in(roots, &exe1),
            RegistrationState::RegisteredCurrent
        );
        assert_eq!(
            registration_state_in(roots, &exe2),
            RegistrationState::RegisteredElsewhere(strip_verbatim_prefix(&exe1))
        );

        let json_icon = read_sz(
            &format!(r"{}\Lightpad.json\DefaultIcon", roots.classes_root),
            None,
        );
        assert_eq!(
            json_icon.as_deref(),
            Some(r#""C:\NonExistent_Lightpad_Old\lightpad.exe",-103"#)
        );
        let json_cap = read_sz(
            &format!(r"{}\FileAssociations", roots.capabilities_key),
            Some(".json"),
        );
        assert_eq!(json_cap.as_deref(), Some("Lightpad.json"));

        set_context_menu_in(roots, true, &exe1).expect("enable context menu");
        assert_eq!(
            context_menu_exe_in(roots).as_deref(),
            Some(r"C:\NonExistent_Lightpad_Old\lightpad.exe")
        );

        // Old exe does not exist on disk -> healing updates both registration and context menu.
        heal_registration_if_moved_in(roots, &exe2);
        assert_eq!(
            registration_state_in(roots, &exe2),
            RegistrationState::RegisteredCurrent
        );
        assert_eq!(
            context_menu_exe_in(roots).as_deref(),
            Some(r"C:\Apps With Spaces\lightpad.exe")
        );

        set_context_menu_in(roots, false, &exe2).expect("disable context menu");
        assert!(context_menu_exe_in(roots).is_none());

        unregister_file_types_in(roots).expect("unregister should succeed");
        assert_eq!(
            registration_state_in(roots, &exe2),
            RegistrationState::Unregistered
        );
        // Idempotent second unregister
        unregister_file_types_in(roots).expect("second unregister should succeed");
    }

    #[test]
    fn bl065_shell_items_name_the_file_whatever_its_path_contains() {
        use windows_sys::Win32::UI::Shell::SHGetPathFromIDListW;
        let dir = tempfile::tempdir().unwrap();
        let hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
        let resolve = |path: &Path| unsafe {
            let item = shell_item(path);
            let mut found = [0u16; 260];
            let ok = !item.is_null() && SHGetPathFromIDListW(item, found.as_mut_ptr()) != 0;
            ILFree(item);
            let len = found.iter().position(|&unit| unit == 0).unwrap();
            ok.then(|| PathBuf::from(String::from_utf16_lossy(&found[..len])))
        };
        let mut bad = Vec::new();
        for name in [
            "plain.txt",
            "two words.txt",
            "a, b,c.txt",
            "%TEMP% & (x) ^=;'.txt",
            "/select,x.txt",
            "данные 😀.txt",
        ] {
            let path = dir.path().join("sub dir, x").join(name.replace('/', ""));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            let slashes = PathBuf::from(path.to_string_lossy().replace('\\', "/"));
            let real = std::fs::canonicalize(&path).unwrap();
            for given in [&path, &slashes, &real] {
                let found = resolve(given);
                let same = found
                    .as_ref()
                    .and_then(|found| std::fs::canonicalize(found).ok())
                    == Some(real.clone());
                if !same {
                    bad.push((given.clone(), found));
                }
            }
        }
        let missing = resolve(&dir.path().join("missing.txt"));
        if hr >= 0 {
            unsafe { CoUninitialize() };
        }
        assert_eq!(bad, []);
        assert_eq!(missing, None);
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\lightpad.exe")),
            r"\\server\share\lightpad.exe"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Apps\lightpad.exe")),
            r"C:\Apps\lightpad.exe"
        );
    }

    #[test]
    fn applications_key_derives_exe_name_and_handles_rename_roundtrip() {
        assert_eq!(
            applications_exe_name(Path::new(r"C:\Apps\Lightpad.exe")),
            "lightpad.exe"
        );
        assert_eq!(
            applications_exe_name(Path::new(r"\\?\C:\Tools\Lightpad-Portable.EXE")),
            "lightpad-portable.exe"
        );
        assert_eq!(
            applications_exe_name(Path::new(r"\\?\UNC\server\share\MyPad.exe")),
            "mypad.exe"
        );
        assert_eq!(applications_exe_name(Path::new("")), "lightpad.exe");
        assert_eq!(applications_exe_name(Path::new(r"C:\")), "lightpad.exe");

        let subtree = TestSubtree::new("renamed_exe");
        let roots = subtree.roots();
        let custom1 = PathBuf::from(r"C:\NonExistent_Custom1\custom-lightpad.exe");
        let custom2 = PathBuf::from(r"C:\NonExistent_Custom2\RenamedPad.exe");

        register_file_types_in(roots, &custom1).expect("register custom1");
        assert_eq!(
            read_sz(
                &format!(r"{}\Applications\custom-lightpad.exe", roots.classes_root),
                Some("FriendlyAppName")
            )
            .as_deref(),
            Some(APP_NAME)
        );
        assert!(
            read_sz(
                &format!(r"{}\Applications\lightpad.exe", roots.classes_root),
                Some("FriendlyAppName")
            )
            .is_none()
        );

        heal_registration_if_moved_in(roots, &custom2);
        assert!(
            read_sz(
                &format!(r"{}\Applications\custom-lightpad.exe", roots.classes_root),
                Some("FriendlyAppName")
            )
            .is_none()
        );
        assert_eq!(
            read_sz(
                &format!(r"{}\Applications\renamedpad.exe", roots.classes_root),
                Some("FriendlyAppName")
            )
            .as_deref(),
            Some(APP_NAME)
        );

        unregister_file_types_in(roots).expect("unregister renamed");
        assert!(
            read_sz(
                &format!(r"{}\Applications\renamedpad.exe", roots.classes_root),
                Some("FriendlyAppName")
            )
            .is_none()
        );
    }
}
