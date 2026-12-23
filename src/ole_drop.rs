//! Limits what can be dropped or pasted into the document to plain text.
//!
//! Rich Edit registers its own OLE drop target, which would bring formatting, pictures and objects
//! along. It asks this callback first. Dropped files are handed to the window, which opens them.

use std::{ffi::c_void, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{E_NOTIMPL, HWND, S_FALSE, S_OK},
    System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    UI::WindowsAndMessaging::{GetParent, PostMessageW, WM_DROPFILES, WM_USER},
};

const SET_OLE_CALLBACK: u32 = WM_USER + 70;
const CF_UNICODETEXT: u16 = 13;
const CF_HDROP: u16 = 15;
const TYMED_HGLOBAL: u32 = 1;

type Unused = unsafe extern "system" fn() -> i32;

#[repr(C)]
struct Vtable {
    query_interface:
        unsafe extern "system" fn(*mut Callback, *const c_void, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut Callback) -> u32,
    release: unsafe extern "system" fn(*mut Callback) -> u32,
    get_new_storage: unsafe extern "system" fn(*mut Callback, *mut *mut c_void) -> i32,
    get_in_place_context:
        unsafe extern "system" fn(*mut Callback, *mut c_void, *mut c_void, *mut c_void) -> i32,
    show_container_ui: unsafe extern "system" fn(*mut Callback, i32) -> i32,
    query_insert_object:
        unsafe extern "system" fn(*mut Callback, *mut c_void, *mut c_void, i32) -> i32,
    delete_object: unsafe extern "system" fn(*mut Callback, *mut c_void) -> i32,
    query_accept_data: unsafe extern "system" fn(
        *mut Callback,
        *mut DataObject,
        *mut u16,
        u32,
        i32,
        *mut c_void,
    ) -> i32,
    context_sensitive_help: unsafe extern "system" fn(*mut Callback, i32) -> i32,
    get_clipboard_data:
        unsafe extern "system" fn(*mut Callback, *mut c_void, u32, *mut *mut c_void) -> i32,
    get_drag_drop_effect: unsafe extern "system" fn(*mut Callback, i32, u32, *mut u32) -> i32,
    get_context_menu: unsafe extern "system" fn(
        *mut Callback,
        u16,
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> i32,
}

/// The `IRichEditOleCallback` of one control, which must outlive it.
#[repr(C)]
pub struct Callback {
    vtable: &'static Vtable,
    control: HWND,
}

#[repr(C)]
struct DataObject {
    vtable: *const DataObjectVtable,
}

#[repr(C)]
struct DataObjectVtable {
    unknown: [Unused; 3],
    get_data: unsafe extern "system" fn(*mut DataObject, *const Format, *mut Medium) -> i32,
    get_data_here: Unused,
    query_get_data: unsafe extern "system" fn(*mut DataObject, *const Format) -> i32,
}

/// `FORMATETC`
#[repr(C)]
struct Format {
    format: u16,
    device: *mut c_void,
    aspect: u32,
    index: i32,
    medium: u32,
}

/// `STGMEDIUM`
#[repr(C)]
struct Medium {
    kind: u32,
    global: *mut c_void,
    owner: *mut c_void,
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn ReleaseStgMedium(medium: *mut Medium);
}

static VTABLE: Vtable = Vtable {
    query_interface,
    add_ref,
    release: add_ref,
    get_new_storage,
    get_in_place_context,
    show_container_ui,
    query_insert_object,
    delete_object,
    query_accept_data,
    context_sensitive_help: show_container_ui,
    get_clipboard_data,
    get_drag_drop_effect,
    get_context_menu,
};

/// Makes `control` accept nothing but plain text. The result must be kept while it exists.
pub fn attach(control: HWND) -> Box<Callback> {
    let callback = Box::new(Callback {
        vtable: &VTABLE,
        control,
    });
    let at = &*callback as *const Callback as isize;
    crate::editor::message(control, SET_OLE_CALLBACK, 0, at);
    callback
}

fn global(format: u16) -> Format {
    Format {
        format,
        device: null_mut(),
        aspect: 1,
        index: -1,
        medium: TYMED_HGLOBAL,
    }
}

unsafe fn offers(data: *mut DataObject, format: u16) -> bool {
    unsafe { ((*(*data).vtable).query_get_data)(data, &global(format)) == S_OK }
}

/// Sends the dropped files on as if they had been dropped on the window around the control.
unsafe fn forward_files(control: HWND, data: *mut DataObject) {
    unsafe {
        let mut medium = Medium {
            kind: 0,
            global: null_mut(),
            owner: null_mut(),
        };
        if ((*(*data).vtable).get_data)(data, &global(CF_HDROP), &mut medium) != S_OK {
            return;
        }
        if medium.kind == TYMED_HGLOBAL {
            // The receiver frees what it gets, so it gets a copy.
            let size = GlobalSize(medium.global);
            let copy = GlobalAlloc(GMEM_MOVEABLE, size);
            let (from, to) = (GlobalLock(medium.global), GlobalLock(copy));
            if !from.is_null() && !to.is_null() {
                std::ptr::copy_nonoverlapping(from as *const u8, to as *mut u8, size);
            }
            GlobalUnlock(medium.global);
            GlobalUnlock(copy);
            if !to.is_null() {
                PostMessageW(GetParent(control), WM_DROPFILES, copy as usize, 0);
            }
        }
        ReleaseStgMedium(&mut medium);
    }
}

unsafe extern "system" fn query_accept_data(
    this: *mut Callback,
    data: *mut DataObject,
    format: *mut u16,
    _operation: u32,
    really: i32,
    _picture: *mut c_void,
) -> i32 {
    unsafe {
        if data.is_null() || format.is_null() {
            return S_FALSE;
        }
        if offers(data, CF_HDROP) {
            *format = CF_HDROP;
            if really == 0 {
                return S_OK;
            }
            forward_files((*this).control, data);
            return S_FALSE;
        }
        if offers(data, CF_UNICODETEXT) {
            *format = CF_UNICODETEXT;
            return S_OK;
        }
        // Anything else has nothing that could go into a text file.
        windows_sys::Win32::Foundation::E_FAIL
    }
}

unsafe extern "system" fn query_interface(
    this: *mut Callback,
    _id: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    unsafe { *out = this as *mut c_void };
    S_OK
}

/// The control's state owns the callback, so references are not counted.
unsafe extern "system" fn add_ref(_this: *mut Callback) -> u32 {
    1
}

unsafe extern "system" fn get_new_storage(_: *mut Callback, _: *mut *mut c_void) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn get_in_place_context(
    _: *mut Callback,
    _: *mut c_void,
    _: *mut c_void,
    _: *mut c_void,
) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn show_container_ui(_: *mut Callback, _: i32) -> i32 {
    S_OK
}

unsafe extern "system" fn query_insert_object(
    _: *mut Callback,
    _: *mut c_void,
    _: *mut c_void,
    _: i32,
) -> i32 {
    S_FALSE
}

unsafe extern "system" fn delete_object(_: *mut Callback, _: *mut c_void) -> i32 {
    S_OK
}

unsafe extern "system" fn get_clipboard_data(
    _: *mut Callback,
    _: *mut c_void,
    _: u32,
    _: *mut *mut c_void,
) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn get_drag_drop_effect(
    _: *mut Callback,
    _: i32,
    _: u32,
    _: *mut u32,
) -> i32 {
    S_OK
}

unsafe extern "system" fn get_context_menu(
    _: *mut Callback,
    _: u16,
    _: *mut c_void,
    _: *mut c_void,
    _: *mut *mut c_void,
) -> i32 {
    E_NOTIMPL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    struct Fake {
        object: DataObject,
        formats: &'static [u16],
    }

    unsafe extern "system" fn unused() -> i32 {
        E_NOTIMPL
    }

    unsafe extern "system" fn no_data(_: *mut DataObject, _: *const Format, _: *mut Medium) -> i32 {
        E_NOTIMPL
    }

    unsafe extern "system" fn query(this: *mut DataObject, format: *const Format) -> i32 {
        let known = unsafe { (*(this as *mut Fake)).formats.contains(&(*format).format) };
        if known { S_OK } else { S_FALSE }
    }

    #[test]
    fn bl077_only_plain_text_and_files_are_accepted() {
        const BITMAP: u16 = 2;
        const RTF: u16 = 0xC0DE;
        let vtable = DataObjectVtable {
            unknown: [unused; 3],
            get_data: no_data,
            get_data_here: unused,
            query_get_data: query,
        };
        let mut callback = Callback {
            vtable: &VTABLE,
            control: null_mut(),
        };
        let mut ask = |formats, wanted| {
            let mut fake = Fake {
                object: DataObject { vtable: &vtable },
                formats,
            };
            let mut format = wanted;
            let data = &mut fake as *mut Fake as *mut DataObject;
            let result =
                unsafe { query_accept_data(&mut callback, data, &mut format, 0, 0, null_mut()) };
            (result == S_OK, format)
        };
        assert_eq!(ask(&[RTF, CF_UNICODETEXT], RTF), (true, CF_UNICODETEXT));
        assert_eq!(ask(&[CF_UNICODETEXT], 0), (true, CF_UNICODETEXT));
        assert_eq!(ask(&[CF_HDROP], 0), (true, CF_HDROP));
        assert!(!ask(&[BITMAP], BITMAP).0);
        assert!(!ask(&[RTF], RTF).0);
    }
}
