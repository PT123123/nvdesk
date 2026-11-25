//! Native shell context menu for virtual-layer items (`IContextMenu`).
//!
//! windows-sys 0.61 ships no shell COM interfaces (the same situation that
//! forced the hand-rolled DXGI slot probe), so this module hand-rolls the two
//! vtables it needs — `IShellFolder` (ParseDisplayName + GetUIObjectOf) and
//! `IContextMenu` (QueryContextMenu + InvokeCommand) — with slot-aligned
//! placeholder fields for the untouched methods. The reward is full shell
//! fidelity: open-with, properties, delete-to-recycle-bin, send-to — every
//! verb the real desktop right-click offers, for icons a virtual layer draws
//! itself.
//!
//! Threading: the caller must have COM initialized (STA) on its thread. The
//! boxbg worker initializes COM once at thread start.

#![cfg(windows)]

use std::path::Path;

use windows_sys::core::{GUID, HRESULT, PCWSTR};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{SHBindToParent, SHGetDesktopFolder};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, PostMessageW, SetForegroundWindow, TrackPopupMenuEx, HMENU,
    TPM_RETURNCMD, TPM_RIGHTBUTTON,
};

/// WM_NULL is 0 and windows-sys does not export it by name.
const WM_NULL: u32 = 0;

const IID_ISHELLFOLDER: GUID = GUID {
    data1: 0x0002_14E6,
    data2: 0,
    data3: 0,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ICONTEXTMENU: GUID = GUID {
    data1: 0x0002_14E4,
    data2: 0,
    data3: 0,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

/// IShellFolder slots 0..=10; only `release`, `parse_display_name` and
/// `get_ui_object_of` are typed — the rest keep the offsets aligned.
#[repr(C)]
struct ShellFolderVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    parse_display_name: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        HWND,
        PCWSTR,
        *mut u32,
        *mut *mut ITEMIDLIST,
        *mut u32,
    ) -> HRESULT,
    enum_objects: usize,
    bind_to_object: usize,
    bind_to_storage: usize,
    compare_ids: usize,
    create_view_object: usize,
    get_attributes_of: usize,
    get_ui_object_of: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        HWND,
        u32,
        *const *const ITEMIDLIST,
        *const GUID,
        *mut u32,
        *mut *mut std::ffi::c_void,
    ) -> HRESULT,
}

/// Minimal CMINVOKECOMMANDINFO (56 bytes on x64 — matches the real layout).
#[repr(C)]
struct InvokeCommandInfo {
    cb_size: u32,
    f_mask: u32,
    hwnd: HWND,
    /// MAKEINTRESOURCEA: the command id as a pointer.
    lp_verb: *const u8,
    lp_parameters: *const u8,
    lp_directory: PCWSTR,
    n_show: i32,
    dw_hot_key: u32,
    hicon: *mut std::ffi::c_void,
}

/// IContextMenu slots 0..=4.
#[repr(C)]
struct ContextMenuVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    query_context_menu: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        HMENU,
        u32,
        u32,
        u32,
        u32,
    ) -> HRESULT,
    invoke_command: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const InvokeCommandInfo,
    ) -> HRESULT,
}

unsafe fn com_release(obj: *mut std::ffi::c_void) {
    if obj.is_null() {
        return;
    }
    let vtbl = *(obj as *mut *mut ShellFolderVtbl);
    ((*vtbl).release)(obj);
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Pop Explorer's own context menu for one item at a SCREEN point. Returns
/// true when a command was invoked.
pub fn show_item_menu(hwnd: HWND, path: &Path, screen: (i32, i32)) -> bool {
    unsafe { show_item_menu_inner(hwnd, path, screen) }
}

unsafe fn show_item_menu_inner(hwnd: HWND, path: &Path, screen: (i32, i32)) -> bool {
    let mut desktop: *mut std::ffi::c_void = std::ptr::null_mut();
    if SHGetDesktopFolder(&mut desktop) != 0 || desktop.is_null() {
        return false;
    }
    let desktop_vtbl = *(desktop as *mut *mut ShellFolderVtbl);
    let wide_path = wide(&path.to_string_lossy());
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    let mut eaten: u32 = 0;
    let parsed = ((*desktop_vtbl).parse_display_name)(
        desktop,
        std::ptr::null_mut(),
        wide_path.as_ptr(),
        &mut eaten,
        &mut pidl,
        std::ptr::null_mut(),
    );
    if parsed != 0 || pidl.is_null() {
        com_release(desktop);
        return false;
    }
    let mut parent: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
    if SHBindToParent(pidl, &IID_ISHELLFOLDER, &mut parent, &mut child) != 0 || parent.is_null() {
        CoTaskMemFree(pidl as *const std::ffi::c_void);
        com_release(desktop);
        return false;
    }
    let parent_vtbl = *(parent as *mut *mut ShellFolderVtbl);
    let mut menu_obj: *mut std::ffi::c_void = std::ptr::null_mut();
    let got = ((*parent_vtbl).get_ui_object_of)(
        parent,
        hwnd,
        1,
        std::ptr::addr_of!(child) as *const *const ITEMIDLIST,
        &IID_ICONTEXTMENU,
        std::ptr::null_mut(),
        &mut menu_obj,
    );
    // `child` aliases into `pidl`; the whole pidl list is freed once here.
    CoTaskMemFree(pidl as *const std::ffi::c_void);
    if got != 0 || menu_obj.is_null() {
        com_release(parent);
        com_release(desktop);
        return false;
    }
    let menu_vtbl = *(menu_obj as *mut *mut ContextMenuVtbl);

    let hmenu = CreatePopupMenu();
    ((*menu_vtbl).query_context_menu)(
        menu_obj,
        hmenu,
        0,
        1,
        0x7FFF,
        0, // CMF_NORMAL
    );
    // TrackPopupMenu needs a foreground owner or it won't dismiss on an
    // outside click (the classic MFC KB Q135788 note).
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenuEx(
        hmenu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        screen.0,
        screen.1,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    let mut invoked = false;
    if cmd > 0 {
        let info = InvokeCommandInfo {
            cb_size: std::mem::size_of::<InvokeCommandInfo>() as u32,
            f_mask: 0,
            hwnd,
            lp_verb: (cmd as usize - 1) as *const u8,
            lp_parameters: std::ptr::null(),
            lp_directory: std::ptr::null(),
            n_show: 1, // SW_SHOWNORMAL
            dw_hot_key: 0,
            hicon: std::ptr::null_mut(),
        };
        ((*menu_vtbl).invoke_command)(menu_obj, &info);
        invoked = true;
    }
    DestroyMenu(hmenu);
    ((*menu_vtbl).release)(menu_obj);
    com_release(parent);
    com_release(desktop);
    invoked
}
