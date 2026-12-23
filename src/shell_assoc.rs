//! Per-user Windows file-type associations, custom document icons, and Explorer integration.
//!
//! Writes strictly under `HKEY_CURRENT_USER` (no elevation required) using per-language ProgIDs
//! (`Lightpad.<type>`), `OpenWithProgids`, `Applications\lightpad.exe`, and
//! `Software\Lightpad\Capabilities` + `RegisteredApplications` so Lightpad appears cleanly in
//! Windows Settings → Default apps without overwriting any existing user defaults.

use std::{
    mem::size_of,
    path::{Path, PathBuf},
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
const APP_DESCRIPTION: &str = "Lightpad — Native Windows Text Editor";
const CONTEXT_MENU_LABEL: &str = "Open with Lightpad";

#[derive(Clone, Copy, Debug)]
pub struct FileTypeSpec {
    #[cfg_attr(not(test), allow(dead_code))]
    pub language: Language,
    pub icon_id: u16,
    pub prog_id: &'static str,
    pub friendly_name: &'static str,
    pub extensions: &'static [&'static str],
}

pub const FILE_TYPES: &[FileTypeSpec] = &[
    FileTypeSpec {
        language: Language::Plain,
        icon_id: 101,
        prog_id: "Lightpad.txt",
        friendly_name: "Text Document",
        extensions: &[".txt", ".log", ".ini", ".cfg", ".conf", ".env", ".csv"],
    },
    FileTypeSpec {
        language: Language::Markdown,
        icon_id: 102,
        prog_id: "Lightpad.md",
        friendly_name: "Markdown Document",
        extensions: &[".md", ".markdown"],
    },
    FileTypeSpec {
        language: Language::Json,
        icon_id: 103,
        prog_id: "Lightpad.json",
        friendly_name: "JSON File",
        extensions: &[".json"],
    },
    FileTypeSpec {
        language: Language::Jsonc,
        icon_id: 104,
        prog_id: "Lightpad.jsonc",
        friendly_name: "JSON with Comments File",
        extensions: &[".jsonc"],
    },
    FileTypeSpec {
        language: Language::Xml,
        icon_id: 105,
        prog_id: "Lightpad.xml",
        friendly_name: "XML Document",
        extensions: &[".xml", ".svg"],
    },
    FileTypeSpec {
        language: Language::Html,
        icon_id: 106,
        prog_id: "Lightpad.html",
        friendly_name: "HTML Document",
        extensions: &[".html", ".htm"],
    },
    FileTypeSpec {
        language: Language::Css,
        icon_id: 107,
        prog_id: "Lightpad.css",
        friendly_name: "CSS Stylesheet",
        extensions: &[".css"],
    },
    FileTypeSpec {
        language: Language::JavaScript,
        icon_id: 108,
        prog_id: "Lightpad.js",
        friendly_name: "JavaScript File",
        extensions: &[".js", ".jsx", ".mjs", ".cjs"],
    },
    FileTypeSpec {
        language: Language::TypeScript,
        icon_id: 109,
        prog_id: "Lightpad.ts",
        friendly_name: "TypeScript File",
        extensions: &[".ts", ".tsx", ".mts", ".cts"],
    },
    FileTypeSpec {
        language: Language::Rust,
        icon_id: 110,
        prog_id: "Lightpad.rs",
        friendly_name: "Rust Source File",
        extensions: &[".rs"],
    },
    FileTypeSpec {
        language: Language::Python,
        icon_id: 111,
        prog_id: "Lightpad.py",
        friendly_name: "Python Script",
        extensions: &[".py"],
    },
    FileTypeSpec {
        language: Language::Toml,
        icon_id: 112,
        prog_id: "Lightpad.toml",
        friendly_name: "TOML Configuration File",
        extensions: &[".toml"],
    },
    FileTypeSpec {
        language: Language::Yaml,
        icon_id: 113,
        prog_id: "Lightpad.yaml",
        friendly_name: "YAML Document",
        extensions: &[".yaml", ".yml"],
    },
    FileTypeSpec {
        language: Language::Shell,
        icon_id: 114,
        prog_id: "Lightpad.sh",
        friendly_name: "Shell Script",
        extensions: &[".sh", ".bash", ".zsh"],
    },
    FileTypeSpec {
        language: Language::Sql,
        icon_id: 115,
        prog_id: "Lightpad.sql",
        friendly_name: "SQL Script",
        extensions: &[".sql"],
    },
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
pub fn spec_for(language: Language) -> &'static FileTypeSpec {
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

/// The shell's name for an existing file, or null. Free it with `ILFree`.
fn shell_item(path: &Path) -> *mut ITEMIDLIST {
    // The shell does not accept forward slashes.
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    // Nor the `\\?\` form of a path.
    let text = path.to_string_lossy();
    let path = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    };
    unsafe { ILCreateFromPathW(wide(path).as_ptr()) }
}

pub fn open_default_apps_settings(hwnd: HWND) -> bool {
    let deep_uri = wide("ms-settings:defaultapps?registeredAppUser=Lightpad");
    let res = unsafe {
        ShellExecuteW(
            hwnd,
            w!("open"),
            deep_uri.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if res > 32 {
        return true;
    }
    let fallback_uri = wide("ms-settings:defaultapps");
    let fallback_res = unsafe {
        ShellExecuteW(
            hwnd,
            w!("open"),
            fallback_uri.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    fallback_res > 32
}

#[cfg_attr(any(test, debug_assertions), allow(dead_code))]
pub fn heal_registration_if_moved(current_exe: &Path) {
    heal_registration_if_moved_in(LIVE_ROOTS, current_exe);
}

fn heal_registration_if_moved_in(roots: RegRoots<'_>, current_exe: &Path) {
    if let RegistrationState::RegisteredElsewhere(old_exe) =
        registration_state_in(roots, current_exe)
    {
        if !Path::new(&old_exe).exists() {
            let _ = register_file_types_in(roots, current_exe);
        }
    }
    if let Some(old_ctx_exe) = context_menu_exe_in(roots) {
        let current = clean_exe_path(current_exe);
        if !old_ctx_exe.eq_ignore_ascii_case(&current) && !Path::new(&old_ctx_exe).exists() {
            let _ = set_context_menu_in(roots, true, current_exe);
        }
    }
}

fn registration_state_in(roots: RegRoots<'_>, current_exe: &Path) -> RegistrationState {
    let reg_cap = read_sz(HKEY_CURRENT_USER, roots.registered_apps_key, Some(APP_NAME));
    if reg_cap.as_deref() != Some(roots.capabilities_key) {
        return RegistrationState::Unregistered;
    }
    let cmd_key = format!(r"{}\Lightpad.txt\shell\open\command", roots.classes_root);
    let Some(cmd) = read_sz(HKEY_CURRENT_USER, &cmd_key, None) else {
        return RegistrationState::Unregistered;
    };
    let Some(registered_exe) = extract_exe_from_command(&cmd) else {
        return RegistrationState::Unregistered;
    };
    let current = clean_exe_path(current_exe);
    if registered_exe.eq_ignore_ascii_case(&current) {
        RegistrationState::RegisteredCurrent
    } else {
        RegistrationState::RegisteredElsewhere(registered_exe)
    }
}

fn context_menu_exe_in(roots: RegRoots<'_>) -> Option<String> {
    let cmd_key = format!(r"{}\*\shell\OpenWithLightpad\command", roots.classes_root);
    let cmd = read_sz(HKEY_CURRENT_USER, &cmd_key, None)?;
    extract_exe_from_command(&cmd)
}

fn register_file_types_in(roots: RegRoots<'_>, exe_path: &Path) -> Result<(), String> {
    let exe = clean_exe_path(exe_path);
    let open_command = open_command_for(&exe);
    let app_icon = icon_ref(&exe, APP_ICON_ID);

    for spec in FILE_TYPES {
        let prog_key = format!(r"{}\{}", roots.classes_root, spec.prog_id);
        write_sz(HKEY_CURRENT_USER, &prog_key, None, spec.friendly_name)?;
        write_sz(
            HKEY_CURRENT_USER,
            &format!(r"{prog_key}\DefaultIcon"),
            None,
            &icon_ref(&exe, spec.icon_id),
        )?;
        write_sz(
            HKEY_CURRENT_USER,
            &format!(r"{prog_key}\shell\open\command"),
            None,
            &open_command,
        )?;
        let app_subkey = format!(r"{prog_key}\Application");
        write_sz(
            HKEY_CURRENT_USER,
            &app_subkey,
            Some("ApplicationName"),
            APP_NAME,
        )?;
        write_sz(
            HKEY_CURRENT_USER,
            &app_subkey,
            Some("ApplicationIcon"),
            &app_icon,
        )?;

        for ext in spec.extensions {
            let open_with_key = format!(r"{}\{ext}\OpenWithProgids", roots.classes_root);
            write_none(HKEY_CURRENT_USER, &open_with_key, Some(spec.prog_id))?;
        }
    }

    let app_exe_key = format!(r"{}\Applications\lightpad.exe", roots.classes_root);
    write_sz(
        HKEY_CURRENT_USER,
        &app_exe_key,
        Some("FriendlyAppName"),
        APP_NAME,
    )?;
    write_sz(
        HKEY_CURRENT_USER,
        &format!(r"{app_exe_key}\DefaultIcon"),
        None,
        &app_icon,
    )?;
    write_sz(
        HKEY_CURRENT_USER,
        &format!(r"{app_exe_key}\shell\open\command"),
        None,
        &open_command,
    )?;
    let supported_types_key = format!(r"{app_exe_key}\SupportedTypes");
    for spec in FILE_TYPES {
        for ext in spec.extensions {
            write_sz(HKEY_CURRENT_USER, &supported_types_key, Some(ext), "")?;
        }
    }

    write_sz(
        HKEY_CURRENT_USER,
        roots.capabilities_key,
        Some("ApplicationName"),
        APP_NAME,
    )?;
    write_sz(
        HKEY_CURRENT_USER,
        roots.capabilities_key,
        Some("ApplicationDescription"),
        APP_DESCRIPTION,
    )?;
    write_sz(
        HKEY_CURRENT_USER,
        roots.capabilities_key,
        Some("ApplicationIcon"),
        &app_icon,
    )?;
    let file_assocs_key = format!(r"{}\FileAssociations", roots.capabilities_key);
    for spec in FILE_TYPES {
        for ext in spec.extensions {
            write_sz(HKEY_CURRENT_USER, &file_assocs_key, Some(ext), spec.prog_id)?;
        }
    }

    write_sz(
        HKEY_CURRENT_USER,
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
    delete_value_if_exists(HKEY_CURRENT_USER, roots.registered_apps_key, Some(APP_NAME))?;
    delete_tree_if_exists(HKEY_CURRENT_USER, roots.capabilities_key)?;
    delete_tree_if_exists(
        HKEY_CURRENT_USER,
        &format!(r"{}\Applications\lightpad.exe", roots.classes_root),
    )?;

    for spec in FILE_TYPES {
        for ext in spec.extensions {
            let open_with_key = format!(r"{}\{ext}\OpenWithProgids", roots.classes_root);
            delete_value_if_exists(HKEY_CURRENT_USER, &open_with_key, Some(spec.prog_id))?;
        }
        let prog_key = format!(r"{}\{}", roots.classes_root, spec.prog_id);
        delete_tree_if_exists(HKEY_CURRENT_USER, &prog_key)?;
    }

    if roots.notify_shell {
        notify_assoc_changed();
    }
    Ok(())
}

fn set_context_menu_in(roots: RegRoots<'_>, enabled: bool, exe_path: &Path) -> Result<(), String> {
    let verb_key = format!(r"{}\*\shell\OpenWithLightpad", roots.classes_root);
    if enabled {
        let exe = clean_exe_path(exe_path);
        write_sz(HKEY_CURRENT_USER, &verb_key, None, CONTEXT_MENU_LABEL)?;
        write_sz(
            HKEY_CURRENT_USER,
            &verb_key,
            Some("Icon"),
            &icon_ref(&exe, APP_ICON_ID),
        )?;
        write_sz(
            HKEY_CURRENT_USER,
            &format!(r"{verb_key}\command"),
            None,
            &open_command_for(&exe),
        )?;
    } else {
        delete_tree_if_exists(HKEY_CURRENT_USER, &verb_key)?;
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

fn clean_exe_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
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

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

fn create_key(root: HKEY, subkey: &str) -> Result<RegKeyGuard, String> {
    let subkey_w = wide(subkey);
    let mut handle: HKEY = null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            root,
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
    Ok(RegKeyGuard(handle))
}

fn write_sz(root: HKEY, subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
    let key = create_key(root, subkey)?;
    let name_w = value_name.map(wide);
    let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
    let data_w = wide(data);
    let byte_len = (data_w.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegSetValueExW(
            key.0,
            name_ptr,
            0,
            REG_SZ,
            data_w.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to write registry value in '{subkey}' (error {status})."
        ));
    }
    Ok(())
}

fn write_none(root: HKEY, subkey: &str, value_name: Option<&str>) -> Result<(), String> {
    let key = create_key(root, subkey)?;
    let name_w = value_name.map(wide);
    let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
    let status = unsafe { RegSetValueExW(key.0, name_ptr, 0, REG_NONE, null(), 0) };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to write registry marker in '{subkey}' (error {status})."
        ));
    }
    Ok(())
}

fn read_sz(root: HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    let subkey_w = wide(subkey);
    let name_w = value_name.map(wide);
    let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
    let mut size: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            root,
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
            root,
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

fn delete_value_if_exists(
    root: HKEY,
    subkey: &str,
    value_name: Option<&str>,
) -> Result<(), String> {
    let subkey_w = wide(subkey);
    let mut handle: HKEY = null_mut();
    let status = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_SET_VALUE, &mut handle) };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to open registry key '{subkey}' for cleanup (error {status})."
        ));
    }
    let guard = RegKeyGuard(handle);
    let name_w = value_name.map(wide);
    let name_ptr = name_w.as_ref().map_or(null(), |w| w.as_ptr());
    let del_status = unsafe { RegDeleteValueW(guard.0, name_ptr) };
    if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "Failed to remove registry value in '{subkey}' (error {del_status})."
        ));
    }
    Ok(())
}

fn delete_tree_if_exists(root: HKEY, subkey: &str) -> Result<(), String> {
    let subkey_w = wide(subkey);
    let status = unsafe { RegDeleteTreeW(root, subkey_w.as_ptr()) };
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
            let _ = delete_tree_if_exists(HKEY_CURRENT_USER, &base);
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
            let _ = delete_tree_if_exists(HKEY_CURRENT_USER, &self.base);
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
        let clean = clean_exe_path(real);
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
            RegistrationState::RegisteredElsewhere(clean_exe_path(&exe1))
        );

        let json_icon = read_sz(
            HKEY_CURRENT_USER,
            &format!(r"{}\Lightpad.json\DefaultIcon", roots.classes_root),
            None,
        );
        assert_eq!(
            json_icon.as_deref(),
            Some(r#""C:\NonExistent_Lightpad_Old\lightpad.exe",-103"#)
        );
        let json_cap = read_sz(
            HKEY_CURRENT_USER,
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
    }
}
