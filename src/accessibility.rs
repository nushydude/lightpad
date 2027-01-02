//! UI Automation for the parts of the window that Lightpad paints itself: menus, tabs, buttons,
//! banners and the status bar. The editors and the search fields are child windows, which Windows
//! describes on its own.
//!
//! The window leaves a description of these parts here, and screen readers are answered from it,
//! on whatever thread they ask. What they press is posted to the window.

#![allow(non_upper_case_globals)] // The names of Windows constants in patterns.

use std::{
    collections::HashMap,
    ffi::c_void,
    ptr::null_mut,
    sync::{
        LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

use windows_sys::{
    Win32::{
        Foundation::{
            E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, HWND, LPARAM, LRESULT, POINT,
            S_OK, SysAllocStringLen, SysFreeString, WPARAM,
        },
        Graphics::Gdi::{ClientToScreen, ScreenToClient},
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
        UI::{
            Accessibility::*,
            WindowsAndMessaging::{PostMessageW, WM_APP},
        },
    },
    core::{BSTR, GUID, HRESULT},
};

/// Posted to a window when something in it is pressed. `wParam` is the element.
pub const PRESSED: u32 = WM_APP + 0x56;
/// Posted to a window when there is something to tell. Answer it with `tell`.
pub const TELL: u32 = WM_APP + 0x57;

const ROOT: u64 = 0;
const ELEMENT_NOT_AVAILABLE: HRESULT = 0x8004_0201_u32 as i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    MenuBar,
    MenuItem,
    Tabs,
    Tab,
    Button,
    Group,
    StatusBar,
}

impl Role {
    fn control_type(self) -> i32 {
        match self {
            Self::MenuBar => UIA_MenuBarControlTypeId,
            Self::MenuItem => UIA_MenuItemControlTypeId,
            Self::Tabs => UIA_TabControlTypeId,
            Self::Tab => UIA_TabItemControlTypeId,
            Self::Button => UIA_ButtonControlTypeId,
            Self::Group => UIA_GroupControlTypeId,
            Self::StatusBar => UIA_StatusBarControlTypeId,
        }
    }

    fn holds_others(self) -> bool {
        matches!(
            self,
            Self::MenuBar | Self::Tabs | Self::Group | Self::StatusBar
        )
    }

    fn localized_type(self) -> &'static str {
        match self {
            Self::MenuBar => "menu bar",
            Self::MenuItem => "menu item",
            Self::Tabs => "tab control",
            Self::Tab => "tab item",
            Self::Button => "button",
            Self::Group => "group",
            Self::StatusBar => "status bar",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    /// Not 0, and the same for as long as the part exists.
    pub key: u64,
    /// The key of the element around it, or 0. That one comes first.
    pub parent: u64,
    pub role: Role,
    pub name: String,
    /// Left, top, right and bottom in the window.
    pub area: [i32; 4],
    pub selected: bool,
    pub focusable: bool,
}

impl Element {
    fn is_offscreen(&self) -> bool {
        self.area[2] <= self.area[0] || self.area[3] <= self.area[1]
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Tree {
    pub elements: Vec<Element>,
    /// The element that takes the keys, while no child window does.
    pub focus: Option<u64>,
    /// News to read out when it changes: the banner and the last notice.
    pub news: [String; 2],
}

impl Tree {
    fn get(&self, key: u64) -> Option<&Element> {
        self.elements.iter().find(|element| element.key == key)
    }

    fn step(&self, from: u64, direction: NavigateDirection) -> Option<u64> {
        let children = |parent| {
            self.elements
                .iter()
                .filter(move |element| element.parent == parent)
                .map(|element| element.key)
        };
        match direction {
            NavigateDirection_FirstChild => children(from).next(),
            NavigateDirection_LastChild => children(from).next_back(),
            _ if from == ROOT => None,
            NavigateDirection_Parent => Some(self.get(from)?.parent),
            NavigateDirection_NextSibling => children(self.get(from)?.parent)
                .skip_while(|&key| key != from)
                .nth(1),
            NavigateDirection_PreviousSibling => children(self.get(from)?.parent)
                .take_while(|&key| key != from)
                .last(),
            _ => None,
        }
    }

    fn at(&self, x: i32, y: i32) -> Option<u64> {
        let hit = |element: &&Element| {
            let [left, top, right, bottom] = element.area;
            (left..right).contains(&x) && (top..bottom).contains(&y)
        };
        let mut found = self.elements.iter().filter(hit);
        found
            .clone()
            .find(|element| !element.role.holds_others())
            .or_else(|| found.next())
            .map(|element| element.key)
    }
}

#[derive(Default)]
struct Shown {
    tree: Tree,
    events: Vec<Event>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Layout,
    Selected(u64),
    Focused(u64),
    News(String),
}

/// Only holds windows that someone has asked about.
static WINDOWS: LazyLock<Mutex<HashMap<usize, Shown>>> = LazyLock::new(Mutex::default);

fn windows() -> MutexGuard<'static, HashMap<usize, Shown>> {
    WINDOWS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether any UI Automation client is currently listening.
pub fn clients_listening() -> bool {
    unsafe { UiaClientsAreListening() != 0 }
}

fn is_registered(hwnd: HWND) -> bool {
    windows().contains_key(&(hwnd as usize))
}

/// Whether anyone wants to know what is in the window and a UIA client is listening.
pub fn wanted(hwnd: HWND) -> bool {
    wanted_with(hwnd, clients_listening())
}

fn wanted_with(hwnd: HWND, listening: bool) -> bool {
    listening && is_registered(hwnd)
}

/// Takes note of what the window shows now.
pub fn show(hwnd: HWND, tree: Tree) {
    show_with(hwnd, tree, clients_listening());
}

fn show_with(hwnd: HWND, tree: Tree, listening: bool) -> bool {
    if !listening {
        return false;
    }
    let should_post = {
        let mut windows = windows();
        let Some(shown) = windows.get_mut(&(hwnd as usize)) else {
            return false;
        };
        let events = changes(&shown.tree, &tree);
        shown.tree = tree;
        let was_empty = shown.events.is_empty();
        if !events.is_empty() {
            shown.events.extend(events);
            was_empty
        } else {
            false
        }
    };
    if should_post {
        // Telling can bring questions and messages, so the app must be done first.
        unsafe { PostMessageW(hwnd, TELL, 0, 0) };
    }
    should_post
}

fn changes(old: &Tree, new: &Tree) -> Vec<Event> {
    let mut events = Vec::new();
    if !old
        .elements
        .iter()
        .map(|e| e.key)
        .eq(new.elements.iter().map(|e| e.key))
    {
        events.push(Event::Layout);
    }
    let selected = |tree: &Tree| tree.elements.iter().find(|e| e.selected).map(|e| e.key);
    if let Some(key) = selected(new).filter(|_| selected(old) != selected(new)) {
        events.push(Event::Selected(key));
    }
    for (old, new) in old.news.iter().zip(&new.news) {
        if old != new && !new.is_empty() {
            events.push(Event::News(new.clone()));
        }
    }
    if let Some(key) = new.focus.filter(|_| old.focus != new.focus) {
        events.push(Event::Focused(key));
    }
    events
}

/// Tells screen readers what changed. The app must not be in use.
pub fn tell(hwnd: HWND) {
    let events = match windows().get_mut(&(hwnd as usize)) {
        Some(shown) => std::mem::take(&mut shown.events),
        None => return,
    };
    if !clients_listening() {
        return;
    }
    for event in events {
        let key = match event {
            Event::Selected(key) | Event::Focused(key) => key,
            Event::Layout | Event::News(_) => ROOT,
        };
        let provider = Provider::create(hwnd, key);
        unsafe {
            match event {
                Event::Layout => {
                    let kind = StructureChangeType_ChildrenInvalidated;
                    UiaRaiseStructureChangedEvent(provider, kind, null_mut(), 0);
                }
                Event::Selected(_) => {
                    UiaRaiseAutomationEvent(provider, UIA_SelectionItem_ElementSelectedEventId);
                }
                Event::Focused(_) => {
                    UiaRaiseAutomationEvent(provider, UIA_AutomationFocusChangedEventId);
                }
                Event::News(text) => notify(provider, &text),
            }
            release(provider);
        }
    }
}

/// Has a text read out. Windows 10 can do this since version 1709.
unsafe fn notify(provider: *mut c_void, text: &str) {
    type Raise = unsafe extern "system" fn(
        *mut c_void,
        NotificationKind,
        NotificationProcessing,
        BSTR,
        BSTR,
    ) -> HRESULT;
    static RAISE: LazyLock<Option<Raise>> = LazyLock::new(|| unsafe {
        let mut module = GetModuleHandleW(windows_sys::w!("uiautomationcore.dll"));
        if module.is_null() {
            module = LoadLibraryW(windows_sys::w!("uiautomationcore.dll"));
        }
        if module.is_null() {
            return None;
        }
        let raise = GetProcAddress(module, windows_sys::s!("UiaRaiseNotificationEvent"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            Raise,
        >(raise))
    });
    let Some(raise) = *RAISE else {
        return;
    };
    unsafe {
        let (text, activity) = (bstr(text), bstr("Lightpad.Notice"));
        raise(
            provider,
            NotificationKind_Other,
            NotificationProcessing_ImportantMostRecent,
            text,
            activity,
        );
        SysFreeString(text);
        SysFreeString(activity);
    }
}

/// Answers `WM_GETOBJECT`. `describe` is called for a window that nobody asked about before.
pub fn answer(
    hwnd: HWND,
    w: WPARAM,
    l: LPARAM,
    describe: impl FnOnce() -> Option<Tree>,
) -> Option<LRESULT> {
    if l as i32 != UiaRootObjectId {
        return None;
    }
    if !is_registered(hwnd) {
        let tree = describe()?;
        let events = Vec::new();
        windows().insert(hwnd as usize, Shown { tree, events });
    }
    let provider = Provider::create(hwnd, ROOT);
    let result = unsafe { UiaReturnRawElementProvider(hwnd, w, l, provider) };
    unsafe { release(provider) };
    Some(result)
}

/// The window is gone.
pub fn forget(hwnd: HWND) {
    if windows().remove(&(hwnd as usize)).is_some() {
        unsafe { UiaReturnRawElementProvider(hwnd, 0, 0, null_mut()) };
    }
}

fn bstr(text: &str) -> BSTR {
    let units: Vec<u16> = text.encode_utf16().collect();
    unsafe { SysAllocStringLen(units.as_ptr(), units.len() as u32) }
}

/// `VARIANT`, as far as needed here.
#[repr(C)]
struct Variant {
    kind: u16,
    reserved: [u16; 3],
    value: usize,
    rest: usize,
}

const VT_EMPTY: u16 = 0;
const VT_I4: u16 = 3;
const VT_BSTR: u16 = 8;
const VT_BOOL: u16 = 11;
const VARIANT_TRUE: usize = 0xFFFF;

macro_rules! check_out {
    ($out:expr) => {
        if $out.is_null() {
            return E_POINTER;
        }
    };
}

impl Variant {
    const EMPTY: Self = Self::new(VT_EMPTY, 0);

    const fn new(kind: u16, value: usize) -> Self {
        Self {
            kind,
            reserved: [0; 3],
            value,
            rest: 0,
        }
    }

    fn number(value: i32) -> Self {
        Self::new(VT_I4, value as u32 as usize)
    }

    fn text(value: &str) -> Self {
        Self::new(VT_BSTR, bstr(value) as usize)
    }

    fn bool(value: bool) -> Self {
        Self::new(VT_BOOL, if value { VARIANT_TRUE } else { 0 })
    }
}

#[repr(C)]
#[derive(Default)]
struct Area {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn SafeArrayCreateVector(kind: u16, first: i32, count: u32) -> *mut c_void;
    fn SafeArrayDestroy(array: *mut c_void) -> HRESULT;
    fn SafeArrayPutElement(array: *mut c_void, index: *const i32, value: *const c_void) -> HRESULT;
}

type This = *mut *const c_void;

#[repr(C)]
struct Unknown {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
}

#[repr(C)]
struct SimpleVtable {
    unknown: Unknown,
    options: unsafe extern "system" fn(This, *mut ProviderOptions) -> HRESULT,
    pattern: unsafe extern "system" fn(This, UIA_PATTERN_ID, *mut *mut c_void) -> HRESULT,
    property: unsafe extern "system" fn(This, UIA_PROPERTY_ID, *mut Variant) -> HRESULT,
    host: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct FragmentVtable {
    unknown: Unknown,
    navigate: unsafe extern "system" fn(This, NavigateDirection, *mut *mut c_void) -> HRESULT,
    runtime_id: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    area: unsafe extern "system" fn(This, *mut Area) -> HRESULT,
    embedded_roots: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    set_focus: unsafe extern "system" fn(This) -> HRESULT,
    root: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct RootVtable {
    unknown: Unknown,
    from_point: unsafe extern "system" fn(This, f64, f64, *mut *mut c_void) -> HRESULT,
    focus: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct InvokeVtable {
    unknown: Unknown,
    invoke: unsafe extern "system" fn(This) -> HRESULT,
}

#[repr(C)]
struct SelectionItemVtable {
    unknown: Unknown,
    select: unsafe extern "system" fn(This) -> HRESULT,
    add: unsafe extern "system" fn(This) -> HRESULT,
    remove: unsafe extern "system" fn(This) -> HRESULT,
    is_selected: unsafe extern "system" fn(This, *mut i32) -> HRESULT,
    container: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
}

const IID_UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
/// The interfaces in the order of `Provider::tables`.
const INTERFACES: [GUID; 5] = [
    GUID::from_u128(0xd6dd68d1_86fd_4332_8666_9abedea2d24c), // IRawElementProviderSimple
    GUID::from_u128(0xf7063da8_8359_439c_9297_bbc5299a7d87), // IRawElementProviderFragment
    GUID::from_u128(0x620ce2a5_ab8f_40a9_86cb_de3c75599b58), // IRawElementProviderFragmentRoot
    GUID::from_u128(0x54fcb24b_e18e_47a2_b4d3_eccbe77599a2), // IInvokeProvider
    GUID::from_u128(0x2acad808_b2d4_452d_a407_91ff1ad167b2), // ISelectionItemProvider
];
const SIMPLE: usize = 0;
const FRAGMENT: usize = 1;
const FRAGMENT_ROOT: usize = 2;
const INVOKE: usize = 3;
const SELECTION_ITEM: usize = 4;

/// An element for COM. It knows only which one it is and looks the rest up each time.
#[repr(C)]
struct Provider {
    /// A pointer to one of these is a pointer to that interface.
    tables: [*const c_void; 5],
    count: AtomicU32,
    window: usize,
    key: u64,
}

const fn unknown<const N: usize>() -> Unknown {
    Unknown {
        query_interface: query_interface::<N>,
        add_ref: add_ref::<N>,
        release: release_one::<N>,
    }
}

static SIMPLE_VTABLE: SimpleVtable = SimpleVtable {
    unknown: unknown::<SIMPLE>(),
    options,
    pattern,
    property,
    host,
};
static FRAGMENT_VTABLE: FragmentVtable = FragmentVtable {
    unknown: unknown::<FRAGMENT>(),
    navigate,
    runtime_id,
    area,
    embedded_roots,
    set_focus,
    root,
};
static ROOT_VTABLE: RootVtable = RootVtable {
    unknown: unknown::<FRAGMENT_ROOT>(),
    from_point,
    focus,
};
static INVOKE_VTABLE: InvokeVtable = InvokeVtable {
    unknown: unknown::<INVOKE>(),
    invoke: press::<INVOKE>,
};
static SELECTION_ITEM_VTABLE: SelectionItemVtable = SelectionItemVtable {
    unknown: unknown::<SELECTION_ITEM>(),
    select: press::<SELECTION_ITEM>,
    add: press::<SELECTION_ITEM>,
    remove: remove_from_selection,
    is_selected,
    container,
};

impl Provider {
    /// One reference to the first interface of a new object.
    fn create(hwnd: HWND, key: u64) -> *mut c_void {
        Box::into_raw(Box::new(Self {
            tables: [
                &raw const SIMPLE_VTABLE as _,
                &raw const FRAGMENT_VTABLE as _,
                &raw const ROOT_VTABLE as _,
                &raw const INVOKE_VTABLE as _,
                &raw const SELECTION_ITEM_VTABLE as _,
            ],
            count: AtomicU32::new(1),
            window: hwnd as usize,
            key,
        })) as *mut c_void
    }

    /// The object behind its interface number `N`.
    unsafe fn of<'a, const N: usize>(this: This) -> &'a Self {
        unsafe { &*(this.sub(N) as *const Self) }
    }

    fn hwnd(&self) -> HWND {
        self.window as HWND
    }

    /// The interface `N` of another element of the same window.
    unsafe fn write_provider<const N: usize>(
        &self,
        key: Option<u64>,
        out: *mut *mut c_void,
    ) -> HRESULT {
        check_out!(out);
        let other = key.map_or(null_mut(), |key| {
            (Self::create(self.hwnd(), key) as This).wrapping_add(N) as *mut c_void
        });
        unsafe { *out = other };
        S_OK
    }

    fn tree<T>(&self, read: impl FnOnce(&Tree) -> T) -> Option<T> {
        windows().get(&self.window).map(|shown| read(&shown.tree))
    }

    fn element(&self) -> Option<Element> {
        self.tree(|tree| tree.get(self.key).cloned()).flatten()
    }

    fn supports(&self, interface: usize) -> bool {
        match interface {
            FRAGMENT_ROOT => self.key == ROOT,
            INVOKE | SELECTION_ITEM => self.element().is_some_and(|element| {
                if interface == SELECTION_ITEM {
                    element.role == Role::Tab
                } else {
                    matches!(element.role, Role::Button | Role::MenuItem)
                }
            }),
            _ => true,
        }
    }
}

unsafe extern "system" fn query_interface<const N: usize>(
    this: This,
    id: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    if id.is_null() {
        unsafe { *out = null_mut() };
        return E_INVALIDARG;
    }
    unsafe {
        let provider = Provider::of::<N>(this);
        let same = |a: &GUID, b: &GUID| {
            (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
        };
        let found = if same(&*id, &IID_UNKNOWN) {
            Some(SIMPLE)
        } else {
            INTERFACES.iter().position(|known| same(known, &*id))
        };
        match found.filter(|&found| provider.supports(found)) {
            Some(found) => {
                provider.count.fetch_add(1, Ordering::Relaxed);
                *out = this.sub(N).add(found) as *mut c_void;
                S_OK
            }
            None => {
                *out = null_mut();
                E_NOINTERFACE
            }
        }
    }
}

unsafe extern "system" fn add_ref<const N: usize>(this: This) -> u32 {
    unsafe { Provider::of::<N>(this) }
        .count
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn release_one<const N: usize>(this: This) -> u32 {
    unsafe {
        let left = Provider::of::<N>(this).count.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(this.sub(N) as *mut Provider));
        }
        left
    }
}

/// Gives up a reference from `Provider::create`.
unsafe fn release(provider: *mut c_void) {
    unsafe { release_one::<SIMPLE>(provider as This) };
}

unsafe extern "system" fn options(_: This, out: *mut ProviderOptions) -> HRESULT {
    check_out!(out);
    unsafe { *out = ProviderOptions_ServerSideProvider };
    S_OK
}

unsafe extern "system" fn pattern(
    this: This,
    id: UIA_PATTERN_ID,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<SIMPLE>(this);
        let interface = match id {
            UIA_InvokePatternId => INVOKE,
            UIA_SelectionItemPatternId => SELECTION_ITEM,
            _ => usize::MAX,
        };
        *out = null_mut();
        if interface != usize::MAX && provider.supports(interface) {
            add_ref::<SIMPLE>(this);
            *out = this.add(interface) as *mut c_void;
        }
        S_OK
    }
}

unsafe extern "system" fn property(this: This, id: UIA_PROPERTY_ID, out: *mut Variant) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<SIMPLE>(this);
        *out = Variant::EMPTY;
        if provider.key == ROOT {
            // Windows knows the rest about the window itself.
            return S_OK;
        }
        let Some(element) = provider.element() else {
            return ELEMENT_NOT_AVAILABLE;
        };
        let focused = || provider.tree(|tree| tree.focus) == Some(Some(element.key));
        *out = match id {
            UIA_NamePropertyId => Variant::text(&element.name),
            UIA_ControlTypePropertyId => Variant::number(element.role.control_type()),
            UIA_LocalizedControlTypePropertyId => Variant::text(element.role.localized_type()),
            UIA_AutomationIdPropertyId => Variant::text(&format!("lightpad-{}", element.key)),
            UIA_IsEnabledPropertyId | UIA_IsControlElementPropertyId => Variant::bool(true),
            UIA_IsContentElementPropertyId => Variant::bool(!element.role.holds_others()),
            UIA_IsOffscreenPropertyId => Variant::bool(element.is_offscreen()),
            UIA_HasKeyboardFocusPropertyId => Variant::bool(focused()),
            UIA_IsKeyboardFocusablePropertyId => Variant::bool(element.focusable || focused()),
            UIA_SelectionItemIsSelectedPropertyId if element.role == Role::Tab => {
                Variant::bool(element.selected)
            }
            UIA_FrameworkIdPropertyId => Variant::text("Lightpad"),
            _ => Variant::EMPTY,
        };
        S_OK
    }
}

unsafe extern "system" fn host(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<SIMPLE>(this);
        *out = null_mut();
        if provider.key == ROOT {
            UiaHostProviderFromHwnd(provider.hwnd(), out)
        } else {
            S_OK
        }
    }
}

unsafe extern "system" fn navigate(
    this: This,
    direction: NavigateDirection,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<FRAGMENT>(this);
        let to = provider.tree(|tree| tree.step(provider.key, direction));
        provider.write_provider::<FRAGMENT>(to.flatten(), out)
    }
}

unsafe extern "system" fn runtime_id(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<FRAGMENT>(this);
        *out = null_mut();
        if provider.key != ROOT {
            let id = [
                UiaAppendRuntimeId as i32,
                provider.key as i32,
                (provider.key >> 32) as i32,
            ];
            let array = SafeArrayCreateVector(VT_I4, 0, id.len() as u32);
            if array.is_null() {
                return E_OUTOFMEMORY;
            }
            for (index, part) in (0..).zip(&id) {
                let hr = SafeArrayPutElement(array, &index, part as *const i32 as *const c_void);
                if hr < 0 {
                    SafeArrayDestroy(array);
                    return hr;
                }
            }
            *out = array;
        }
        S_OK
    }
}

unsafe extern "system" fn area(this: This, out: *mut Area) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<FRAGMENT>(this);
        *out = Area::default();
        if provider.key == ROOT {
            return S_OK;
        }
        let Some(element) = provider.element() else {
            return ELEMENT_NOT_AVAILABLE;
        };
        let [left, top, right, bottom] = element.area;
        let mut corner = POINT { x: left, y: top };
        ClientToScreen(provider.hwnd(), &mut corner);
        *out = Area {
            left: corner.x.into(),
            top: corner.y.into(),
            width: (right - left).max(0).into(),
            height: (bottom - top).max(0).into(),
        };
        S_OK
    }
}

unsafe extern "system" fn embedded_roots(_: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe { *out = null_mut() };
    S_OK
}

unsafe extern "system" fn set_focus(_: This) -> HRESULT {
    S_OK
}

unsafe extern "system" fn root(this: This, out: *mut *mut c_void) -> HRESULT {
    unsafe { Provider::of::<FRAGMENT>(this).write_provider::<FRAGMENT_ROOT>(Some(ROOT), out) }
}

unsafe extern "system" fn from_point(this: This, x: f64, y: f64, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let provider = Provider::of::<FRAGMENT_ROOT>(this);
        let mut point = POINT {
            x: x as i32,
            y: y as i32,
        };
        ScreenToClient(provider.hwnd(), &mut point);
        let at = provider.tree(|tree| tree.at(point.x, point.y));
        provider.write_provider::<FRAGMENT>(at.flatten(), out)
    }
}

unsafe extern "system" fn focus(this: This, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let provider = Provider::of::<FRAGMENT_ROOT>(this);
        let focus = provider.tree(|tree| tree.focus).flatten();
        provider.write_provider::<FRAGMENT>(focus, out)
    }
}

/// Doesn't wait for the window, which may show a menu or a dialog now.
unsafe extern "system" fn press<const N: usize>(this: This) -> HRESULT {
    unsafe {
        let provider = Provider::of::<N>(this);
        if provider.element().is_none() {
            return ELEMENT_NOT_AVAILABLE;
        }
        PostMessageW(provider.hwnd(), PRESSED, provider.key as WPARAM, 0);
    }
    S_OK
}

unsafe extern "system" fn remove_from_selection(_: This) -> HRESULT {
    E_INVALIDARG
}

unsafe extern "system" fn is_selected(this: This, out: *mut i32) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<SELECTION_ITEM>(this);
        let Some(element) = provider.element() else {
            return ELEMENT_NOT_AVAILABLE;
        };
        *out = element.selected.into();
    }
    S_OK
}

unsafe extern "system" fn container(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let provider = Provider::of::<SELECTION_ITEM>(this);
        let Some(element) = provider.element() else {
            *out = null_mut();
            return ELEMENT_NOT_AVAILABLE;
        };
        provider.write_provider::<SIMPLE>(Some(element.parent), out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn tree() -> Tree {
        let element = |key, parent, role, name: &str, area| Element {
            key,
            parent,
            role,
            name: name.into(),
            area,
            selected: key == 4,
            focusable: key == 5,
        };
        Tree {
            elements: vec![
                element(1, 0, Role::MenuBar, "Menu", [0, 0, 80, 20]),
                element(2, 1, Role::MenuItem, "File", [0, 0, 40, 20]),
                element(3, 0, Role::Tabs, "Tabs", [0, 20, 90, 40]),
                element(4, 3, Role::Tab, "a.txt", [0, 20, 60, 40]),
                element(5, 3, Role::Button, "Close a.txt", [60, 20, 80, 40]),
            ],
            ..Tree::default()
        }
    }

    #[test]
    fn bl092_elements_form_a_tree_that_can_be_walked() {
        let tree = tree();
        let step = |from, direction| tree.step(from, direction);
        assert_eq!(step(ROOT, NavigateDirection_FirstChild), Some(1));
        assert_eq!(step(ROOT, NavigateDirection_LastChild), Some(3));
        assert_eq!(step(ROOT, NavigateDirection_Parent), None);
        assert_eq!(step(1, NavigateDirection_NextSibling), Some(3));
        assert_eq!(step(3, NavigateDirection_NextSibling), None);
        assert_eq!(step(5, NavigateDirection_PreviousSibling), Some(4));
        assert_eq!(step(4, NavigateDirection_PreviousSibling), None);
        assert_eq!(step(4, NavigateDirection_Parent), Some(3));
        assert_eq!(step(2, NavigateDirection_FirstChild), None);
        assert_eq!((tree.at(5, 5), tree.at(85, 25)), (Some(2), Some(3)));
        assert_eq!(tree.at(200, 5), None);
        let parents: HashSet<u64> = tree.elements.iter().map(|e| e.parent).collect();
        assert_eq!(parents, HashSet::from([0, 1, 3]));
    }

    #[test]
    fn bl092_only_changes_are_told() {
        let old = tree();
        assert!(changes(&old, &old).is_empty());
        let mut new = old.clone();
        new.elements[3].name = "a.txt, unsaved".into();
        assert!(changes(&old, &new).is_empty());
        new.elements.pop();
        new.elements[3].selected = false;
        new.elements[1].selected = true;
        new.focus = Some(2);
        new.news[1] = "Saved a.txt".into();
        assert_eq!(
            changes(&old, &new),
            [
                Event::Layout,
                Event::Selected(2),
                Event::News("Saved a.txt".into()),
                Event::Focused(2),
            ]
        );
        assert_eq!(changes(&new, &old), [Event::Layout, Event::Selected(4)]);
    }

    #[test]
    fn bl092_the_interfaces_answer_for_their_element() {
        // Not a window, but an address that no other test uses.
        let hwnd = &raw const SIMPLE_VTABLE as HWND;
        let shown = Shown {
            tree: tree(),
            events: Vec::new(),
        };
        windows().insert(hwnd as usize, shown);
        unsafe {
            let query = |object: *mut c_void, interface: usize| {
                let mut out = null_mut();
                let table = *(object as *const *const Unknown);
                let result =
                    ((*table).query_interface)(object as This, &INTERFACES[interface], &mut out);
                (result == S_OK).then_some(out)
            };
            let root = Provider::create(hwnd, ROOT);
            assert!(query(root, INVOKE).is_none());
            let fragment = query(root, FRAGMENT).unwrap() as This;
            let mut tabs = null_mut();
            assert_eq!(
                navigate(fragment, NavigateDirection_LastChild, &mut tabs),
                S_OK
            );
            let mut tab = null_mut();
            navigate(tabs as This, NavigateDirection_FirstChild, &mut tab);
            assert!(query(tab, FRAGMENT_ROOT).is_none() && query(tab, INVOKE).is_none());
            let item = query(tab, SELECTION_ITEM).unwrap() as This;
            let mut selected = 0;
            assert_eq!(is_selected(item, &mut selected), S_OK);
            assert_eq!(selected, 1);
            let simple = query(item as _, SIMPLE).unwrap();
            let mut kind = Variant::EMPTY;
            property(simple as This, UIA_ControlTypePropertyId, &mut kind);
            assert_eq!(
                (kind.kind, kind.value as i32),
                (3, UIA_TabItemControlTypeId)
            );

            windows().remove(&(hwnd as usize));
            assert_eq!(is_selected(item, &mut selected), ELEMENT_NOT_AVAILABLE);
            assert_eq!(add_ref::<SELECTION_ITEM>(item), 4);
            for left in (0..4).rev() {
                assert_eq!(release_one::<SELECTION_ITEM>(item), left);
            }
            release_one::<FRAGMENT>(tabs as This);
            assert_eq!(release_one::<SIMPLE>(root as This), 1);
            assert_eq!(release_one::<FRAGMENT>(fragment), 0);
        }
    }

    #[test]
    fn wanted_and_show_short_circuit_when_no_uia_client_listens() {
        // Unique fake HWND value used only as a HashMap key.
        let hwnd = (&raw const ROOT_VTABLE) as HWND;
        let initial = tree();
        windows().insert(
            hwnd as usize,
            Shown {
                tree: initial.clone(),
                events: Vec::new(),
            },
        );

        assert!(!wanted_with(hwnd, false));
        assert!(wanted_with(hwnd, true));

        let mut updated = initial.clone();
        updated.news[1] = "Updated notice".into();
        // When no UIA client is listening, show_with returns false and leaves stored state untouched.
        assert!(!show_with(hwnd, updated.clone(), false));
        {
            let map = windows();
            let shown = map.get(&(hwnd as usize)).unwrap();
            assert_eq!(shown.tree.news[1], "");
            assert!(shown.events.is_empty());
        }

        // Clean up fake entry.
        windows().remove(&(hwnd as usize));
        assert!(!wanted_with(hwnd, true));
    }

    #[test]
    fn uia_reports_focusable_offscreen_localized_type_and_automation_id() {
        let hwnd = (&raw const FRAGMENT_VTABLE) as HWND;
        let mut t = tree();
        t.elements.push(Element {
            key: 99,
            parent: 3,
            role: Role::Button,
            name: "Hidden".into(),
            area: [10, 10, 10, 20],
            selected: false,
            focusable: true,
        });
        windows().insert(
            hwnd as usize,
            Shown {
                tree: t,
                events: Vec::new(),
            },
        );
        unsafe {
            let btn = Provider::create(hwnd, 99) as This;
            let mut val = Variant::EMPTY;
            assert_eq!(
                property(btn, UIA_IsKeyboardFocusablePropertyId, &mut val),
                S_OK
            );
            assert_eq!((val.kind, val.value), (VT_BOOL, VARIANT_TRUE));
            assert_eq!(property(btn, UIA_IsOffscreenPropertyId, &mut val), S_OK);
            assert_eq!((val.kind, val.value), (VT_BOOL, VARIANT_TRUE));
            assert_eq!(
                property(btn, UIA_LocalizedControlTypePropertyId, &mut val),
                S_OK
            );
            assert_eq!(val.kind, VT_BSTR);
            SysFreeString(val.value as BSTR);
            assert_eq!(property(btn, UIA_AutomationIdPropertyId, &mut val), S_OK);
            assert_eq!(val.kind, VT_BSTR);
            SysFreeString(val.value as BSTR);

            let tab = Provider::create(hwnd, 4) as This;
            assert_eq!(
                property(tab, UIA_SelectionItemIsSelectedPropertyId, &mut val),
                S_OK
            );
            assert_eq!((val.kind, val.value), (VT_BOOL, VARIANT_TRUE));
            assert_eq!(property(tab, UIA_IsOffscreenPropertyId, &mut val), S_OK);
            assert_eq!((val.kind, val.value), (VT_BOOL, 0));

            let mut rect = Area::default();
            assert_eq!(area(btn.add(FRAGMENT), &mut rect), S_OK);
            assert!(rect.width >= 0.0 && rect.height >= 0.0);

            release_one::<SIMPLE>(tab);
            release_one::<SIMPLE>(btn);
        }
        windows().remove(&(hwnd as usize));
    }
}
