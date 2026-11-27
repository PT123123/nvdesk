//! Organizer panel backgrounds (格子背景): translucent graphite cards above the
//! wallpaper, drawn with plain GDI + window regions so they are guaranteed to
//! composite on this 25H2 desktop. They are click-through: the user must keep
//! being able to open the folders inside the cards. The look is a dark glass
//! gradient tinted by the group accent, a 1 px hairline rim, and an in-card
//! header row (accent bar + title + count).
//!
//! Why two windows: the title strip is a separate hit-only overlay so the card
//! body can keep its icon click-through holes. Both surfaces blend through
//! `SetLayeredWindowAttributes` + `LWA_ALPHA`. Per-pixel alpha via
//! `UpdateLayeredWindow` was tried and rejected on this machine: it returns
//! success but composites nothing (probe example `ulw_probe` also invisible),
//! so the cards stay on the proven GDI path.
//!
//! Threading: Win32 destroys windows with their owning thread, so both windows
//! live on a dedicated worker thread that blocks on a command channel and
//! never exits.

#![cfg(windows)]

use crate::organizer::{LiveDrag, Panel, VirtualItem};
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::os::windows::ffi::OsStrExt;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CombineRgn, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateFontW, CreateRectRgn, CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, FillRect, FillRgn, FrameRgn, GetDC, InvalidateRect,
    RedrawWindow, ReleaseDC, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, DT_CENTER,
    DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, RDW_INVALIDATE, RDW_NOERASE,
    RDW_UPDATENOW, RGN_DIFF, RGN_OR, SRCCOPY,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;

// `SetWinEventHook` 不在 nvdesk-bridge 启用的 windows-sys feature 里，按 SDK
// 签名手写声明（user32）。
#[allow(non_snake_case)]
#[link(name = "user32")]
extern "system" {
    fn SetWinEventHook(
        event_min: u32,
        event_max: u32,
        module: *mut core::ffi::c_void,
        callback: Option<unsafe extern "system" fn(isize, u32, HWND, i32, i32, u32, u32)>,
        id_process: u32,
        id_thread: u32,
        flags: u32,
    ) -> isize;
}
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DispatchMessageW, DrawIconEx, FindWindowW, GetClientRect, GetWindow,
    GetWindowRect, GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, LoadCursorW,
    PeekMessageW,
    PostMessageW, RegisterClassW,
    SetCursor, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
    LWA_ALPHA,
    ShowWindow, TrackPopupMenu, TranslateMessage, CS_DBLCLKS, DI_NORMAL, GWLP_USERDATA,
    GW_HWNDPREV, HICON, HTCLIENT, HWND_TOP, IDC_ARROW, IDC_SIZEALL,
    MF_SEPARATOR, MF_STRING, PM_REMOVE, SC_MINIMIZE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_HIDE, SW_SHOWNA, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_TOPALIGN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCDESTROY, WM_NCHITTEST, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_SYSCOMMAND,
    WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOPARENTNOTIFY, WS_EX_TOOLWINDOW, WS_POPUP,
};

/// Panel corner radius (design px, scaled by DPI).
const RADIUS: i32 = 16;
/// WM_MOUSELEAVE is 0x02A3; windows-sys does not export it by name.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// WM_ERASEBKGND (0x0014), same situation.
const WM_ERASEBKGND: u32 = 0x0014;

// --- palette: dark glass card + per-group accent ----------------------------
// The old look was near-white frost (#FFF-ish gradient at ~58 % alpha) with a
// white title pill and BROWN hover/selection washes. On a photo wallpaper that
// read as milky smudge + orange sticker. The redesign commits to one material:
// a deep neutral graphite panel (like Win11 mica/vibrancy), a hairline light
// rim, and the group's accent colour used sparingly (header bar, hover/press
// wash, selection edge). All colours are Windows COLORREF `0x00BBGGRR`.
const CARD_TOP_RGB: u32 = 0x002C_26_23; // #23262C
const CARD_BOTTOM_RGB: u32 = 0x001D_18_16; // #16181D
const CARD_MID_RGB: u32 = 0x0036_2F_2B; // #2B2F36 — base for hover/selection washes
/// Accent tint strength at the top of the fill.
const TINT_TOP: f32 = 0.10;
/// Wash strengths for icon cells, blended from `CARD_MID_RGB` towards the
/// group accent.
const WASH_HOVER: f32 = 0.14;
const WASH_SELECTED: f32 = 0.26;
/// Fallback accent for cards without a configured colour.
const ACCENT_DEFAULT: u32 = 0x00FF_B4_7F; // #7FB4FF

// --- header row --------------------------------------------------------------
/// Header strip: accent bar + bold title + muted count, then a hairline
/// divider. It replaces the floating white capsule (an iOS-ism that fought the
/// card corners); the whole strip is still the drag handle.
const HEADER_PAD_X: i32 = 12;
const HEADER_TOP_PAD: i32 = 6;
const HEADER_H: i32 = 34;
const BAR_W: i32 = 4;
const BAR_H: i32 = 16;
const BAR_GAP: i32 = 8;
const TITLE_FONT_H: i32 = -15;
const TEXT_TITLE_RGB: u32 = 0x00F7_F4_F2; // #F2F4F7
const TEXT_MUTED_RGB: u32 = 0x00AE_A3_9A; // #9AA3AE

/// Icon cells: 52 px artwork (design) inside the measured lattice cell, light
/// slate label that flips to white on hover/selection.
const ICON_SIZE: i32 = 52;
const ICON_TOP_PAD: i32 = 10;
const CELL_RADIUS: i32 = 8;
const LABEL_TEXT_RGB: u32 = 0x00D8_CF_C9; // #C9CFD8
const LABEL_TEXT_HOT_RGB: u32 = 0x00FF_FF_FF;

/// Pointer travel (px) before a press becomes a drag. Below it the gesture is
/// a click: too small a threshold made hand jitter on a plain click commit a
/// one-cell card move.
const DRAG_THRESHOLD_PX: i32 = 10;
/// How long a released drag holds its snapped cell while the daemon re-arranges
/// the real icons (a cross-process arrange with shoves can take seconds).
const PENDING_HOLD_MS: u64 = 10_000;
/// Fill fallback opacity if a panel arrives without one: 70 % — the dark
/// graphite only reads as a deliberate panel when the wallpaper stays mostly
/// behind it.
const FILL_ALPHA: u8 = 178;
/// Rim: a single soft hairline painted into the fill bitmap (its brightness is
/// modulated by the same per-pixel pass as everything else).
const RIM_RGB: u32 = 0x00FF_FA_F7; // #F7FAFF
/// Re-assert/re-paint cadence while cards are on screen. Short enough that a
/// card hidden by the desktop or a fullscreen app comes back imperceptibly.
const REFRESH_MS: u64 = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Card bodies: gradient, shadow, rim, headers, icons — one bitmap.
    Fill = 0,
    /// Header-strip hit overlay (drag / double-click); paints nothing.
    Title = 1,
}

impl Kind {
    fn class(self) -> &'static str {
        match self {
            Kind::Fill => "nvdesk_boxbg",
            Kind::Title => "nvdesk_boxtitle",
        }
    }
}

/// One header strip: the drag handle and the painted title row of a card.
#[derive(Clone)]
struct Header {
    /// Strip rect in window-local coords (the click/drag hit area).
    rect: RECT,
    /// Group title without the "· N 项" count.
    title: String,
    /// Count suffix ("12 项"), drawn muted; empty when absent.
    count: String,
    /// Resolved accent colour for washes/bar.
    accent: u32,
    /// Owning panel so the strip drives the same drag state as the body.
    panel: usize,
}

/// Painted data owned by one window (freed on WM_NCDESTROY / replacement).
/// Clone is used for the untouched drag-frame base copy.
#[derive(Clone)]
struct PaintData {
    kind: Kind,
    /// Header strips (window-local). Title window uses them as pure hit
    /// regions; Fill paints them.
    headers: Vec<Header>,
    /// Physical-pixel scale shared with the virtual grid (1.0 at 96 DPI).
    scale: f32,
    /// Per-panel fill rect (client coords) and its accent colour.
    fills: Vec<(RECT, u32)>,
    /// Card hit rects (window-local) for hover / click / drag, in the same
    /// order as `fills`. Only the Fill window needs these.
    cards: Vec<RECT>,
    /// Full panel data (labels for the details menu). Fill window only.
    panels: Vec<Panel>,
    /// Virtual-mode self-drawn cells (window-local rects). Fill window only;
    /// empty in classic real-icon mode.
    icon_cells: Vec<IconCell>,
    /// Window origin in screen coords, used to translate hit-test points.
    origin: (i32, i32),
}

/// One self-drawn icon cell of a virtual card (window-local rect).
#[derive(Clone)]
struct IconCell {
    rect: RECT,
    label: String,
    path: std::path::PathBuf,
    icon: HICON,
    /// Owning card, needed by the per-card item menu.
    panel: usize,
    /// Group accent for the hover/selection wash.
    accent: u32,
}

/// Hovered virtual item, keyed by its real path rather than a slot index. A
/// rescan shifts slots around; an index would light up the wrong file.
static HOVER_ITEM: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// Single-click selection. Distinct from hover: hover follows the pointer and
/// vanishes on leave, while selection persists until another cell (or empty
/// desktop) is clicked. Path-keyed so rearranging the cards never selects a
/// different file, and stale entries can be pruned after a rescan.
static SELECTED_ITEM: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// Drop hover/selection that points at a file deleted by the rescan. Keeping
/// a stale path would silently highlight nothing, but leaving the mutex stuck
/// on it makes the next same-named file look selected before it is clicked.
fn prune_item_state(items: &HashMap<String, Vec<crate::organizer::VirtualItem>>) {
    let still_there = |path: &std::path::PathBuf| {
        items
            .values()
            .any(|card| card.iter().any(|item| &item.path == path))
    };
    let mut hover = HOVER_ITEM.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = hover.as_ref() {
        if !still_there(path) {
            *hover = None;
        }
    }
    drop(hover);
    let mut selected = SELECTED_ITEM.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = selected.as_ref() {
        if !still_there(path) {
            *selected = None;
        }
    }
}

/// Process-wide shell icon cache (path → (last-write tick, 32px HICON)).
/// The write timestamp is part of the cache entry: without it a replaced file
/// (or a file deleted and recreated with the same name) keeps showing the
/// stale icon for the whole daemon lifetime — especially visible after the
/// native context menu's "delete to recycle bin".
/// Cache entries hold (mtime in nanoseconds, HICON, last use) so a file
/// replaced within the same second still refreshes, and bounded so a long
/// daemon lifetime cannot accumulate hundreds of leaked GDI handles.
/// Jumbo icons are ~256 KB each (32 bpp, 256×256), so the cache stays small:
/// 96 entries ≈ 25 MB of GDI objects, well under the report's texture budget.
const ICON_CACHE_LIMIT: usize = 96;
static ICON_CACHE: OnceLock<Mutex<HashMap<String, (u128, isize, std::time::Instant)>>> =
    OnceLock::new();

fn file_stamp(path: &std::path::Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

// shell32's `SHGetImageList`: the system's own icon image lists.
#[allow(non_snake_case)]
#[link(name = "shell32")]
extern "system" {
    fn SHGetImageList(
        i_image_list: i32,
        riid: *const windows_sys::core::GUID,
        ppv: *mut *mut std::ffi::c_void,
    ) -> i32;
}

/// `IImageList` vtable prefix, per commoncontrols.idl: after the three IUnknown
/// slots come Add, ReplaceIcon, SetOverlayImage, Replace, AddMasked, Draw,
/// Remove — and **GetIcon** at slot 10. Only that method is used here.
#[repr(C)]
struct ImageListVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    _add: usize,
    _replace_icon: usize,
    _set_overlay_image: usize,
    _replace: usize,
    _add_masked: usize,
    _draw: usize,
    _remove: usize,
    get_icon: unsafe extern "system" fn(*mut std::ffi::c_void, i32, u32, *mut HICON) -> i32,
}

const IID_IUNKNOWN: windows_sys::core::GUID = windows_sys::core::GUID {
    data1: 0,
    data2: 0,
    data3: 0,
    data4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46],
};
// SHIL_EXTRALARGE / SHIL_JUMBO from shellapi.h.
const SHIL_EXTRALARGE: i32 = 2;
const SHIL_JUMBO: i32 = 4;

/// One icon from a shell image list (`jumbo` = 256 px, `extralarge` = 48 px),
/// handed back as an HICON the caller owns.
///
/// `SHGetFileInfoW` can only produce the 32 px large icon, which the cards
/// upscale to ~66 px on a 150 % display — the softness that made the folder
/// icons look smudged. The image list keeps the real resource behind the icon.
unsafe fn image_list_icon(index: i32, list_id: i32) -> Option<HICON> {
    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    if SHGetImageList(list_id, &IID_IUNKNOWN, &mut ptr) < 0 || ptr.is_null() {
        return None;
    }
    let vtbl = *(ptr as *mut *mut ImageListVtbl);
    let mut icon: HICON = std::ptr::null_mut();
    // ILD_NORMAL: no transparency flags, the icon carries its own alpha.
    let hr = ((*vtbl).get_icon)(ptr, index, 0, &mut icon);
    ((*vtbl).release)(ptr);
    if hr >= 0 && !icon.is_null() {
        Some(icon)
    } else {
        None
    }
}

/// The best available icon for `path`: jumbo, then extra-large, then the plain
/// 32 px large icon as a last resort.
fn cached_icon(path: &std::path::Path) -> HICON {
    let key = path.to_string_lossy().to_string();
    let stamp = file_stamp(path);
    let cache = ICON_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(old_stamp, icon, _)) = guard.get(&key) {
        if old_stamp == stamp {
            return icon as isize as HICON;
        }
        // File changed under us: drop the old HICON before replacing it.
        if icon != 0 {
            unsafe {
                DestroyIcon(icon as isize as HICON);
            }
        }
    }
    let wide_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // Preferred route: the file's own entry in the shell's image lists, so a
    // folder keeps its real icon resource (and its overlays) instead of the
    // fixed 32 px bitmap `SHGetFileInfoW` hands out.
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    const SHGFI_SYSICONINDEX: u32 = 0x4000;
    let index = unsafe {
        let ok = SHGetFileInfoW(
            wide_path.as_ptr(),
            0,
            &mut info,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX,
        );
        if ok != 0 {
            info.iIcon
        } else {
            -1
        }
    };

    let mut fetched: Option<HICON> = None;
    if index >= 0 {
        fetched = unsafe { image_list_icon(index, SHIL_JUMBO) }
            .or_else(|| unsafe { image_list_icon(index, SHIL_EXTRALARGE) });
    }

    // Last resort: the classic 32 px large icon.
    if fetched.is_none() {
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
            fetched = Some(info.hIcon);
        }
    }
    let icon = fetched.map(|icon| icon as isize).unwrap_or(0);
    if guard.len() >= ICON_CACHE_LIMIT {
        let oldest = guard
            .iter()
            .min_by_key(|(_, (_, _, last_use))| *last_use)
            .map(|(k, _)| k.clone());
        if let Some(old_key) = oldest {
            if let Some((_, old_icon, _)) = guard.remove(&old_key) {
                if old_icon != 0 {
                    unsafe {
                        DestroyIcon(old_icon as isize as HICON);
                    }
                }
            }
        }
    }
    guard.insert(key, (stamp, icon, std::time::Instant::now()));
    icon as isize as HICON
}

/// The icon cell under a window-local point, if any.
fn item_under<'a>(data: &'a PaintData, x: i32, y: i32) -> Option<&'a IconCell> {
    data.icon_cells
        .iter()
        .find(|c| x >= c.rect.left && x < c.rect.right && y >= c.rect.top && y < c.rect.bottom)
}

/// The three card windows, published by the worker so the wnd proc can
/// invalidate all of them when hover / drag state changes.
// Raw isize handles (not HWND/*mut c_void) so the state is Send across the
// worker thread boundary.
static WINDOWS: OnceLock<Mutex<(isize, isize)>> = OnceLock::new();

fn windows() -> &'static Mutex<(isize, isize)> {
    WINDOWS.get_or_init(|| Mutex::new((0, 0)))
}

fn repaint_cards() {
    count_event("rc");
    // Only the fill window owns pixels; the title overlay never repaints.
    let wins = *windows().lock().unwrap_or_else(|e| e.into_inner());
    for handle in [wins.0] {
        if handle == 0 {
            continue;
        }
        unsafe {
            RedrawWindow(
                handle as HWND,
                std::ptr::null(),
                std::ptr::null_mut(),
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_NOERASE,
            )
        };
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn hash_update(hash: u64, bytes: &[u8]) -> u64 {
    let mut hash = hash;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Content digest of one card's virtual items. An item *count* alone misses
/// renames and same-count replacements, so a directory change that swaps two
/// files would leave the old icon/label painted forever. `None` (real-icon
/// mode) is 0; an empty virtual card still gets the non-zero FNV seed.
fn virtual_items_digest(items: Option<&[VirtualItem]>) -> u64 {
    let Some(items) = items else {
        return 0;
    };
    let mut sorted: Vec<&VirtualItem> = items.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.label.cmp(&b.label)));
    let mut hash = FNV_OFFSET;
    for item in sorted {
        hash = hash_update(hash, item.path.to_string_lossy().as_bytes());
        hash = hash_update(hash, &[0]);
        hash = hash_update(hash, item.label.as_bytes());
        hash = hash_update(hash, &[0]);
    }
    hash
}

/// Layout signature: repaint only when the cards actually change (the second
/// element tracks whether the region currently carries icon holes — drag
/// frames skip them, so the flag forces a rebuild on the drag↔hold flips).
/// The per-panel trailing u64 is a content digest of the virtual items:
/// it forces a rebuild on renames as well as count changes, and distinguishes
/// virtual cards from real-icon panels (digest 0).
#[derive(Debug, Clone, PartialEq)]
struct Signature(
    Vec<(i32, i32, i32, i32, Option<String>, Option<u32>, u8, u64)>,
    bool,
);

struct RenderState {
    fill: Option<HWND>,
    title: Option<HWND>,
    signature: Option<Signature>,
    panels: Vec<Panel>,
    /// Virtual-mode payloads keyed by raw group title (ADR 0002): when a card
    /// has entries here, the painter draws its own icons and labels and the
    /// real icon layer is hidden. Empty map = classic real-icon mode.
    items: HashMap<String, Vec<VirtualItem>>,
    /// Last painted drag frame (card index, dx, dy) — skips repaints while a
    /// released drag holds the same snapped cell.
    last_active: Option<(usize, i32, i32)>,
    /// Live drag follower (dedicated thread) + the last cell offset queued
    /// for it. Some only while the button is down.
    live: Option<(LiveDrag, i32, i32)>,
    /// Last layered-window alpha pair actually applied (fill, title). Setting
    /// `SetLayeredWindowAttributes` again with the same value re-composites the
    /// surface for nothing and reads as a per-second blink, so it is guarded.
    chrome: Option<(u8, u8)>,
    /// Window-local origin of the current fill paint data (== window left/top).
    origin: (i32, i32),
    /// While a drag is live the band window is kept larger than the tight card
    /// union so following the pointer doesn't resize the layered surface every
    /// few frames (a resize forces a full DWM re-composite and feels janky).
    drag_pad: Option<(i32, i32, i32, i32)>,
}

enum BgCmd {
    Show(Vec<Panel>),
    ShowVirtual(Vec<Panel>, HashMap<String, Vec<VirtualItem>>),
    /// Watchdog refresh after a desktop directory change: update the payload
    /// but keep an in-flight drag and its snap-back hold intact.
    RefreshVirtual(Vec<Panel>, HashMap<String, Vec<VirtualItem>>),
    Hide,
}

static CMD_TX: OnceLock<Mutex<Sender<BgCmd>>> = OnceLock::new();

// --- mouse interaction --------------------------------------------------------

/// Events the card chrome sends back to the daemon (re-arrange / hide / move).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoxEvent {
    Rearrange,
    HideCards,
    /// Commit a drag of ONE card (chunk): the key is the panel's full title
    /// ("文件夹 · 12 项 (1/3)"), not the bare group, so split chunks move
    /// independently instead of hauling their siblings along.
    MoveCard {
        title: String,
        dx_cells: i32,
        dy_cells: i32,
    },
}

static EVENT_TX: OnceLock<Mutex<Sender<BoxEvent>>> = OnceLock::new();

/// Register the daemon's event receiver. Safe to call once.
pub fn set_event_sender(tx: Sender<BoxEvent>) -> Result<()> {
    EVENT_TX
        .set(Mutex::new(tx))
        .map_err(|_| anyhow!("boxbg event sender already set"))
}

fn emit(ev: BoxEvent) {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(ev);
    }
}

#[derive(Default)]
struct UiState {
    drag: Option<Drag>,
    /// Released drag held at its snapped cell until the daemon publishes the
    /// re-arranged layout; prevents the "snap back, then jump" flicker.
    pending: Option<Drag>,
    pending_at: Option<std::time::Instant>,
}

#[derive(Clone)]
struct Drag {
    card: usize,
    start_x: i32,
    start_y: i32,
    dx: i32,
    dy: i32,
    /// Started on the header strip: a plain release stays silent (the header's
    /// gestures are drag and double-click, not the body's click menu).
    from_header: bool,
}

static UI: OnceLock<Mutex<UiState>> = OnceLock::new();

fn ui() -> &'static Mutex<UiState> {
    UI.get_or_init(|| Mutex::new(UiState::default()))
}

const MENU_SETTINGS: usize = 1001;
const MENU_REARRANGE: usize = 1002;
const MENU_HIDE: usize = 1003;
const MENU_ITEM_BASE: usize = 2000;

/// Show (or refresh) the panel backgrounds for one layout.
pub fn show(panels: &[Panel]) -> Result<()> {
    send(BgCmd::Show(panels.to_vec()))
}

/// Show the panel backgrounds in VIRTUAL mode: each card with an entry in
/// `items` draws its own icons and labels (the real desktop icon layer is
/// hidden by the organizer). Cards without an entry keep the real-icon path.
pub fn show_virtual(panels: &[Panel], items: HashMap<String, Vec<VirtualItem>>) -> Result<()> {
    send(BgCmd::ShowVirtual(panels.to_vec(), items))
}

/// Refresh virtual cards after the desktop directory changed. Unlike
/// `show_virtual`, this preserves drag state and selection so a file arriving
/// while the user is moving a card cannot cancel the gesture.
pub fn refresh_virtual(panels: &[Panel], items: HashMap<String, Vec<VirtualItem>>) -> Result<()> {
    send(BgCmd::RefreshVirtual(panels.to_vec(), items))
}

/// True while a card drag (or its post-release snap-back hold) is active. The
/// daemon uses this to defer an automatic rescan rather than fight the user.
pub fn is_interacting() -> bool {
    let state = ui().lock().unwrap_or_else(|e| e.into_inner());
    state.drag.is_some() || state.pending.is_some()
}

/// Hide the panel windows (icon restore is the caller's business).
pub fn hide() {
    let _ = send(BgCmd::Hide);
}

/// Watchdog: re-bottom + repaint after display changes / Explorer restarts.
/// Cheap enough for the shell's 2s monitor poll.
pub fn reassert(panels: &[Panel]) {
    let _ = send(BgCmd::Show(panels.to_vec()));
}

fn send(cmd: BgCmd) -> Result<()> {
    let tx = worker();
    tx.send(cmd)
        .map_err(|_| anyhow!("boxbg worker thread is gone"))
}

fn worker() -> std::sync::MutexGuard<'static, Sender<BgCmd>> {
    let lock = CMD_TX.get_or_init(|| {
        let (tx, rx) = channel::<BgCmd>();
        std::thread::Builder::new()
            .name("nvdesk-boxbg".into())
            .spawn(move || worker_loop(rx))
            .expect("spawn boxbg thread");
        Mutex::new(tx)
    });
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn worker_loop(rx: std::sync::mpsc::Receiver<BgCmd>) {
    unsafe {
        SetProcessDpiAwarenessContext(-4isize as _);
        // The shell context menu (virtual items) needs COM on this thread.
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        hook_shell_events();
    }
    let mut state = RenderState {
        fill: None,
        title: None,
        signature: None,
        panels: Vec::new(),
        items: HashMap::new(),
        last_active: None,
        live: None,
        chrome: None,
        origin: (0, 0),
        drag_pad: None,
    };
    let mut last_refresh = std::time::Instant::now();
    let mut was_dragging = false;
    loop {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                BgCmd::Show(panels) => {
                    {
                        let mut guard = ui().lock().unwrap_or_else(|e| e.into_inner());
                        guard.pending = None;
                        guard.pending_at = None;
                    }
                    state.items.clear();
                    state.panels = panels;
                    state.last_active = None;
                    state.live = None;
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, false, true) {
                        tracing::warn!(error = %error, "boxbg show failed");
                    }
                    last_refresh = std::time::Instant::now();
                }
                BgCmd::ShowVirtual(panels, items) => {
                    {
                        let mut guard = ui().lock().unwrap_or_else(|e| e.into_inner());
                        guard.pending = None;
                        guard.pending_at = None;
                    }
                    state.items = items;
                    state.panels = panels;
                    state.last_active = None;
                    state.live = None;
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, false, true) {
                        tracing::warn!(error = %error, "boxbg show_virtual failed");
                    }
                    last_refresh = std::time::Instant::now();
                }
                BgCmd::RefreshVirtual(panels, items) => {
                    state.items = items;
                    state.panels = panels;
                    // Intentionally keep pending/live/last_active: a file
                    // created mid-drag must not make the card snap back.
                    prune_item_state(&state.items);
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, false, true) {
                        tracing::warn!(error = %error, "boxbg virtual refresh failed");
                    }
                    last_refresh = std::time::Instant::now();
                }
                BgCmd::Hide => {
                    hide_all(&state);
                    state.panels.clear();
                    state.items.clear();
                    state.signature = None;
                    state.last_active = None;
                    state.live = None;
                }
            }
        }
        let mut msg = Default::default();
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // A shell z-order event (Win+D, minimize/restore of any window) can put
        // the cards behind the wallpaper. Re-assert immediately instead of
        // waiting for the periodic refresh; `force=false` keeps it cheap when
        // nothing about the layout changed.
        if SHELL_NUDGE.swap(false, std::sync::atomic::Ordering::Relaxed)
            && !state.panels.is_empty()
        {
            let panels = state.panels.clone();
            if let Err(error) = show_on_worker(&mut state, &panels, false, true) {
                tracing::warn!(error = %error, "boxbg re-assert failed");
            }
            last_refresh = std::time::Instant::now();
        }
        // Mouse interaction is driven here rather than in the window proc: a
        // single 30 ms poll handles hover-highlight (including entering from
        // / leaving to an icon hole) and live drag feedback in one place.
        if !state.panels.is_empty() {
            let (drag, pending, pending_at) = {
                let guard = ui().lock().unwrap_or_else(|e| e.into_inner());
                (guard.drag.clone(), guard.pending.clone(), guard.pending_at)
            };
            let expired = pending.is_some()
                && pending_at
                    .map(|at| at.elapsed() >= std::time::Duration::from_millis(PENDING_HOLD_MS))
                    .unwrap_or(true);
            if expired {
                let mut guard = ui().lock().unwrap_or_else(|e| e.into_inner());
                guard.pending = None;
                guard.pending_at = None;
            }
            let has_hold = !expired && pending.is_some();
            let drag_card = drag.as_ref().map(|d| d.card);
            let active = drag.clone().or(pending);
            if let Some(active) = &active {
                // A press that never crosses the movement threshold is a plain
                // click, not a drag: skip the drag machinery entirely so a
                // simple click doesn't pad/rebase the window (that read as a
                // jump). Pending holds always repaint (post-release snap).
                let engaged = has_hold || active.dx.abs() > DRAG_THRESHOLD_PX || active.dy.abs() > DRAG_THRESHOLD_PX;
                // The glass tracks the pointer smoothly; the icons follow in
                // whole cells behind it (live drag on its own thread) and the
                // release snaps to the nearest cell. Drag frames only move the
                // dragged panel's tile — no region rebuild, no re-render (the
                // old path re-punched ~90 holes and repainted every icon per
                // frame, which was the drag jank).
                let key = (active.card, active.dx, active.dy);
                let refresh_due =
                    last_refresh.elapsed() >= std::time::Duration::from_millis(REFRESH_MS);
                if engaged && (state.last_active != Some(key) || refresh_due) {
                    count_event("drag");
                    unsafe { drag_repaint(&mut state, active) };
                    last_refresh = std::time::Instant::now();
                }
                // Carry the REAL icons along cell by cell on the follower
                // thread (fire-and-forget; the arrange on release re-verifies
                // everything). The parked drag watcher must not see these
                // transient positions — the follower holds ARRANGING.
                if let Some(card) = drag_card {
                    let is_virtual = state
                        .panels
                        .get(card)
                        .map(|p| state.items.get(&p.title).is_some_and(|i| !i.is_empty()))
                        .unwrap_or(false);
                    if is_virtual {
                        // ADR 0002 route A: virtual cards own their icons —
                        // NOTHING may move the real desktop icons. The glass
                        // still follows the pointer (smooth), the release
                        // commits the cell offset via MoveCard as usual.
                        state.live = None;
                    } else {
                        let (cw, ch) = state.panels.get(card).map(|p| p.cell).unwrap_or((75, 122));
                        let (cells_x, cells_y) = (
                            ((active.dx as f32 / cw.max(1) as f32).round() as i32),
                            ((active.dy as f32 / ch.max(1) as f32).round() as i32),
                        );
                        let mut live = state.live.take();
                        if live.is_none() {
                            // Start tracking from the BASE plan (0,0) — exactly what
                            // the follower thread assumes its icons sit at. Seeding
                            // with the current cells instead would swallow the first
                            // shift of a fast flick (first frame already >0 cells),
                            // leaving the icons behind until the NEXT cell change.
                            live = crate::organizer::begin_live_drag()
                                .ok()
                                .map(|handle| (handle, 0, 0));
                        }
                        if let Some((handle, from_x, from_y)) = &mut live {
                            if (*from_x, *from_y) != (cells_x, cells_y) {
                                if let Some(group) =
                                    state.panels.get(card).map(|p| p.group_title.clone())
                                {
                                    handle.shift(&state.panels, &group, (cells_x, cells_y));
                                }
                                *from_x = cells_x;
                                *from_y = cells_y;
                            }
                        }
                        state.live = live;
                    }
                }
                state.last_active = Some(key);
                was_dragging = true;
            } else {
                state.live = None;
                state.last_active = None;
                if was_dragging {
                    // Snap back to the real layout; the daemon re-arranges the
                    // icons to the committed cells in parallel. Drag frames
                    // painted hole-less regions — the signature's holes flag
                    // differs, so this repaint rebuilds them.
                    was_dragging = false;
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, true, true) {
                        tracing::warn!(error = %error, "boxbg drag restore failed");
                    }
                }
                // Keep the cards on screen without waiting for the daemon's
                // 2 s poll. Progman can raise itself above them when a
                // fullscreen app or "show desktop" ends, and a layered window
                // whose surface was discarded paints nothing until invalidated.
                if last_refresh.elapsed() >= std::time::Duration::from_millis(REFRESH_MS) {
                    last_refresh = std::time::Instant::now();
                    // Recover from the shell raising Progman above the cards
                    // (fullscreen app ending, Win+D), but without forcing a
                    // region rebuild: `force` made this repaint every second and
                    // the erase in RedrawWindow turned it into a visible blink.
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, false, true) {
                        tracing::warn!(error = %error, "boxbg refresh failed");
                    }
                }
            }
        }
        // Faster poll while a drag is live so the glass tracks the pointer
        // tightly; idle keeps the cheap 30 ms cadence.
        let tick = if ui().lock().unwrap_or_else(|e| e.into_inner()).drag.is_some() {
            16
        } else {
            30
        };
        std::thread::sleep(std::time::Duration::from_millis(tick));
    }
}

fn hide_all(state: &RenderState) {
    // Our own hide must go through; only the shell's show-desktop hides are
    // refused (see WM_WINDOWPOSCHANGING).
    ALLOW_HIDE.store(true, std::sync::atomic::Ordering::Relaxed);
    for hwnd in [state.fill, state.title].into_iter().flatten() {
        unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    ALLOW_HIDE.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// The engine's video-wallpaper window (raised, bottom band). Virtual cards
/// anchor directly above it so they ride on top of the video.
fn engine_video_window() -> HWND {
    let class: Vec<u16> = "nvdesk_engine_window"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe { FindWindowW(class.as_ptr(), std::ptr::null_mut()) }
}

/// Set while we hide the cards ourselves so the veto in
/// `WM_WINDOWPOSCHANGING` does not block it.
static ALLOW_HIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Shell z-order events set this; the worker loop re-asserts the band on it
/// instead of waiting for the next periodic refresh (which was up to a second
/// late — Win+D looked like the cards had been hidden).
static SHELL_NUDGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;

unsafe extern "system" fn shell_event_hook(
    _hook: isize,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if matches!(
        event,
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND
    ) {
        SHELL_NUDGE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Install the shell-event hooks on the worker thread. The callbacks are only
/// delivered while the thread pumps messages, which the worker loop does every
/// ~30 ms, so re-assertion lands within a frame of the shell moving.
unsafe fn hook_shell_events() {
    [
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MINIMIZESTART,
        EVENT_SYSTEM_MINIMIZEEND,
    ]
    .iter()
    .for_each(|event| {
        let _ = SetWinEventHook(
            *event,
            *event,
            std::ptr::null_mut(),
            Some(shell_event_hook),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
    });
}

fn show_on_worker(
    state: &mut RenderState,
    panels: &[Panel],
    force: bool,
    with_holes: bool,
) -> Result<()> {
    // Virtual cards (ADR 0002) ride on top of the engine's video layer and
    // never touch Explorer's shell, so they skip the shell-health gate and
    // anchor on the engine's raised video window instead of the desktop host.
    let virtual_mode = state.items.values().any(|items| !items.is_empty());
    let host = if virtual_mode {
        engine_video_window()
    } else {
        crate::icons::shell_host_window() as HWND
    };
    // Virtual cards anchor on the ENGINE window. If it is not up yet (or
    // crashed/restarted), the old code fell through with a NULL host and
    // placed the cards at HWND_TOP — on top of every application window.
    // Keep the payload and wait for the engine to come back.
    if host.is_null() {
        hide_all(state);
        state.signature = None;
        return Ok(());
    }
    if panels.is_empty() {
        hide_all(state);
        state.signature = None;
        return Ok(());
    }
    let mut left = i32::MAX;
    let mut top = i32::MAX;
    let mut right = i32::MIN;
    let mut bottom = i32::MIN;
    for p in panels {
        left = left.min(p.rect_screen.0);
        top = top.min(p.rect_screen.1);
        right = right.max(p.rect_screen.2);
        bottom = bottom.max(p.rect_screen.3);
    }
    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 {
        return Ok(());
    }
    let signature = Signature(
        panels
            .iter()
            .map(|p| {
                (
                    p.rect_screen.0,
                    p.rect_screen.1,
                    p.rect_screen.2,
                    p.rect_screen.3,
                    p.show_title.then(|| p.title.clone()),
                    p.color,
                    p.fill_alpha,
                    virtual_items_digest(state.items.get(&p.title).map(|i| i.as_slice())),
                )
            })
            .collect(),
        with_holes,
    );
    let changed = state.signature.as_ref() != Some(&signature);
    // A layout rebuild ends any padded drag bounds and re-bases the paint
    // data's window-local origin.
    state.origin = (left, top);
    state.drag_pad = None;

    let fill = ensure_window(&mut state.fill, Kind::Fill)?;
    let title = ensure_window(&mut state.title, Kind::Title)?;
    *windows().lock().unwrap_or_else(|e| e.into_inner()) = (fill as isize, title as isize);

    if changed {
        let offset = (left, top);
        apply_regions(fill, Kind::Fill, panels, offset, with_holes, &state.items);
        apply_regions(title, Kind::Title, panels, offset, with_holes, &state.items);
        state.signature = Some(signature);
    }

    // Desktop band: directly above Progman, below every normal window.
    unsafe {
        place_above_desktop(host, fill, title, (left, top, width, height));
        // The whole fill surface blends at the panel opacity; the title
        // overlay carries only hit regions and paints nothing.
        let fill_alpha = panels.first().map(|p| p.fill_alpha).unwrap_or(FILL_ALPHA);
        if state.chrome != Some((fill_alpha, 255)) {
            count_event("lwa");
            SetLayeredWindowAttributes(fill, 0, fill_alpha, LWA_ALPHA);
            SetLayeredWindowAttributes(title, 0, 255, LWA_ALPHA);
            state.chrome = Some((fill_alpha, 255));
        }
        for hwnd in [fill, title] {
            // The shell can also park the cards as minimised windows (Win+D);
            // restore without activating. Already-visible windows are left
            // alone — re-issuing show commands every second made the cards
            // blink even with nothing changing.
            {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                } else if IsWindowVisible(hwnd) == 0 {
                    ShowWindow(hwnd, SW_SHOWNA);
                }
                if changed || force {
                    // Re-paint synchronously: a layered window that lost its
                    // surface (fullscreen app, DWM restart) would otherwise
                    // stay blank until something else invalidates it.
                    RedrawWindow(
                        hwnd,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        RDW_INVALIDATE | RDW_UPDATENOW | RDW_NOERASE,
                    );
                }
            }
        }
    }
    Ok(())
}

/// Stack `fill` < `title` immediately above the desktop host.
///
/// `HWND_BOTTOM` alone is not enough: pressing Win+D raises the desktop above
/// the normal windows, so a bottom-placed window ends up *behind* the
/// wallpaper. Inserting directly below whatever sits above the desktop keeps
/// the cards in the desktop band in both states. Virtual mode anchors on the
/// ENGINE's raised video window instead — same band, above the video layer.
unsafe fn place_above_desktop(host: HWND, fill: HWND, title: HWND, rect: (i32, i32, i32, i32)) {
    if host.is_null() {
        return; // never promote our layered windows to HWND_TOP
    }
    let (left, top, width, height) = rect;
    let ours = [fill, title];
    let anchor = if host.is_null() {
        std::ptr::null_mut()
    } else {
        GetWindow(host, GW_HWNDPREV)
    };
    // Repositioning a layered window every second re-composites it; skip when
    // the band and geometry already match.
    let mut cur: RECT = std::mem::zeroed();
    if !fill.is_null() {
        GetWindowRect(fill, &mut cur);
    }
    let same_rect = cur.left == left
        && cur.top == top
        && cur.right - cur.left == width
        && cur.bottom - cur.top == height;
    if ours.contains(&anchor) {
        if same_rect {
            return;
        }
        // Same band: keep the relative order, only reposition.
        for hwnd in [title, fill] {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                left,
                top,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
        return;
    }
    // Each insert goes directly BELOW `anchor`: the last one inserted ends up
    // closest to the anchor, i.e. highest. Insert `fill` first so the title
    // overlay stays above it — otherwise the fill region (which covers the
    // whole card in virtual mode) swallows title double-click/drag hits.
    // Same order works for HWND_TOP, where the last insert is highest too.
    for hwnd in [fill, title] {
        let after = if anchor.is_null() { HWND_TOP } else { anchor };
        SetWindowPos(hwnd, after, left, top, width, height, SWP_NOACTIVATE);
    }
}

/// Clone the fill paint data with every entry translated by `all`, plus one
/// panel (the dragged card) translated further by `card_delta`.
fn shifted_paint_data(
    base: &PaintData,
    all: (i32, i32),
    card: usize,
    card_delta: (i32, i32),
) -> PaintData {
    let shift = |r: &mut RECT, extra: (i32, i32)| {
        r.left += all.0 + extra.0;
        r.top += all.1 + extra.1;
        r.right += all.0 + extra.0;
        r.bottom += all.1 + extra.1;
    };
    let mut fills = base.fills.clone();
    for (i, (r, _)) in fills.iter_mut().enumerate() {
        let extra = if i == card { card_delta } else { (0, 0) };
        shift(r, extra);
    }
    let mut cards = base.cards.clone();
    for (i, r) in cards.iter_mut().enumerate() {
        let extra = if i == card { card_delta } else { (0, 0) };
        shift(r, extra);
    }
    let headers = base
        .headers
        .iter()
        .map(|h| {
            let mut h = h.clone();
            let extra = if h.panel == card { card_delta } else { (0, 0) };
            shift(&mut h.rect, extra);
            h
        })
        .collect();
    let icon_cells = base
        .icon_cells
        .iter()
        .map(|c| {
            let mut c = c.clone();
            let extra = if c.panel == card { card_delta } else { (0, 0) };
            shift(&mut c.rect, extra);
            c
        })
        .collect();
    PaintData {
        kind: base.kind,
        headers,
        scale: base.scale,
        fills,
        cards,
        panels: base.panels.clone(),
        icon_cells,
        origin: base.origin,
    }
}

/// Drag frame: keep the band window (padded once) and republish a shifted copy
/// of the fill paint data. Tiles stay cached, so a frame costs a few BitBlts
/// instead of a full re-render + region rebuild / surface resize — that churn
/// was the drag jank.
unsafe fn drag_repaint(state: &mut RenderState, active: &Drag) {
    let (fill, title) = match (state.fill, state.title) {
        (Some(f), Some(t)) => (f, t),
        _ => return,
    };
    // Padded target rect: grow generously once, then keep it — resizes force
    // a layered-surface realloc and read as stutter.
    let pad_x = (state.panels.first().map(|p| p.rect_screen.2 - p.rect_screen.0).unwrap_or(400) / 2)
        .max(200);
    let pad_y = (state.panels.first().map(|p| p.rect_screen.3 - p.rect_screen.1).unwrap_or(600) / 2)
        .max(200);
    let mut target = state.drag_pad.unwrap_or_else(|| {
        let mut l = i32::MAX;
        let mut t = i32::MAX;
        let mut r = i32::MIN;
        let mut b = i32::MIN;
        for (i, p) in state.panels.iter().enumerate() {
            let (dx, dy) = if i == active.card { (active.dx, active.dy) } else { (0, 0) };
            l = l.min(p.rect_screen.0 + dx);
            t = t.min(p.rect_screen.1 + dy);
            r = r.max(p.rect_screen.2 + dx);
            b = b.max(p.rect_screen.3 + dy);
        }
        (l - pad_x, t - pad_y, r + pad_x, b + pad_y)
    });
    // If the dragged card outgrows the pad, expand once to fit.
    let mut l = i32::MAX;
    let mut t = i32::MAX;
    let mut r = i32::MIN;
    let mut b = i32::MIN;
    for (i, p) in state.panels.iter().enumerate() {
        let (dx, dy) = if i == active.card { (active.dx, active.dy) } else { (0, 0) };
        l = l.min(p.rect_screen.0 + dx);
        t = t.min(p.rect_screen.1 + dy);
        r = r.max(p.rect_screen.2 + dx);
        b = b.max(p.rect_screen.3 + dy);
    }
    let needed = (l - pad_x, t - pad_y, r + pad_x, b + pad_y);
    target = (
        target.0.min(needed.0),
        target.1.min(needed.1),
        target.2.max(needed.2),
        target.3.max(needed.3),
    );
    state.drag_pad = Some(target);
    let width = target.2 - target.0;
    let height = target.3 - target.1;
    if width <= 0 || height <= 0 {
        return;
    }
    let virtual_mode = state.items.values().any(|items| !items.is_empty());
    let host = if virtual_mode {
        engine_video_window()
    } else {
        crate::icons::shell_host_window() as HWND
    };
    place_above_desktop(host, fill, title, target);
    for hwnd in [fill, title] {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        } else if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOWNA);
        }
    }
    let base = BASE_FILL.with(|cell| cell.borrow().clone());
    let Some(base) = base else {
        return;
    };
    // Re-base window-local coordinates on the (possibly moved) window origin,
    // then apply the dragged card's CUMULATIVE pointer delta.
    let all = (state.origin.0 - target.0, state.origin.1 - target.1);
    let shifted = Box::new(shifted_paint_data(
        &base,
        all,
        active.card,
        (active.dx, active.dy),
    ));
    let ptr = Box::into_raw(shifted);
    if let Some((r, _)) = base.fills.get(active.card) {
        let rr = RECT {
            left: r.left + all.0 + active.dx,
            top: r.top + all.1 + active.dy,
            right: r.right + all.0 + active.dx,
            bottom: r.bottom + all.1 + active.dy,
        };
        count_rect("dragcard", rr);
    }
    let old = GetWindowLongPtrW(fill, GWLP_USERDATA);
    SetWindowLongPtrW(fill, GWLP_USERDATA, ptr as isize);
    if old != 0 {
        drop(Box::from_raw(old as *mut PaintData));
    }
    state.origin = (target.0, target.1);
    RedrawWindow(
        fill,
        std::ptr::null(),
        std::ptr::null_mut(),
        RDW_INVALIDATE | RDW_UPDATENOW | RDW_NOERASE,
    );
}

fn ensure_window(slot: &mut Option<HWND>, kind: Kind) -> Result<HWND> {
    if let Some(hwnd) = *slot {
        if unsafe { IsWindow(hwnd) } != 0 {
            return Ok(hwnd);
        }
        *slot = None;
    }
    let hwnd = unsafe { create_window(kind)? };
    *slot = Some(hwnd);
    Ok(hwnd)
}

/// Replace the window's region (and its paint data) for one layout.
/// `with_holes` punches the icon click-through slots for REAL-icon panels
/// only: a virtual card (entry in `items`) draws its own icons and labels
/// instead, so punching holes there would hide our own artwork.
fn apply_regions(
    hwnd: HWND,
    kind: Kind,
    panels: &[Panel],
    offset: (i32, i32),
    with_holes: bool,
    items: &HashMap<String, Vec<VirtualItem>>,
) {
    let (ox, oy) = offset;
    // Virtual cards carry the scale used by the layout (target monitor DPI)
    // in their cell size; the system DPI is only the primary monitor's and
    // would paint a 200% screen with 100% chrome. Real icon panels keep the
    // system scale because their cells come from Explorer's own spacing.
    let scale = if items.values().any(|items| !items.is_empty()) {
        panels
            .first()
            .map(|p| p.cell.0 as f32 / 96.0)
            .unwrap_or_else(crate::organizer::ui_scale)
    } else {
        crate::organizer::ui_scale()
    };
    let radius = crate::organizer::scaled_px(RADIUS, scale);
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    let mut headers: Vec<Header> = Vec::new();
    let mut fills: Vec<(RECT, u32)> = Vec::new();
    let mut cards: Vec<RECT> = Vec::new();
    let mut icon_cells: Vec<IconCell> = Vec::new();

    for (panel_index, panel) in panels.iter().enumerate() {
        let l = panel.rect_screen.0 - ox;
        let t = panel.rect_screen.1 - oy;
        let r = panel.rect_screen.2 - ox;
        let b = panel.rect_screen.3 - oy;
        let accent = panel.color.unwrap_or(ACCENT_DEFAULT);
        let panel_items = items.get(&panel.title);
        let is_virtual = panel_items.map(|i| !i.is_empty()).unwrap_or(false);
        let header_rect = if panel.show_title {
            let pad_x = crate::organizer::scaled_px(HEADER_PAD_X, scale);
            let top_pad = crate::organizer::scaled_px(HEADER_TOP_PAD, scale);
            let head_h = crate::organizer::scaled_px(HEADER_H, scale);
            let (title, count) = split_title(&panel.title);
            let rect = RECT {
                left: l + pad_x,
                top: t + top_pad,
                right: r - pad_x,
                bottom: t + top_pad + head_h,
            };
            headers.push(Header { rect, title, count, accent, panel: panel_index });
            Some(rect)
        } else {
            None
        };
        match kind {
            Kind::Fill => {
                let piece = unsafe { CreateRoundRectRgn(l, t, r + 1, b + 1, radius, radius) };
                unsafe {
                    CombineRgn(region, region, piece, RGN_OR);
                    DeleteObject(piece);
                }
                // Punch out every icon's click cell so the REAL desktop icon
                // below still gets mouse messages. Slots are list-view client
                // coords; shift by the client→screen delta, then by the
                // window origin to land in our window-local space. Drag
                // frames skip the punching entirely — and virtual cards
                // (self-drawn icons) never punch at all.
                if with_holes && !is_virtual {
                    let (cw, ch) = panel.cell;
                    let dx_screen = panel.rect_screen.0 - panel.rect_client.0 - ox;
                    let dy_screen = panel.rect_screen.1 - panel.rect_client.1 - oy;
                    for &(sx, sy) in &panel.slots_client {
                        let hole = unsafe {
                            CreateRectRgn(
                                sx + dx_screen,
                                sy + dy_screen,
                                sx + dx_screen + cw,
                                sy + dy_screen + ch,
                            )
                        };
                        unsafe {
                            CombineRgn(region, region, hole, RGN_DIFF);
                            DeleteObject(hole);
                        }
                    }
                }
                fills.push((
                    RECT {
                        left: l,
                        top: t,
                        right: r,
                        bottom: b,
                    },
                    accent,
                ));
                cards.push(RECT {
                    left: l,
                    top: t,
                    right: r,
                    bottom: b,
                });
                if is_virtual {
                    let list = panel_items.unwrap();
                    let dx_screen = panel.rect_screen.0 - panel.rect_client.0 - ox;
                    let dy_screen = panel.rect_screen.1 - panel.rect_client.1 - oy;
                    for (&(sx, sy), item) in panel.slots_client.iter().zip(list) {
                        icon_cells.push(IconCell {
                            rect: RECT {
                                left: sx + dx_screen,
                                top: sy + dy_screen,
                                right: sx + dx_screen + panel.cell.0,
                                bottom: sy + dy_screen + panel.cell.1,
                            },
                            label: item.label.clone(),
                            path: item.path.clone(),
                            icon: cached_icon(&item.path),
                            panel: panel_index,
                            accent,
                        });
                    }
                }
            }
            Kind::Title => {
                // Hit-only overlay: the strip claims mouse for drag/dblclick,
                // the Fill window underneath does all the painting.
                if let Some(rect) = header_rect {
                    let corner = crate::organizer::scaled_px(CELL_RADIUS, scale);
                    let piece = unsafe {
                        CreateRoundRectRgn(
                            rect.left,
                            rect.top,
                            rect.right + 1,
                            rect.bottom + 1,
                            corner,
                            corner,
                        )
                    };
                    unsafe {
                        CombineRgn(region, region, piece, RGN_OR);
                        DeleteObject(piece);
                    }
                }
            }
        }
    }

    // Publish the new paint data. PaintData owns no GDI resources (the font
    // lives in the `UI_FONT` cache), so replacing it is a cheap drop.
    // Title carries the panels too: its strips drive the same drag state as
    // the card body, and the release handler reads panel info from here.
    let panels = if matches!(kind, Kind::Fill | Kind::Title) { panels.to_vec() } else { Vec::new() };
    let icon_cells = if kind == Kind::Fill { icon_cells } else { Vec::new() };
    let data = Box::new(PaintData {
        kind,
        headers,
        scale,
        fills,
        cards,
        panels,
        icon_cells,
        origin: (ox, oy),
    });
    // Untouched base for drag frames: `drag_repaint` re-shifts from this copy
    // every frame. Shifting from the previously shifted data would compound
    // the cumulative pointer delta and fling the card off-screen.
    if kind == Kind::Fill {
        BASE_FILL.with(|cell| *cell.borrow_mut() = Some((*data).clone()));
    }
    let ptr = Box::into_raw(data);
    unsafe {
        let old = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        if old != 0 {
            drop(Box::from_raw(old as *mut PaintData));
        }
        SetWindowRgn(hwnd, region, 0); // region is empty for an empty title set
    }
    if kind == Kind::Fill {
        mark_tiles_dirty();
    }
}

fn measure_text(dc: windows_sys::Win32::Graphics::Gdi::HDC, text: &str) -> i32 {
    if dc.is_null() {
        return 80;
    }
    let label: Vec<u16> = text.encode_utf16().collect();
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 2000,
        bottom: 40,
    };
    unsafe {
        DrawTextW(
            dc,
            label.as_ptr(),
            label.len() as i32,
            &mut rc,
            0x400 | 0x20,
        ); // CALCRECT|SINGLELINE
    }
    (rc.right - rc.left).max(0)
}

unsafe fn create_font(scale: f32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face: Vec<u16> = "Microsoft YaHei UI"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let height = -crate::organizer::scaled_px(-TITLE_FONT_H, scale);
    CreateFontW(height, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr())
}

unsafe fn create_window(kind: Kind) -> Result<HWND> {
    let hinstance = GetModuleHandleW(std::ptr::null());
    let class_name: Vec<u16> = wide(kind.class());
    if !CLASSES.with(|set| set.borrow().contains(kind.class())) {
        let wc = WNDCLASSW {
            // CS_DBLCLKS: double-clicking a title pill opens the settings
            // window (a desktop-level entry point for the card editor).
            style: CS_DBLCLKS,
            lpfnWndProc: Some(boxbg_wnd_proc),
            hInstance: hinstance,
            hbrBackground: std::ptr::null_mut(),
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(anyhow!("RegisterClassW({}) failed", kind.class()));
        }
        CLASSES.with(|set| set.borrow_mut().insert(kind.class()));
    }

    // Both remaining windows are interactive: Fill's region has the real icon
    // slots punched out, so the card body around the icons can be hovered /
    // dragged / right-clicked while every icon itself still receives the click.
    // Title carries only the header-strip hit regions.
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_NOPARENTNOTIFY;
    let hwnd = CreateWindowExW(
        ex_style as u32,
        class_name.as_ptr(),
        wide("nvdesk-boxbg").as_ptr(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinstance,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        return Err(anyhow!("CreateWindowExW({}) failed", kind.class()));
    }
    Ok(hwnd)
}

thread_local! {
    static CLASSES: std::cell::RefCell<std::collections::HashSet<&'static str>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Double-clicking a card title opens the settings window (`nvdesk-ui.exe`
/// next to the daemon) — a desktop-level entry point to the card editor.
fn open_settings_window() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let ui = dir.join("nvdesk-ui.exe");
    if !ui.exists() {
        tracing::warn!(path = %ui.display(), "settings UI not found next to nvdesk.exe");
        return;
    }
    let operation = wide("open");
    let file = wide(&ui.to_string_lossy());
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Which header strip contains this window-local point? Returns the owning
/// panel index (headers remember their panel so the strip can drive the same
/// drag state as the card body).
fn header_at(data: &PaintData, x: i32, y: i32) -> Option<usize> {
    data.headers
        .iter()
        .find(|h| x >= h.rect.left && x < h.rect.right && y >= h.rect.top && y < h.rect.bottom)
        .map(|h| h.panel)
}

/// Which card rect contains this window-local point?
fn card_at(data: &PaintData, x: i32, y: i32) -> Option<usize> {
    data.cards
        .iter()
        .position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

/// Open a card item by its exact path. The virtual scanner already resolved
/// the real file (including Public Desktop and duplicate stems like 报告.docx
/// vs 报告.pdf), so the menu passes that path straight through instead of
/// re-guessing from the display label.
fn open_card_item(path: &std::path::Path) {
    let file = wide(&path.to_string_lossy());
    let verb = wide("open");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Pop one card's detail menu and act on the selection. The menu IS the
/// "展开详情" view: it lists the card's real items (click to open) plus the
/// card actions. Used by both a plain left click and the right button.
unsafe fn show_card_menu(hwnd: HWND, data: &PaintData, idx: usize, x: i32, y: i32) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    AppendMenuW(
        menu,
        MF_STRING,
        MENU_SETTINGS,
        wide("编辑卡片（打开设置）").as_ptr(),
    );
    AppendMenuW(
        menu,
        MF_STRING,
        MENU_REARRANGE,
        wide("重新整理桌面").as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(
        menu,
        MF_STRING,
        MENU_HIDE,
        wide("隐藏卡片（显示图标）").as_ptr(),
    );
    // Real item list: each row carries the exact path from the virtual scan.
    // Prefer icon_cells (path-resolved) and fall back to labels only for the
    // classic real-icon route, which has no self-drawn cells.
    let menu_paths: Vec<(String, Option<std::path::PathBuf>)> = {
        let from_cells: Vec<_> = data
            .icon_cells
            .iter()
            .filter(|c| c.panel == idx)
            .map(|c| (c.label.clone(), Some(c.path.clone())))
            .collect();
        if !from_cells.is_empty() {
            from_cells.into_iter().take(64).collect()
        } else {
            data.panels
                .get(idx)
                .map(|p| {
                    p.labels
                        .iter()
                        .take(64)
                        .map(|l| (l.clone(), None))
                        .collect()
                })
                .unwrap_or_default()
        }
    };
    if !menu_paths.is_empty() {
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        for (i, (label, _)) in menu_paths.iter().enumerate() {
            AppendMenuW(menu, MF_STRING, MENU_ITEM_BASE + i, wide(label).as_ptr());
        }
    }
    // TrackPopupMenu needs a foreground owner or an outside click will not
    // dismiss it (the same fix shell_menu.rs already applies). The owner is a
    // NOACTIVATE layered window, so make it foreground explicitly.
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
        x,
        y,
        0,
        hwnd,
        std::ptr::null(),
    );
    DestroyMenu(menu);
    // A menu owned by a NOACTIVATE window needs a nudge to dismiss reliably.
    PostMessageW(hwnd, 0, 0, 0);
    match cmd as usize {
        MENU_SETTINGS => open_settings_window(),
        MENU_REARRANGE => emit(BoxEvent::Rearrange),
        MENU_HIDE => emit(BoxEvent::HideCards),
        n if n >= MENU_ITEM_BASE => {
            if let Some((_, path)) = menu_paths.get(n - MENU_ITEM_BASE) {
                match path {
                    Some(p) => open_card_item(p),
                    None => {
                        // Classic route: re-scan the real desktop by label.
                        if let (Some(dir), Some((label, _))) =
                            (dirs::desktop_dir(), menu_paths.get(n - MENU_ITEM_BASE))
                        {
                            let lower = label.trim().to_lowercase();
                            let items = crate::organizer::scan_desktop(&dir);
                            if let Some(found) = items.iter().find(|it| {
                                let name = it.name.to_lowercase();
                                let stem = std::path::Path::new(&it.name)
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("")
                                    .to_lowercase();
                                name == lower || stem == lower
                            }) {
                                open_card_item(&found.path);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn boxbg_wnd_proc(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PaintData;
    let kind = (!ptr.is_null()).then(|| (*ptr).kind);
    // LPARAM carries the client point as two SIGNED 16-bit values. Reading
    // them unsigned turned every point above/left of the window origin into a
    // huge positive number — a drag towards the top-left produced a delta of
    // ~65000 px, which was saved as a card offset of hundreds of cells and
    // threw the card across the desktop.
    let mx = (lp as u32 as u16 as i16) as i32;
    let my = ((lp as u32 >> 16) as u16 as i16) as i32;
    match msg {
        // Fill (with icon holes punched out) and the header strips both claim
        // the mouse.
        WM_NCHITTEST => HTCLIENT as isize,
        WM_SETCURSOR => {
            // Card body AND header strip are drag handles: show the move
            // cursor over them — EXCEPT over a virtual item, where the arrow
            // signals “this icon opens/context-menus, the card does not drag
            // from here”. Icon holes sit outside the window region, so the
            // icons under them keep Explorer's own cursor.
            if matches!(kind, Some(Kind::Fill) | Some(Kind::Title))
                && (wp & 0xFFFF) == HTCLIENT as usize
            {
                if kind == Some(Kind::Fill) && !ptr.is_null() && item_under(&*ptr, mx, my).is_some()
                {
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_ARROW as _));
                } else {
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                }
                1
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_LBUTTONDOWN => {
            // Card body drags the card; the header strip drags it too
            // (Fences style) — both share the same drag state and the worker
            // loop does the rest. The rim stays click-through. A press that
            // lands on a VIRTUAL item never drags the card: the icon owns the
            // gesture (double-click opens, right-click context-menus).
            if kind == Some(Kind::Fill) && !ptr.is_null() {
                if let Some(cell) = item_under(&*ptr, mx, my) {
                    // Select on press so the state is visible immediately;
                    // double-click still opens (WM_LBUTTONDBLCLK) and the
                    // right button still shows the native menu.
                    let key = Some(cell.path.clone());
                    *SELECTED_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = key;
                    repaint_cards();
                    return 0;
                }
                // Clicking empty card space clears the selection.
                *SELECTED_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if let Some(idx) = card_at(&*ptr, mx, my) {
                    SetCapture(hwnd);
                    *ui().lock().unwrap_or_else(|e| e.into_inner()) = UiState {
                        drag: Some(Drag {
                            card: idx,
                            start_x: mx,
                            start_y: my,
                            dx: 0,
                            dy: 0,
                            from_header: false,
                        }),
                        ..Default::default()
                    };
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                }
            } else if kind == Some(Kind::Title) && !ptr.is_null() {
                if let Some(idx) = header_at(&*ptr, mx, my) {
                    SetCapture(hwnd);
                    *ui().lock().unwrap_or_else(|e| e.into_inner()) = UiState {
                        drag: Some(Drag {
                            card: idx,
                            start_x: mx,
                            start_y: my,
                            dx: 0,
                            dy: 0,
                            from_header: true,
                        }),
                        ..Default::default()
                    };
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            count_event("move");
            let mut state = ui().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(d) = state.drag.as_mut() {
                d.dx = mx - d.start_x;
                d.dy = my - d.start_y;
            }
            drop(state);
            // Virtual-item hover: track in HOVER_ITEM, invalidate on change.
            if kind == Some(Kind::Fill) && !ptr.is_null() {
                let found = item_under(&*ptr, mx, my).map(|c| c.path.clone());
                let mut hover_slot = HOVER_ITEM.lock().unwrap_or_else(|e| e.into_inner());
                if *hover_slot != found {
                    if found.is_some() && hover_slot.is_none() {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        unsafe {
                            TrackMouseEvent(&mut tme);
                        }
                    }
                    *hover_slot = found;
                    drop(hover_slot);
                    count_event("mv_inv");
                    unsafe {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            let mut hover_slot = HOVER_ITEM.lock().unwrap_or_else(|e| e.into_inner());
            if hover_slot.is_some() {
                *hover_slot = None;
                drop(hover_slot);
                unsafe {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let dialog = {
                let mut state = ui().lock().unwrap_or_else(|e| e.into_inner());
                state.drag.take()
            };
            ReleaseCapture();
            if let (Some(d), Some(data)) = (dialog, (!ptr.is_null()).then(|| &*ptr)) {
                if d.dx.abs() > DRAG_THRESHOLD_PX || d.dy.abs() > DRAG_THRESHOLD_PX {
                    // Commit the move, snapped to whole icon cells.
                    if let Some(panel) = data.panels.get(d.card) {
                        let (cw, ch) = panel.cell;
                        let dx_cells = ((d.dx as f32 / cw.max(1) as f32).round()) as i32;
                        let dy_cells = ((d.dy as f32 / ch.max(1) as f32).round()) as i32;
                        if dx_cells != 0 || dy_cells != 0 {
                            emit(BoxEvent::MoveCard {
                                title: panel.layout_key.clone(),
                                dx_cells,
                                dy_cells,
                            });
                            // Hold the glass at the snapped cell. The daemon
                            // re-arranges the real icons asynchronously; without
                            // this the card snaps back first and jumps later.
                            let mut state = ui().lock().unwrap_or_else(|e| e.into_inner());
                            state.pending = Some(Drag {
                                card: d.card,
                                start_x: d.start_x,
                                start_y: d.start_y,
                                dx: dx_cells * cw,
                                dy: dy_cells * ch,
                                from_header: d.from_header,
                            });
                            state.pending_at = Some(std::time::Instant::now());
                        }
                    }
                }
                // A press that never crossed the drag threshold is a plain
                // click: selection was already handled on button-down. It must
                // NOT spin up the drag machinery (which padded/rebased the
                // window) or pop any menu — right-click has the card menu.
            }
            repaint_cards();
            0
        }
        WM_RBUTTONDOWN => {
            // A VIRTUAL item under the cursor gets Explorer's own context
            // menu (open-with / properties / delete-to-recycle-bin); anything
            // else keeps the card menu on body and header.
            if kind == Some(Kind::Fill) && !ptr.is_null() {
                if let Some(cell) = item_under(&*ptr, mx, my) {
                    let path = cell.path.clone();
                    let mut pt = POINT { x: mx, y: my };
                    let (ox, oy) = (*ptr).origin;
                    let (sx, sy) = if ClientToScreen(hwnd, &mut pt) != 0 {
                        (pt.x, pt.y)
                    } else {
                        (mx + ox, my + oy)
                    };
                    crate::shell_menu::show_item_menu(hwnd, &path, (sx, sy));
                    return 0;
                }
            }
            // Body and header both open the card menu on right-click.
            if !ptr.is_null() && matches!(kind, Some(Kind::Fill) | Some(Kind::Title)) {
                let idx = if kind == Some(Kind::Fill) {
                    card_at(&*ptr, mx, my)
                } else {
                    header_at(&*ptr, mx, my)
                };
                if let Some(idx) = idx {
                    let mut pt = POINT { x: mx, y: my };
                    let (ox, oy) = (*ptr).origin;
                    if ClientToScreen(hwnd, &mut pt) != 0 {
                        show_card_menu(hwnd, &*ptr, idx, pt.x, pt.y);
                    } else {
                        show_card_menu(hwnd, &*ptr, idx, mx + ox, my + oy);
                    }
                }
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            if kind == Some(Kind::Title) {
                open_settings_window();
                return 0;
            }
            if kind == Some(Kind::Fill) && !ptr.is_null() {
                // Double-click on a virtual item = open it, exactly like the
                // real desktop.
                if let Some(cell) = item_under(&*ptr, mx, my) {
                    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
                    let target: Vec<u16> = cell
                        .path
                        .as_os_str()
                        .encode_wide()
                        .chain(std::iter::once(0))
                        .collect();
                    unsafe {
                        ShellExecuteW(
                            hwnd,
                            verb.as_ptr(),
                            target.as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                    return 0;
                }
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        // "Show desktop" hides/minimises every top-level window; the cards are
        // desktop furniture, so refuse both and stay on the desktop.
        WM_WINDOWPOSCHANGING => {
            let pos = lp as *mut windows_sys::Win32::UI::WindowsAndMessaging::WINDOWPOS;
            if !pos.is_null()
                && (*pos).flags & SWP_HIDEWINDOW != 0
                && !ALLOW_HIDE.load(std::sync::atomic::Ordering::Relaxed)
            {
                (*pos).flags &= !SWP_HIDEWINDOW;
            }
            0
        }
        WM_SYSCOMMAND => {
            if wp & 0xFFF0 == SC_MINIMIZE as usize {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_PAINT => {
            // Title windows are hit-only overlays and paint nothing. Fill
            // composites a cached static layer (gradient/rim/header/icons)
            // plus a cheap hover/selection overlay — a full GDI re-render of
            // ~90 icons took ~19 ms per pointer step, which read as flicker.
            let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PaintData;
            if !ptr.is_null() && (*ptr).kind == Kind::Fill {
                let t0 = std::time::Instant::now();
                count_event("paint");
                unsafe { present_cached_fill(hwnd, ps.hdc, &*ptr) };
                count_ms("paint_us", t0.elapsed().as_micros() as u64);
            } else if ptr.is_null() || (*ptr).kind == Kind::Title {
                count_event("tpaint");
            }
            EndPaint(hwnd, &mut ps);
            0
        }
        WM_ERASEBKGND => 1, // the fill window repaints every pixel it owns
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PaintData;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// --- per-panel cached tiles + cheap dynamic overlay ---------------------------
//
// A full GDI repaint of the card set (gradient, rims, headers, ~90 shell
// icons, labels) cost ~25-45 ms on this machine. Pointer movement triggered
// it on every icon-cell crossing and drags rebuilt everything per frame,
// which read as flicker/jank. Each panel is now rendered ONCE into its own
// offscreen tile; a frame is a handful of BitBlts plus, when the pointer
// hovers/selects, a small accent wash for the affected cells. Dragging moves
// one tile's destination only — no re-render, no region rebuild.

/// One panel's rendered content in window-local coordinates.
struct PanelTile {
    dc: windows_sys::Win32::Graphics::Gdi::HDC,
    bmp: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    w: i32,
    h: i32,
}

thread_local! {
    static PANEL_TILES: std::cell::RefCell<Option<Vec<PanelTile>>> = const { std::cell::RefCell::new(None) };
    static TILES_DIRTY: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static UI_FONT: std::cell::RefCell<Option<(u32, windows_sys::Win32::Graphics::Gdi::HFONT)>> =
        const { std::cell::RefCell::new(None) };
    /// Last applied fill paint data (window-local, unshifted). Drag frames
    /// re-derive from this; the window's GWLP_USERDATA holds the shifted frame.
    static BASE_FILL: std::cell::RefCell<Option<PaintData>> = const { std::cell::RefCell::new(None) };
}

fn mark_tiles_dirty() {
    TILES_DIRTY.with(|flag| flag.set(true));
}

/// Shared label/title font for the current DPI scale (created once).
unsafe fn ui_font(scale: f32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let key = (scale * 1000.0) as u32;
    UI_FONT.with(|cell| {
        let mut slot = cell.borrow_mut();
        if let Some((k, font)) = *slot {
            if k == key && !font.is_null() {
                return font;
            }
        }
        let font = create_font(scale);
        if let Some((_, old)) = slot.replace((key, font)) {
            DeleteObject(old);
        }
        font
    })
}

/// Icon square of one cell (shared by the tile painter and the overlay pass).
fn icon_square(cell: &IconCell, scale: f32) -> RECT {
    let cw = cell.rect.right - cell.rect.left;
    let size = crate::organizer::scaled_px(ICON_SIZE, scale);
    let ix = cell.rect.left + (cw - size) / 2;
    let iy = cell.rect.top + crate::organizer::scaled_px(ICON_TOP_PAD, scale);
    RECT {
        left: ix,
        top: iy,
        right: ix + size,
        bottom: iy + size,
    }
}

/// Present one frame: rebuild the tiles when the layout changed, copy each to
/// its (possibly dragged) position, then draw hover/selection overlays.
unsafe fn present_cached_fill(
    hwnd: HWND,
    target: windows_sys::Win32::Graphics::Gdi::HDC,
    data: &PaintData,
) {
    let mut rc: RECT = std::mem::zeroed();
    if GetClientRect(hwnd, &mut rc) == 0 {
        return;
    }
    let screen = GetDC(std::ptr::null_mut());
    if screen.is_null() {
        return;
    }
    PANEL_TILES.with(|cell| {
        let mut slot = cell.borrow_mut();
        let recreate = TILES_DIRTY.with(|flag| flag.get()) || slot.is_none();
        if recreate {
            if let Some(tiles) = slot.take() {
                for t in tiles {
                    DeleteDC(t.dc);
                    DeleteObject(t.bmp);
                }
            }
            *slot = Some(build_panel_tiles(screen, data));
            TILES_DIRTY.with(|flag| flag.set(false));
        }
        let tiles = slot.as_ref().expect("panel tiles");
        for (tile, (rect, _)) in tiles.iter().zip(&data.fills) {
            BitBlt(target, rect.left, rect.top, tile.w, tile.h, tile.dc, 0, 0, SRCCOPY);
        }
    });
    ReleaseDC(std::ptr::null_mut(), screen);
    paint_dynamic(target, data);
}

/// Render every panel once. Tile pixels are relative to the panel's own
/// top-left so dragging only changes the destination of one BitBlt.
unsafe fn build_panel_tiles(
    screen: windows_sys::Win32::Graphics::Gdi::HDC,
    data: &PaintData,
) -> Vec<PanelTile> {
    let mut tiles = Vec::with_capacity(data.fills.len());
    for (index, (rect, _)) in data.fills.iter().enumerate() {
        let w = (rect.right - rect.left).max(1);
        let h = (rect.bottom - rect.top).max(1);
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if dc.is_null() || bmp.is_null() {
            if !dc.is_null() {
                DeleteDC(dc);
            }
            if !bmp.is_null() {
                DeleteObject(bmp);
            }
            continue;
        }
        SelectObject(dc, bmp);
        paint_panel(dc, w, h, data, index, *rect);
        tiles.push(PanelTile { dc, bmp, w, h });
    }
    tiles
}

/// One panel: gradient body, hairline rim, header row, icons, normal labels.
/// All coordinates are translated into the tile's local space.
unsafe fn paint_panel(
    dc: windows_sys::Win32::Graphics::Gdi::HDC,
    w: i32,
    h: i32,
    data: &PaintData,
    index: usize,
    rect: RECT,
) {
    let origin = (rect.left, rect.top);
    let loc = |r: RECT| RECT {
        left: r.left - origin.0,
        top: r.top - origin.1,
        right: r.right - origin.0,
        bottom: r.bottom - origin.1,
    };
    // Gradient body.
    let (_, color) = data.fills[index];
    let bands = 24;
    let height = (rect.bottom - rect.top).max(bands);
    let band_h = height / bands;
    for k in 0..bands {
        let c = fill_band_color(color, k as f32 / (bands - 1) as f32);
        let brush = CreateSolidBrush(c);
        let band = RECT {
            left: 0,
            top: k * band_h,
            right: w,
            bottom: if k == bands - 1 { h } else { (k + 1) * band_h },
        };
        FillRect(dc, &band, brush);
        DeleteObject(brush);
    }
    // Hairline rim.
    let rim = CreateSolidBrush(RIM_RGB);
    let radius = crate::organizer::scaled_px(RADIUS, data.scale);
    let outer = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius, radius);
    let inner = CreateRoundRectRgn(
        1,
        1,
        w,
        h,
        (radius - 2).max(2),
        (radius - 2).max(2),
    );
    CombineRgn(outer, outer, inner, RGN_DIFF);
    FillRgn(dc, outer, rim);
    DeleteObject(outer);
    DeleteObject(inner);
    DeleteObject(rim);

    let font = ui_font(data.scale);
    if !font.is_null() {
        SelectObject(dc, font);
        SetBkMode(dc, 1); // TRANSPARENT
    }
    // Header row (accent bar + title + count + divider), if this panel has one.
    if let Some(hh) = data.headers.iter().find(|x| x.panel == index) {
        let hr = loc(hh.rect);
        let s = data.scale;
        let bar_w = crate::organizer::scaled_px(BAR_W, s);
        let bar_h = crate::organizer::scaled_px(BAR_H, s);
        let cy = (hr.top + hr.bottom) / 2;
        let bar = CreateSolidBrush(hh.accent);
        let bar_rect = RECT {
            left: hr.left,
            top: cy - bar_h / 2,
            right: hr.left + bar_w,
            bottom: cy + (bar_h + 1) / 2,
        };
        FillRect(dc, &bar_rect, bar);
        DeleteObject(bar);
        let div = CreateSolidBrush(mix(CARD_MID_RGB, TEXT_TITLE_RGB, 0.10));
        let line = RECT {
            left: hr.left,
            top: hr.bottom - 1,
            right: hr.right,
            bottom: hr.bottom,
        };
        FillRect(dc, &line, div);
        DeleteObject(div);
        let tx = hr.left + bar_w + crate::organizer::scaled_px(BAR_GAP, s);
        let mut tr = RECT {
            left: tx,
            top: hr.top,
            right: hr.right - 4,
            bottom: hr.bottom - 1,
        };
        SetTextColor(dc, TEXT_TITLE_RGB);
        let title: Vec<u16> = hh.title.encode_utf16().collect();
        DrawTextW(
            dc,
            title.as_ptr(),
            title.len() as i32,
            &mut tr,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
        if !hh.count.is_empty() {
            let tw = measure_text(dc, &hh.title);
            let count_w = measure_text(dc, &hh.count);
            let left = hr.right - 4 - count_w - 2;
            if left > tx + tw {
                let mut cr = RECT {
                    left,
                    top: tr.top,
                    right: hr.right - 4,
                    bottom: tr.bottom,
                };
                SetTextColor(dc, TEXT_MUTED_RGB);
                let count: Vec<u16> = hh.count.encode_utf16().collect();
                DrawTextW(
                    dc,
                    count.as_ptr(),
                    count.len() as i32,
                    &mut cr,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                );
            }
        }
    }
    // Icons + normal-colour labels for this panel's cells.
    for cell in data.icon_cells.iter().filter(|c| c.panel == index) {
        let sq = icon_square(cell, data.scale);
        let sq = loc(sq);
        if !cell.icon.is_null() {
            DrawIconEx(
                dc,
                sq.left,
                sq.top,
                cell.icon,
                sq.right - sq.left,
                sq.bottom - sq.top,
                0,
                std::ptr::null_mut(),
                DI_NORMAL,
            );
        } else {
            let brush = CreateSolidBrush(mix(CARD_MID_RGB, cell.accent, 0.35));
            FillRect(dc, &sq, brush);
            DeleteObject(brush);
        }
        if !font.is_null() {
            SetTextColor(dc, LABEL_TEXT_RGB);
            let size = sq.bottom - sq.top;
            let mut label_rect = RECT {
                left: cell.rect.left - origin.0 + 2,
                top: sq.top + size + crate::organizer::scaled_px(6, data.scale),
                right: cell.rect.right - origin.0 - 2,
                bottom: cell.rect.bottom - origin.1 - crate::organizer::scaled_px(4, data.scale),
            };
            let label: Vec<u16> = cell.label.encode_utf16().collect();
            DrawTextW(
                dc,
                label.as_ptr(),
                label.len() as i32,
                &mut label_rect,
                DT_WORDBREAK | DT_CENTER | DT_END_ELLIPSIS,
            );
        }
    }
}

/// Dynamic pass: accent-tinted wash for hovered/selected cells (leaving the
/// icon art uncovered so it stays crisp), the selection frame, and the hot
/// label redraw. Coordinates come from `data`, so a shifted drag frame draws
/// the overlay exactly where the dragged card currently sits.
unsafe fn paint_dynamic(dc: windows_sys::Win32::Graphics::Gdi::HDC, data: &PaintData) {
    let hover_slot = HOVER_ITEM.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let selection = SELECTED_ITEM
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if hover_slot.is_none() && selection.is_none() {
        return;
    }
    let corner = crate::organizer::scaled_px(CELL_RADIUS, data.scale);
    for cell in &data.icon_cells {
        let hovered = hover_slot.as_ref() == Some(&cell.path);
        let selected = selection.as_ref() == Some(&cell.path);
        if !hovered && !selected {
            continue;
        }
        let sq = icon_square(cell, data.scale);
        // Cell outline (kept separate so the selection frame hugs the CELL —
        // framing the diffed wash region would also outline the icon hole).
        let cell_rgn = CreateRoundRectRgn(
            cell.rect.left + 1,
            cell.rect.top + 1,
            cell.rect.right,
            cell.rect.bottom,
            corner,
            corner,
        );
        // Wash covers the cell except the icon square.
        let outer = CreateRoundRectRgn(
            cell.rect.left + 1,
            cell.rect.top + 1,
            cell.rect.right,
            cell.rect.bottom,
            corner,
            corner,
        );
        let hole = CreateRectRgn(sq.left - 2, sq.top - 2, sq.right + 2, sq.bottom + 2);
        CombineRgn(outer, outer, hole, RGN_DIFF);
        let brush = CreateSolidBrush(mix(
            CARD_MID_RGB,
            cell.accent,
            if selected { WASH_SELECTED } else { WASH_HOVER },
        ));
        FillRgn(dc, outer, brush);
        DeleteObject(brush);
        DeleteObject(hole);
        if selected {
            let edge = CreateSolidBrush(cell.accent);
            FrameRgn(dc, cell_rgn, edge, 2, 2);
            DeleteObject(edge);
        }
        DeleteObject(outer);
        DeleteObject(cell_rgn);
        let font = ui_font(data.scale);
        if !font.is_null() {
            SelectObject(dc, font);
            SetBkMode(dc, 1); // TRANSPARENT
            SetTextColor(dc, LABEL_TEXT_HOT_RGB);
            let size = sq.bottom - sq.top;
            let mut label_rect = RECT {
                left: cell.rect.left + 2,
                top: sq.top + size + crate::organizer::scaled_px(6, data.scale),
                right: cell.rect.right - 2,
                bottom: cell.rect.bottom - crate::organizer::scaled_px(4, data.scale),
            };
            let label: Vec<u16> = cell.label.encode_utf16().collect();
            DrawTextW(
                dc,
                label.as_ptr(),
                label.len() as i32,
                &mut label_rect,
                DT_WORDBREAK | DT_CENTER | DT_END_ELLIPSIS,
            );
        }
    }
}





/// Debug helper: append one line per presentation-related event when
/// `NVDESK_BOXCOUNT=<path>` is set, so repaint cadence can be measured from
/// outside the process.
fn count_event(kind: &str) {
    let Ok(path) = std::env::var("NVDESK_BOXCOUNT") else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = writeln!(f, "{ms} {kind}");
    }
}

/// Env-gated rect logging for drag frames (NVDESK_BOXCOUNT).
fn count_rect(kind: &str, r: RECT) {
    let Ok(path) = std::env::var("NVDESK_BOXCOUNT") else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{kind} {} {} {} {}", r.left, r.top, r.right, r.bottom);
    }
}

/// Same env-gated log as `count_event`, for durations.
fn count_ms(kind: &str, us: u64) {
    let Ok(path) = std::env::var("NVDESK_BOXCOUNT") else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{kind} {us}");
    }
}

/// "文件夹 · 12 项" → ("文件夹", "12 项"); anything without the separator keeps
/// the whole string as the title with an empty count.
fn split_title(full: &str) -> (String, String) {
    match full.rsplit_once(" · ") {
        Some((title, count)) if !count.is_empty() => (title.to_string(), count.to_string()),
        _ => (full.to_string(), String::new()),
    }
}

/// Per-channel blend of two 0x00BBGGRR colours (`t` = 0 → a, 1 → b).
fn mix(a: u32, b: u32, t: f32) -> u32 {
    let channel = |c: u32, shift: u32| ((c >> shift) & 0xFF) as f32;
    let blend = |x: f32, y: f32| (x + (y - x) * t).round().clamp(0.0, 255.0) as u32;
    blend(channel(a, 0), channel(b, 0))
        | (blend(channel(a, 8), channel(b, 8)) << 8)
        | (blend(channel(a, 16), channel(b, 16)) << 16)
}

/// Vertical gradient for one card: the group accent tints the graphite top,
/// fading to the deep base at the bottom. (Card-level hover lift was removed:
/// it forced a full re-render of the cached static layer on every pointer
/// crossing between cards, which was part of the flicker.)
fn fill_band_color(accent: u32, t: f32) -> u32 {
    mix(mix(CARD_TOP_RGB, accent, TINT_TOP), CARD_BOTTOM_RGB, t)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::organizer::VirtualItem;
    use std::path::PathBuf;

    #[test]
    fn drag_shift_rebases_from_the_untouched_base_every_frame() {
        // The drag delta is CUMULATIVE from the press point. Frames must be
        // derived from the untouched base each time — shifting an already
        // shifted frame would compound the delta and fling the card away.
        let rect = RECT { left: 100, top: 200, right: 400, bottom: 900 };
        let base = PaintData {
            kind: Kind::Fill,
            headers: Vec::new(),
            scale: 1.0,
            fills: vec![(rect, 0)],
            cards: vec![rect],
            panels: Vec::new(),
            icon_cells: Vec::new(),
            origin: (662, 44),
        };
        let first = shifted_paint_data(&base, (-10, -4), 0, (300, -90));
        assert_eq!((first.fills[0].0.left, first.fills[0].0.top), (390, 106));
        // A later frame with a bigger cumulative delta, still from the base:
        let second = shifted_paint_data(&base, (-10, -4), 0, (600, -180));
        assert_eq!((second.fills[0].0.left, second.fills[0].0.top), (690, 16));
    }

    fn item(name: &str, label: &str) -> VirtualItem {
        VirtualItem {
            path: PathBuf::from(name),
            label: label.to_string(),
        }
    }

    #[test]
    fn fnv_hash_matches_known_vector() {
        // Canonical FNV-1a 64-bit of "hello" (0xa430d84680aabd0b).
        assert_eq!(hash_update(FNV_OFFSET, b"hello"), 0xa430_d846_80aa_bd0b);
    }

    #[test]
    fn file_stamp_keeps_subsecond_precision() {
        use std::time::{Duration, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!("nvdesk-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("icon.txt");
        std::fs::write(&file, b"x").unwrap();

        let handle = std::fs::File::options().write(true).open(&file).unwrap();
        handle
            .set_modified(UNIX_EPOCH + Duration::from_millis(1_200))
            .unwrap();
        assert_eq!(file_stamp(&file), 1_200_000_000);
        handle
            .set_modified(UNIX_EPOCH + Duration::from_millis(1_800))
            .unwrap();
        assert_eq!(
            file_stamp(&file),
            1_800_000_000,
            "same-second replacement must invalidate the icon cache"
        );
        drop(handle);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn item_digest_distinguishes_real_mode_from_empty_virtual_card() {
        assert_eq!(virtual_items_digest(None), 0);
        assert_eq!(virtual_items_digest(Some(&[])), FNV_OFFSET);
    }

    #[test]
    fn item_digest_is_order_independent() {
        let a = [item("a.txt", "a"), item("b.txt", "b")];
        let b = [item("b.txt", "b"), item("a.txt", "a")];
        assert_eq!(
            virtual_items_digest(Some(&a)),
            virtual_items_digest(Some(&b))
        );
    }

    #[test]
    fn item_digest_detects_same_count_rename_and_replacement() {
        let original = [item("a.txt", "a")];
        let renamed = [item("b.txt", "b")];
        let same_label_new_path = [item("b.txt", "a")];
        let baseline = virtual_items_digest(Some(&original));
        assert_ne!(baseline, virtual_items_digest(Some(&renamed)));
        assert_ne!(baseline, virtual_items_digest(Some(&same_label_new_path)));
        assert_eq!(baseline, virtual_items_digest(Some(&original)));
    }
}
