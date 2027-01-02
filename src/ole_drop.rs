//! Limits what can be dropped or pasted into the document to plain text.
//!
//! Rich Edit registers its own OLE drop target, which would bring formatting, pictures and objects
//! along. It asks this callback first. Dropped files are handed to the window, which opens them.

use std::{
    ffi::c_void,
    ptr::null_mut,
    sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence},
};
use windows_sys::Win32::{
    Foundation::{E_FAIL, E_NOINTERFACE, E_NOTIMPL, E_POINTER, GlobalFree, HWND, S_FALSE, S_OK},
    System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    UI::WindowsAndMessaging::{GetParent, PostMessageW, WM_DROPFILES, WM_USER},
};

const SET_OLE_CALLBACK: u32 = WM_USER + 70;
const CF_UNICODETEXT: u16 = 13;
const CF_HDROP: u16 = 15;
const TYMED_HGLOBAL: u32 = 1;
const RECO_DROP: u32 = 1;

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

/// The `IRichEditOleCallback` of one control, refcounted for COM safety.
#[repr(C)]
pub struct Callback {
    vtable: &'static Vtable,
    control: AtomicPtr<c_void>,
    ref_count: AtomicU32,
}

/// Owned handle to an attached `Callback`. On drop it clears the target HWND so any late COM
/// call from RichEdit/OLE becomes a no-op, then releases its own COM reference.
pub struct CallbackHandle(*mut Callback);

impl Drop for CallbackHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                (*self.0).control.store(null_mut(), Ordering::Release);
                release(self.0);
            }
            self.0 = null_mut();
        }
    }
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
    release,
    get_new_storage,
    get_in_place_context,
    show_container_ui: noop_ok_i32,
    query_insert_object,
    delete_object,
    query_accept_data,
    context_sensitive_help: noop_ok_i32,
    get_clipboard_data,
    get_drag_drop_effect,
    get_context_menu,
};

/// Makes `control` accept nothing but plain text. The handle must be kept while the control exists.
pub fn attach(control: HWND) -> CallbackHandle {
    let ptr = Box::into_raw(Box::new(Callback {
        vtable: &VTABLE,
        control: AtomicPtr::new(control),
        ref_count: AtomicU32::new(1),
    }));
    let attached = crate::editor::message(control, SET_OLE_CALLBACK, 0, ptr as isize);
    debug_assert_ne!(attached, 0, "the control did not take the callback");
    CallbackHandle(ptr)
}

fn hglobal_format(format: u16) -> Format {
    Format {
        format,
        device: null_mut(),
        aspect: 1,
        index: -1,
        medium: TYMED_HGLOBAL,
    }
}

unsafe fn offers(data: *mut DataObject, format: u16) -> bool {
    if data.is_null() {
        return false;
    }
    let vtable = unsafe { (*data).vtable };
    if vtable.is_null() {
        return false;
    }
    unsafe { ((*vtable).query_get_data)(data, &hglobal_format(format)) == S_OK }
}

struct StgMediumGuard(Medium);

impl Drop for StgMediumGuard {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

unsafe fn fetch_hglobal(data: *mut DataObject, format: u16) -> Option<StgMediumGuard> {
    if data.is_null() {
        return None;
    }
    let vtable = unsafe { (*data).vtable };
    if vtable.is_null() {
        return None;
    }
    let mut medium = Medium {
        kind: 0,
        global: null_mut(),
        owner: null_mut(),
    };
    if unsafe { ((*vtable).get_data)(data, &hglobal_format(format), &mut medium) } != S_OK {
        return None;
    }
    let guard = StgMediumGuard(medium);
    (guard.0.kind == TYMED_HGLOBAL && !guard.0.global.is_null()).then_some(guard)
}

/// Sends the dropped files on as if they had been dropped on the window around the control.
unsafe fn forward_files(control: HWND, data: *mut DataObject) {
    if control.is_null() {
        return;
    }
    let parent = unsafe { GetParent(control) };
    if parent.is_null() {
        return;
    }
    unsafe {
        let Some(guard) = fetch_hglobal(data, CF_HDROP) else {
            return;
        };
        let handle = guard.0.global;
        // The receiver frees what it gets, so it gets a copy.
        let size = GlobalSize(handle);
        if size > 0 {
            let copy = GlobalAlloc(GMEM_MOVEABLE, size);
            if !copy.is_null() {
                let from = GlobalLock(handle);
                let to = GlobalLock(copy);
                let copied = if !from.is_null() && !to.is_null() {
                    std::ptr::copy_nonoverlapping(from as *const u8, to as *mut u8, size);
                    true
                } else {
                    false
                };
                if !from.is_null() {
                    GlobalUnlock(handle);
                }
                if !to.is_null() {
                    GlobalUnlock(copy);
                }
                if !copied || PostMessageW(parent, WM_DROPFILES, copy as usize, 0) == 0 {
                    GlobalFree(copy);
                }
            }
        }
    }
}

/// The text that is about to be inserted.
unsafe fn dropped_text(data: *mut DataObject) -> Vec<u16> {
    let mut units = Vec::new();
    unsafe {
        let Some(guard) = fetch_hglobal(data, CF_UNICODETEXT) else {
            return units;
        };
        let handle = guard.0.global;
        let text = GlobalLock(handle) as *const u16;
        if !text.is_null() {
            let all = std::slice::from_raw_parts(text, GlobalSize(handle) / 2);
            units.extend(all.iter().take_while(|&&unit| unit != 0));
            GlobalUnlock(handle);
        }
    }
    units
}

unsafe extern "system" fn query_accept_data(
    this: *mut Callback,
    data: *mut DataObject,
    format: *mut u16,
    operation: u32,
    is_commit: i32,
    _picture: *mut c_void,
) -> i32 {
    unsafe {
        if this.is_null() || data.is_null() || format.is_null() {
            return S_FALSE;
        }
        let control = (*this).control.load(Ordering::Acquire);
        if operation == RECO_DROP && offers(data, CF_HDROP) {
            *format = CF_HDROP;
            if is_commit == 0 {
                return S_OK;
            }
            if !control.is_null() {
                forward_files(control, data);
            }
            return S_FALSE;
        }
        if offers(data, CF_UNICODETEXT) {
            *format = CF_UNICODETEXT;
            if is_commit != 0
                && operation == RECO_DROP
                && !control.is_null()
                && crate::editor::records_drops(control)
            {
                // The selection is where the text would go by now.
                if crate::editor::take_drop(control, dropped_text(data)) {
                    return S_FALSE;
                }
            }
            return S_OK;
        }
        // Anything else has nothing that could go into a text file.
        E_FAIL
    }
}

unsafe extern "system" fn query_interface(
    this: *mut Callback,
    id: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if this.is_null() || id.is_null() {
        unsafe { *out = null_mut() };
        return E_POINTER;
    }
    // IUnknown and IRichEditOleCallback: anything else has functions that are not there.
    let known = [0u32, 0x0002_0D03].map(|first| [first, 0, 0x0000_00C0, 0x4600_0000]);
    let requested = unsafe { std::ptr::read_unaligned(id as *const [u32; 4]) };
    if known.contains(&requested) {
        unsafe {
            add_ref(this);
            *out = this as *mut c_void;
        }
        S_OK
    } else {
        unsafe { *out = null_mut() };
        E_NOINTERFACE
    }
}

unsafe extern "system" fn add_ref(this: *mut Callback) -> u32 {
    if this.is_null() {
        return 0;
    }
    let count = unsafe { &(*this).ref_count };
    let mut prev = count.load(Ordering::Relaxed);
    loop {
        if prev == u32::MAX {
            return u32::MAX;
        }
        match count.compare_exchange_weak(prev, prev + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return prev + 1,
            Err(actual) => prev = actual,
        }
    }
}

unsafe extern "system" fn release(this: *mut Callback) -> u32 {
    if this.is_null() {
        return 0;
    }
    let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::Release) };
    debug_assert_ne!(prev, 0, "COM Callback double release");
    if prev == 1 {
        fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this)) };
        return 0;
    }
    prev.saturating_sub(1)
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

unsafe extern "system" fn noop_ok_i32(_: *mut Callback, _: i32) -> i32 {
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

/// Drops `text` on a control the way another program would, at a place on the screen.
#[cfg(test)]
pub fn drop_text(control: HWND, text: &str, x: i32, y: i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetPropW;
    type Drag = unsafe extern "system" fn(*mut Target, *mut DataObject, u32, i64, *mut u32) -> i32;
    #[repr(C)]
    struct Target {
        vtable: *const TargetVtable,
    }
    #[repr(C)]
    struct TargetVtable {
        unknown: [Unused; 3],
        enter: Drag,
        over: unsafe extern "system" fn(*mut Target, u32, i64, *mut u32) -> i32,
        leave: Unused,
        drop: Drag,
    }
    #[repr(C)]
    struct Source {
        object: DataObject,
        units: Vec<u16>,
    }
    unsafe extern "system" fn unused() -> i32 {
        E_NOTIMPL
    }
    unsafe extern "system" fn count() -> i32 {
        1
    }
    unsafe extern "system" fn query(_: *mut DataObject, format: *const Format) -> i32 {
        let known = unsafe { (*format).format } == CF_UNICODETEXT;
        if known { S_OK } else { S_FALSE }
    }
    unsafe extern "system" fn get(
        this: *mut DataObject,
        format: *const Format,
        out: *mut Medium,
    ) -> i32 {
        unsafe {
            if (*format).format != CF_UNICODETEXT {
                return windows_sys::Win32::Foundation::E_FAIL;
            }
            let units = &(*(this as *mut Source)).units;
            let copy = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2);
            let to = GlobalLock(copy) as *mut u16;
            std::ptr::copy_nonoverlapping(units.as_ptr(), to, units.len());
            GlobalUnlock(copy);
            *out = Medium {
                kind: TYMED_HGLOBAL,
                global: copy,
                owner: null_mut(),
            };
        }
        S_OK
    }
    let vtable = DataObjectVtable {
        unknown: [unused, count, count],
        get_data: get,
        get_data_here: unused,
        query_get_data: query,
    };
    // The control may look for the functions that come after these, and may keep the object, which
    // does not count references. So it stays.
    let vtable = Box::leak(Box::new((vtable, [unused as Unused; 6])));
    let source = Box::leak(Box::new(Source {
        object: DataObject { vtable: &vtable.0 },
        units: text.encode_utf16().chain([0]).collect(),
    }));
    let data = source as *mut Source as *mut DataObject;
    let at = (x as u32 as i64) | ((y as i64) << 32);
    unsafe {
        let name = windows_sys::w!("OleDropTargetInterface");
        let target = GetPropW(control, name) as *mut Target;
        assert!(!target.is_null(), "no drop target");
        let vtable = &*(*target).vtable;
        let mut effect = 1;
        (vtable.enter)(target, data, 1, at, &mut effect);
        effect = 1;
        (vtable.over)(target, 1, at, &mut effect);
        effect = 1;
        (vtable.drop)(target, data, 0, at, &mut effect);
    }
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
            control: AtomicPtr::new(null_mut()),
            ref_count: AtomicU32::new(1),
        };
        let mut ask = |formats, wanted, operation| {
            let mut fake = Fake {
                object: DataObject { vtable: &vtable },
                formats,
            };
            let mut format = wanted;
            let data = &mut fake as *mut Fake as *mut DataObject;
            let result = unsafe {
                query_accept_data(&mut callback, data, &mut format, operation, 0, null_mut())
            };
            (result == S_OK, format)
        };
        assert_eq!(ask(&[RTF, CF_UNICODETEXT], RTF, 0), (true, CF_UNICODETEXT));
        assert_eq!(ask(&[CF_UNICODETEXT], 0, 0), (true, CF_UNICODETEXT));
        assert_eq!(ask(&[CF_HDROP], 0, RECO_DROP), (true, CF_HDROP));
        // Pasting clipboard content with both CF_HDROP and text must paste text, not open files.
        assert_eq!(
            ask(&[CF_HDROP, CF_UNICODETEXT], 0, 0),
            (true, CF_UNICODETEXT)
        );
        assert!(!ask(&[CF_HDROP], 0, 0).0);
        assert!(!ask(&[BITMAP], BITMAP, 0).0);
        assert!(!ask(&[RTF], RTF, 0).0);
    }

    #[test]
    fn bl141_com_refcounting_and_null_guards() {
        // Heap-allocate a Callback matching attach() so Release freeing on 0 is exercised safely.
        let ptr = Box::into_raw(Box::new(Callback {
            vtable: &VTABLE,
            control: AtomicPtr::new(null_mut()),
            ref_count: AtomicU32::new(1),
        }));
        let handle = CallbackHandle(ptr);

        // Null pointer guards.
        unsafe {
            assert_eq!(add_ref(null_mut()), 0);
            assert_eq!(release(null_mut()), 0);
            assert_eq!(query_interface(ptr, null_mut(), null_mut()), E_POINTER);
            let mut out: *mut c_void = ptr as *mut c_void;
            assert_eq!(query_interface(ptr, null_mut(), &mut out), E_POINTER);
            assert!(out.is_null());
            let iid_unknown: [u32; 4] = [0, 0, 0x0000_00C0, 0x4600_0000];
            assert_eq!(
                query_interface(null_mut(), iid_unknown.as_ptr() as *const c_void, &mut out),
                E_POINTER
            );
            assert!(out.is_null());

            // Valid QueryInterface increments refcount and returns self.
            assert_eq!(
                query_interface(ptr, iid_unknown.as_ptr() as *const c_void, &mut out),
                S_OK
            );
            assert_eq!(out, ptr as *mut c_void);
            assert_eq!((*ptr).ref_count.load(Ordering::Relaxed), 2);

            // Unknown IID does not increment refcount.
            let unknown_iid: [u32; 4] = [0x1234, 0, 0, 0];
            assert_eq!(
                query_interface(ptr, unknown_iid.as_ptr() as *const c_void, &mut out),
                E_NOINTERFACE
            );
            assert!(out.is_null());
            assert_eq!((*ptr).ref_count.load(Ordering::Relaxed), 2);

            // Extra AddRef/Release pair.
            assert_eq!(add_ref(ptr), 3);
            assert_eq!(release(ptr), 2);
            assert_eq!(release(ptr), 1);

            // Null checks on query_accept_data / offers / fetch_hglobal / forward_files.
            let mut fmt = 0u16;
            assert_eq!(
                query_accept_data(null_mut(), null_mut(), &mut fmt, 0, 0, null_mut()),
                S_FALSE
            );
            assert_eq!(
                query_accept_data(ptr, null_mut(), &mut fmt, 0, 0, null_mut()),
                S_FALSE
            );
            assert!(!offers(null_mut(), CF_UNICODETEXT));
            let mut null_vtable = DataObject { vtable: null_mut() };
            assert!(!offers(&mut null_vtable, CF_UNICODETEXT));
            assert!(fetch_hglobal(&mut null_vtable, CF_UNICODETEXT).is_none());
            forward_files(null_mut(), &mut null_vtable);
        }

        // Dropping handle releases the final reference (1 -> 0) and frees the allocation.
        drop(handle);
    }
}
