//! 虚拟图标层原型（ADR 0002）——一张自绘卡片浮在真实桌面上。
//!
//! 验证目标：真图标路线的替代基底手感上限——图标由我们绘制、悬停/按压
//! 响应无跨进程等待、双击打开走 shell。真图标只是磁盘上的数据，不再是视图。
//!
//! 试玩：悬停看响应、单击选中、双击打开、拖标题移动、Esc / 右键关闭。
//! 不移动任何真实图标、不写任何状态；关窗即无痕。
//!
//! 运行：cargo run -p nvdesk-bridge --example icon_layer_probe

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows_sys::core::{GUID, HRESULT, PCWSTR};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, ScreenToClient, SelectObject, SetBkMode, SetTextColor,
    SetWindowRgn, UpdateWindow, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DT_END_ELLIPSIS,
    DT_SINGLELINE, DT_VCENTER, DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL,
    HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, SHBindToParent, SHGetDesktopFolder, SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON,
    SHGFI_LARGEICON,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, DestroyIcon,
    DestroyWindow, DrawIconEx, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    HICON, HMENU, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TrackPopupMenuEx, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    DI_NORMAL, GWLP_USERDATA, HTCAPTION, HTCLIENT, IDC_ARROW, LWA_ALPHA, SW_SHOWNORMAL,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WNDCLASSW, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_NCHITTEST, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_POPUP, WS_VISIBLE,
};

/// WM_NULL is 0 and windows-sys does not export it by name.
const WM_NULL: u32 = 0;

/// Grid pitch: cells per row and the slot metrics (design px @96 DPI).
const COLS: usize = 3;
const MAX_ITEMS: usize = 12;
const PAD: i32 = 16;
const TITLE_H: i32 = 46;
const FOOTER_H: i32 = 30;
const CELL_W: i32 = 108;
const CELL_H: i32 = 106;

struct Item {
    path: PathBuf,
    label: String,
    icon: HICON,
}

struct Card {
    items: Vec<Item>,
    hover: Option<usize>,
    selected: Option<usize>,
    dpi: i32,
    font: HFONT,
    font_small: HFONT,
}

fn scale(dpi: i32, v: i32) -> i32 {
    v * dpi / 96
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (b as u32) << 16 | (g as u32) << 8 | r as u32
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Real desktop entries (user desktop + Public Desktop), dirs first, capped.
/// Hidden/system/desktop.ini are skipped — same hygiene as the organizer scan.
fn collect_items(max: usize) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(d) = dirs::desktop_dir() {
        roots.push(d);
    }
    roots.push(PathBuf::from(r"C:\Users\Public\Desktop"));

    let mut all: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let attrs = meta.file_attributes();
            if attrs & 0x4 != 0 || attrs & 0x2 != 0 {
                continue; // system / hidden
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            if name == "desktop.ini" {
                continue;
            }
            all.push(path);
        }
    }
    all.sort_by_key(|p| {
        (!p.is_dir(), p.file_stem().unwrap_or_default().to_string_lossy().to_lowercase())
    });

    // Dedupe by display label (user desktop shadows Public Desktop).
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in all {
        let label = label_of(&path);
        if seen.insert(label) {
            out.push(path);
        }
    }
    out.truncate(max);
    out
}

fn label_of(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_else(|| path.file_name().unwrap_or_default())
        .to_string_lossy()
        .to_string()
}

/// Real shell icon for one path (32 px large icon — the prototype skips the
/// jumbo/COM route on purpose, see ADR 0002 §7).
fn icon_for(path: &Path) -> HICON {
    let wide_path = wide(&path.to_string_lossy());
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SHGetFileInfoW(
            wide_path.as_ptr(),
            0,
            &mut info,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok != 0 && !info.hIcon.is_null() {
        info.hIcon
    } else {
        std::ptr::null_mut()
    }
}

fn window_size(rows: usize, dpi: i32) -> (i32, i32) {
    let w = scale(dpi, PAD * 2 + CELL_W * COLS as i32);
    let h = scale(dpi, TITLE_H + PAD + CELL_H * rows as i32 + FOOTER_H);
    (w, h)
}

fn cell_rect(card: &Card, index: usize) -> RECT {
    let dpi = card.dpi;
    let pad = scale(dpi, PAD);
    let title = scale(dpi, TITLE_H);
    let cw = scale(dpi, CELL_W);
    let ch = scale(dpi, CELL_H);
    let col = (index % COLS) as i32;
    let row = (index / COLS) as i32;
    let x = pad + col * cw;
    let y = title + pad + row * ch;
    RECT { left: x + 2, top: y + 2, right: x + cw - 2, bottom: y + ch - 2 }
}

fn index_at(card: &Card, x: i32, y: i32) -> Option<usize> {
    let dpi = card.dpi;
    let pad = scale(dpi, PAD);
    let title = scale(dpi, TITLE_H);
    let cw = scale(dpi, CELL_W);
    let ch = scale(dpi, CELL_H);
    if x < pad || y < title + pad {
        return None;
    }
    let col = (x - pad) / cw;
    let row = (y - title - pad) / ch;
    if col < 0 || col >= COLS as i32 || row < 0 {
        return None;
    }
    let index = (row as usize) * COLS + col as usize;
    if index < card.items.len() && row < (card.items.len() + COLS - 1) as i32 / COLS as i32 {
        Some(index)
    } else {
        None
    }
}

/// The hit cell under a cursor position given in CLIENT coordinates.
fn hover_from_cursor(hwnd: HWND, card: &mut Card) {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
        ScreenToClient(hwnd, &mut pt);
    }
    let index = index_at(card, pt.x, pt.y);
    if index != card.hover {
        card.hover = index;
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    }
}

unsafe fn draw_text(hdc: CardDC, text: &str, rect: &mut RECT, flags: u32) {
    let wide_text = wide(text);
    DrawTextW(hdc, wide_text.as_ptr(), (wide_text.len() - 1) as i32, rect, flags);
}

/// Alias so the paint code reads naturally; both are just HDC.
type CardDC = *mut std::ffi::c_void;

// ——— Native shell context menu (right-click) —————————————————————————————————
// windows-sys 0.61 exposes no shell COM interfaces (same situation as DXGI in
// engine probes), so we hand-roll the two vtables we need, exactly like the
// project's dxgi slot probe. Unused slots are usize placeholders that only
// keep the field offsets aligned with the real memory layout.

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
    lp_verb: *const u8, // MAKEINTRESOURCEA: the command id as a pointer
    lp_parameters: *const u8,
    lp_directory: PCWSTR,
    n_show: i32,
    dw_hot_key: u32,
    hicon: *mut std::ffi::c_void,
}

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

/// Pop Explorer's own context menu for one item. Returns true when a command
/// was invoked. Everything else (open, rename later, delete to recycle bin,
/// properties...) is the shell's native behaviour — that is the fidelity the
/// virtual layer buys with COM plumbing.
unsafe fn com_release(obj: *mut std::ffi::c_void) {
    if obj.is_null() {
        return;
    }
    let vtbl = *(obj as *mut *mut ShellFolderVtbl);
    ((*vtbl).release)(obj);
}

unsafe fn show_context_menu(hwnd: HWND, path: &Path, cursor_client: POINT) -> bool {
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
    let mut pt = cursor_client;
    ClientToScreen(hwnd, &mut pt);
    // TrackPopupMenu needs a foreground owner or it won't dismiss on outside click.
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenuEx(hmenu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, hwnd, std::ptr::null());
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
            n_show: SW_SHOWNORMAL,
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

unsafe fn paint(hwnd: HWND, card: &mut Card) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);

    // Double buffer: hover changes repaint the whole card; a direct paint on a
    // layered window would flicker.
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old_bmp = SelectObject(mem, bmp);

    let fill = |hdc: CardDC, rect: &RECT, color: u32| {
        let brush = CreateSolidBrush(color);
        FillRect(hdc, rect, brush);
        DeleteObject(brush);
    };

    // Backdrop + 2px rim (same dark glass family as the organizer cards).
    fill(mem, &rc, rgb(24, 28, 38));
    let rim = rgb(58, 66, 88);
    fill(mem, &RECT { left: 0, top: 0, right: w, bottom: 2 }, rim);
    fill(mem, &RECT { left: 0, top: h - 2, right: w, bottom: h }, rim);
    fill(mem, &RECT { left: 0, top: 0, right: 2, bottom: h }, rim);
    fill(mem, &RECT { left: w - 2, top: 0, right: w, bottom: h }, rim);

    // Title strip.
    SelectObject(mem, card.font);
    SetBkMode(mem, TRANSPARENT as i32);
    SetTextColor(mem, rgb(226, 230, 240));
    let mut title_rect = RECT { left: scale(card.dpi, PAD), top: 0, right: w - scale(card.dpi, PAD), bottom: scale(card.dpi, TITLE_H) };
    draw_text(mem, "nvdesk · 虚拟图标层原型", &mut title_rect, DT_SINGLELINE | DT_VCENTER);

    // Cells: fill, icon, label.
    let icon_size = scale(card.dpi, 44);
    for (index, item) in card.items.iter().enumerate() {
        let cell = cell_rect(card, index);
        if card.selected == Some(index) {
            fill(mem, &cell, rgb(48, 57, 78));
        } else if card.hover == Some(index) {
            fill(mem, &cell, rgb(36, 43, 60));
        }
        let cw = cell.right - cell.left;
        let cx = cell.left + (cw - icon_size) / 2;
        let cy = cell.top + scale(card.dpi, 12);
        if !item.icon.is_null() {
            DrawIconEx(mem, cx, cy, item.icon, icon_size, icon_size, 0, std::ptr::null_mut(), DI_NORMAL);
        } else {
            fill(mem, &RECT { left: cx, top: cy, right: cx + icon_size, bottom: cy + icon_size }, rgb(46, 54, 74));
        }
        let label_rect_y = cell.top + scale(card.dpi, 66);
        let mut label_rect = RECT { left: cell.left + scale(card.dpi, 4), top: label_rect_y, right: cell.right - scale(card.dpi, 4), bottom: cell.bottom - scale(card.dpi, 2) };
        SetTextColor(mem, if card.hover == Some(index) { rgb(240, 243, 250) } else { rgb(210, 216, 228) });
        draw_text(mem, &item.label, &mut label_rect, DT_SINGLELINE | DT_END_ELLIPSIS);
    }

    // Footer hint.
    SelectObject(mem, card.font_small);
    SetTextColor(mem, rgb(140, 148, 165));
    let rows = (card.items.len() + COLS - 1) / COLS;
    let mut footer_rect = RECT {
        left: scale(card.dpi, PAD),
        top: h - scale(card.dpi, FOOTER_H),
        right: w - scale(card.dpi, PAD),
        bottom: h,
    };
    draw_text(
        mem,
        &format!("双击打开 · Esc / 右键关闭 · {} 项", card.items.len()),
        &mut footer_rect,
        DT_SINGLELINE | DT_VCENTER,
    );
    let _ = rows;

    BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old_bmp);
    DeleteObject(bmp);
    DeleteDC(mem);
    EndPaint(hwnd, &mut ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Card;
    match msg {
        WM_PAINT if !state.is_null() => {
            paint(hwnd, &mut *state);
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER if !state.is_null() => {
            hover_from_cursor(hwnd, &mut *state);
            0
        }
        WM_LBUTTONDOWN if !state.is_null() => {
            let card = &mut *state;
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            ScreenToClient(hwnd, &mut pt);
            card.selected = index_at(card, pt.x, pt.y);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_LBUTTONDBLCLK if !state.is_null() => {
            let card = &mut *state;
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            ScreenToClient(hwnd, &mut pt);
            if let Some(index) = index_at(card, pt.x, pt.y) {
                let path = wide(&card.items[index].path.to_string_lossy());
                ShellExecuteW(hwnd, wide("open").as_ptr(), path.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
            }
            0
        }
        WM_KEYDOWN if wp == 0x1B => {
            // Esc — the probe is a guest on the desktop, it must always leave easily.
            DestroyWindow(hwnd);
            0
        }
        WM_RBUTTONUP if !state.is_null() => {
            let card = &mut *state;
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            let screen = pt;
            ScreenToClient(hwnd, &mut pt);
            if let Some(index) = index_at(card, pt.x, pt.y) {
                // Explorer's own menu for this item: open-with, properties,
                // delete-to-recycle-bin — the fidelity a virtual layer must keep.
                show_context_menu(hwnd, &card.items[index].path, screen);
                card.hover = None;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            } else {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_NCHITTEST if !state.is_null() => {
            let card = &mut *state;
            let mut pt = POINT { x: (lp & 0xFFFF) as u16 as i32, y: ((lp >> 16) & 0xFFFF) as u16 as i32 };
            ScreenToClient(hwnd, &mut pt);
            if pt.y < scale(card.dpi, TITLE_H) {
                HTCAPTION as isize
            } else {
                HTCLIENT as isize
            }
        }
        WM_DESTROY => {
            if !state.is_null() {
                let card = Box::from_raw(state);
                for item in &card.items {
                    if !item.icon.is_null() {
                        DestroyIcon(item.icon);
                    }
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            KillTimer(hwnd, 1);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    // Per-Monitor v2: the card must stay crisp on the 4K multi-monitor desktop
    // (same reasoning as engine ADR 0001).
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    }

    let paths = collect_items(MAX_ITEMS);
    if paths.is_empty() {
        eprintln!("[probe] no desktop items found");
        return;
    }
    let items: Vec<Item> = paths
        .into_iter()
        .map(|path| {
            let icon = icon_for(&path);
            Item { label: label_of(&path), path, icon }
        })
        .collect();

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("NvdeskIconLayerProbe");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinstance;
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpszClassName = class_name.as_ptr();
        RegisterClassW(&wc);

        let rows = (items.len() + COLS - 1) / COLS;
        let system_dpi = GetDpiForSystem() as i32;
        let (w, h) = window_size(rows, system_dpi);
        let title = wide("nvdesk icon layer probe");
        let hwnd = CreateWindowExW(
            (WS_EX_LAYERED | WS_EX_TOOLWINDOW) as u32,
            class_name.as_ptr(),
            title.as_ptr(),
            (WS_POPUP | WS_VISIBLE) as u32,
            scale(system_dpi, 100),
            scale(system_dpi, 180),
            w,
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            eprintln!("[probe] CreateWindowExW failed");
            return;
        }

        let real_dpi = GetDpiForWindow(hwnd) as i32;
        let font = CreateFontW(
            -scale(real_dpi, 13), 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32, wide("Segoe UI").as_ptr(),
        );
        let font_small = CreateFontW(
            -scale(real_dpi, 11), 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32, wide("Segoe UI").as_ptr(),
        );
        let card = Box::new(Card { items, hover: None, selected: None, dpi: real_dpi, font, font_small });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(card) as isize);

        if real_dpi != system_dpi {
            let (w, h) = window_size(rows, real_dpi);
            SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }

        SetLayeredWindowAttributes(hwnd, 0, 232, LWA_ALPHA);
        SetWindowRgn(
            hwnd,
            CreateRoundRectRgn(0, 0, w + 1, h + 1, scale(real_dpi, 24), scale(real_dpi, 24)),
            1,
        );
        SetTimer(hwnd, 1, 40, None);
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        println!("[probe] card open — hover / click / double-click / drag the title; Esc or right-click closes");

        let mut msg = Default::default();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        println!("[probe] closed");
    }
}
