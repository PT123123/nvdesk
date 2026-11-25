//! Organizer panel backgrounds (格子背景): translucent "glass" cards above the
//! wallpaper, drawn with plain GDI + window regions so they are guaranteed to
//! composite on this 25H2 desktop. They are click-through: the user must keep
//! being able to open the folders inside the cards. The look is a vertical
//! glass gradient (accent-tinted top fading to white), a double-edge rim
//! (bright outer line + faint inner line) and a capsule title pill with a
//! full-colour accent dot.
//!
//! Why three windows: a layered window has ONE uniform opacity
//! (`SetLayeredWindowAttributes` + `LWA_ALPHA`). The earlier single window had
//! to use a 65 % milky fill so the title stayed readable — that was the "ugly"
//! version. Splitting the chrome into three windows gives each element its own
//! opacity: 20 % fill, ~51 % hairline rim, ~92 % title pill. `UpdateLayeredWindow`
//! would allow that in one window, but it did not composite here (the user saw
//! no cards at all), so this stays on the proven GDI path.
//!
//! Threading: Win32 destroys windows with their owning thread, so all three
//! windows live on a dedicated worker thread that blocks on a command channel
//! and never exits.

#![cfg(windows)]

use crate::organizer::{LiveDragHandle, Panel};
use anyhow::{anyhow, Result};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CombineRgn, CreateFontW, CreateRectRgn, CreateRoundRectRgn,
    CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, GetDC, RedrawWindow, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, SetWindowRgn, RGN_DIFF, RGN_OR, RDW_ERASE,
    RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetClientRect, GetCursorPos, GetWindow, GetWindowLongPtrW, HTCLIENT, HTTRANSPARENT, IsIconic,
    IsWindow, LoadCursorW, PeekMessageW, PM_REMOVE, PostMessageW, RegisterClassW, SetCursor,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, TrackPopupMenu,
    TranslateMessage, CS_DBLCLKS, GWLP_USERDATA, GW_HWNDPREV, HWND_TOP, IDC_SIZEALL, LWA_ALPHA,
    MF_SEPARATOR, MF_STRING, SC_MINIMIZE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNA, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCHITTEST,
    WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_SYSCOMMAND, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOPARENTNOTIFY, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;

/// Panel corner radius (px).
const RADIUS: i32 = 18;
/// Inner hairline of the rim: a dimmer second line 3 px inside the bright
/// outer line — the classic glass double-edge.
const RIM_INNER_RGB: u32 = 0x00D0_BA_A8; // 0x00BBGGRR → #A8BAD0
/// Cool glass tint for cards without an accent colour, blended into white at
/// the top of the fill gradient.
const GLASS_TINT_RGB: u32 = 0x00EE_C4_9E; // 0x00BBGGRR → #9EC4EE
/// Top-of-card tint strength; hover raises it so the card visibly reacts.
const TINT_TOP: f32 = 0.20;
const TINT_TOP_HOVER: f32 = 0.35;
/// Extra pill width for the accent dot on the title.
const TITLE_DOT_ROOM: i32 = 12;
/// How long a released drag holds its snapped cell while the daemon re-arranges
/// the real icons (a cross-process arrange with shoves can take seconds).
const PENDING_HOLD_MS: u64 = 10_000;
/// Fill: barely-there frost (20 % white).
const FILL_ALPHA: u8 = 52;
/// Hairline rim: crisp but translucent cool white.
const RIM_ALPHA: u8 = 130;
const RIM_RGB: u32 = 0x00FF_FA_F7; // 0x00BBGGRR → #F7FAFF
/// Title pill: iOS-style white tag, dark text, nearly opaque.
const TITLE_ALPHA: u8 = 235;
const TITLE_TEXT_RGB: u32 = 0x001E_1C_1C; // #1C1C1E
const TITLE_FONT_H: i32 = -14;
const TITLE_PILL_H: i32 = 26;
const TITLE_PAD_X: i32 = 10;
/// Re-assert/re-paint cadence while cards are on screen. Short enough that a
/// card hidden by the desktop or a fullscreen app comes back imperceptibly.
const REFRESH_MS: u64 = 400;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fill = 0,
    Rim = 1,
    Title = 2,
}

impl Kind {
    fn class(self) -> &'static str {
        match self {
            Kind::Fill => "nvdesk_boxbg",
            Kind::Rim => "nvdesk_boxrim",
            Kind::Title => "nvdesk_boxtitle",
        }
    }
}

/// Painted data owned by one window (freed on WM_NCDESTROY / replacement).
struct PaintData {
    kind: Kind,
    /// (pill rect, label, accent colour, owning panel index) — Title only.
    /// The panel index lets the pill drive the same drag state as the body.
    pills: Vec<(RECT, String, u32, usize)>,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    /// Per-panel fill rect (client coords) and its accent colour.
    fills: Vec<(RECT, u32)>,
    /// Card hit rects (window-local) for hover / click / drag, in the same
    /// order as `fills`. Only the Fill window needs these.
    cards: Vec<RECT>,
    /// Full panel data (labels for the details menu). Fill window only.
    panels: Vec<Panel>,
    /// Window origin in screen coords, used to translate hit-test points.
    origin: (i32, i32),
}

/// The three card windows, published by the worker so the wnd proc can
/// invalidate all of them when hover / drag state changes.
// Raw isize handles (not HWND/*mut c_void) so the state is Send across the
// worker thread boundary.
static WINDOWS: OnceLock<Mutex<(isize, isize, isize)>> = OnceLock::new();

fn windows() -> &'static Mutex<(isize, isize, isize)> {
    WINDOWS.get_or_init(|| Mutex::new((0, 0, 0)))
}

fn repaint_cards() {
    let wins = *windows().lock().unwrap_or_else(|e| e.into_inner());
    for handle in [wins.0, wins.1, wins.2] {
        if handle == 0 {
            continue;
        }
        unsafe {
            RedrawWindow(
                handle as HWND,
                std::ptr::null(),
                std::ptr::null_mut(),
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_ERASE,
            )
        };
    }
}

/// Layout signature: repaint only when the cards actually change.
#[derive(Debug, Clone, PartialEq)]
struct Signature(Vec<(i32, i32, i32, i32, Option<String>, Option<u32>, u8)>);

struct RenderState {
    fill: Option<HWND>,
    rim: Option<HWND>,
    title: Option<HWND>,
    signature: Option<Signature>,
    panels: Vec<Panel>,
    /// Last painted drag frame (card index, dx, dy) — skips repaints while a
    /// released drag holds the same snapped cell.
    last_active: Option<(usize, i32, i32)>,
    /// Live drag follower: open cross-process mover + the cumulative cell
    /// offset the icons currently sit at. Some only while the button is down.
    live: Option<(LiveDragHandle, i32, i32)>,
}

enum BgCmd {
    Show(Vec<Panel>),
    Hide,
}

static CMD_TX: OnceLock<Mutex<Sender<BgCmd>>> = OnceLock::new();

// --- mouse interaction --------------------------------------------------------

/// Events the card chrome sends back to the daemon (re-arrange / hide / move).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoxEvent {
    Rearrange,
    HideCards,
    MoveCard { group: String, dx_cells: i32, dy_cells: i32 },
}

static EVENT_TX: OnceLock<Mutex<Sender<BoxEvent>>> = OnceLock::new();

/// Register the daemon's event receiver. Safe to call once.
pub fn set_event_sender(tx: Sender<BoxEvent>) -> Result<()> {
    EVENT_TX.set(Mutex::new(tx)).map_err(|_| anyhow!("boxbg event sender already set"))
}

fn emit(ev: BoxEvent) {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(ev);
    }
}

#[derive(Default)]
struct UiState {
    hover: Option<usize>,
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
    /// Started on the title pill: a plain release stays silent (the pill's
    /// gestures are drag and double-click, not the body's click menu).
    from_pill: bool,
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
    tx.send(cmd).map_err(|_| anyhow!("boxbg worker thread is gone"))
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
    }
    let mut state = RenderState {
        fill: None,
        rim: None,
        title: None,
        signature: None,
        panels: Vec::new(),
        last_active: None,
        live: None,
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
                    state.panels = panels;
                    state.last_active = None;
                    state.live = None;
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, false) {
                        tracing::warn!(error = %error, "boxbg show failed");
                    }
                    last_refresh = std::time::Instant::now();
                }
                BgCmd::Hide => {
                    hide_all(&state);
                    state.panels.clear();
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
        // Mouse interaction is driven here rather than in the window proc: a
        // single 30 ms poll handles hover-highlight (including entering from
        // / leaving to an icon hole) and live drag feedback in one place.
        if !state.panels.is_empty() {
            let (drag, pending, pending_at, hover_before) = {
                let guard = ui().lock().unwrap_or_else(|e| e.into_inner());
                (guard.drag.clone(), guard.pending.clone(), guard.pending_at, guard.hover)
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
            let hold = if expired { None } else { pending };
            let drag_card = drag.as_ref().map(|d| d.card);
            let active = drag.or(hold);
            let mut point = POINT { x: 0, y: 0 };
            let cursor = unsafe { GetCursorPos(&mut point) } != 0;
            let hover = if cursor {
                state
                    .panels
                    .iter()
                    .position(|p| {
                        point.x >= p.rect_screen.0
                            && point.x < p.rect_screen.2
                            && point.y >= p.rect_screen.1
                            && point.y < p.rect_screen.3
                    })
            } else {
                None
            };
            if let Some(active) = &active {
                // The glass snaps to whole icon cells WHILE dragging — the
                // same snap the release commits — so what the user sees is
                // exactly where the card will land, with no jump on release.
                // A held drag would repaint the same frame every 30 ms; paint
                // only when the snapped cell actually changed (or the periodic
                // refresh is due).
                let (cw, ch) = state
                    .panels
                    .get(active.card)
                    .map(|p| p.cell)
                    .unwrap_or((75, 122));
                let snap = |v: i32, cell: i32| {
                    let cell = cell.max(1);
                    ((v as f32 / cell as f32).round() as i32) * cell
                };
                let snapped = Drag {
                    dx: snap(active.dx, cw),
                    dy: snap(active.dy, ch),
                    ..active.clone()
                };
                let key = (active.card, snapped.dx, snapped.dy);
                let refresh_due =
                    last_refresh.elapsed() >= std::time::Duration::from_millis(REFRESH_MS);
                if state.last_active != Some(key) || refresh_due {
                    let display = panels_with_drag(&state.panels, &Some(snapped.clone()));
                    if let Err(error) = show_on_worker(&mut state, &display, true) {
                        tracing::warn!(error = %error, "boxbg drag repaint failed");
                    }
                    last_refresh = std::time::Instant::now();
                }
                // While the button is still down, carry the REAL icons along
                // cell by cell (fire-and-forget; the arrange on release
                // re-verifies everything). The parked drag watcher must not
                // see these transient positions — LiveDragHandle holds
                // ARRANGING for its whole lifetime.
                if let Some(card) = drag_card {
                    let (cells_x, cells_y) = (snapped.dx / cw.max(1), snapped.dy / ch.max(1));
                    let mut live = state.live.take();
                    if live.is_none() {
                        live = crate::organizer::begin_live_drag()
                            .ok()
                            .map(|handle| (handle, cells_x, cells_y));
                    }
                    if let Some((handle, from_x, from_y)) = &mut live {
                        if (*from_x, *from_y) != (cells_x, cells_y) {
                            if let Some(group) =
                                state.panels.get(card).map(|p| p.group_title.clone())
                            {
                                handle.shift(
                                    &state.panels,
                                    &group,
                                    (*from_x, *from_y),
                                    (cells_x, cells_y),
                                );
                            }
                            *from_x = cells_x;
                            *from_y = cells_y;
                        }
                    }
                    state.live = live;
                }
                state.last_active = Some(key);
                was_dragging = true;
            } else {
                state.live = None;
                state.last_active = None;
                if was_dragging {
                    // Snap back to the real layout; the daemon re-arranges the
                    // icons to the committed cells in parallel.
                    was_dragging = false;
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, true) {
                        tracing::warn!(error = %error, "boxbg drag restore failed");
                    }
                }
                if hover != hover_before {
                    ui().lock().unwrap_or_else(|e| e.into_inner()).hover = hover;
                    repaint_cards();
                }
                // Keep the cards on screen without waiting for the daemon's
                // 2 s poll. Progman can raise itself above them when a
                // fullscreen app or "show desktop" ends, and a layered window
                // whose surface was discarded paints nothing until invalidated.
                if last_refresh.elapsed() >= std::time::Duration::from_millis(REFRESH_MS) {
                    last_refresh = std::time::Instant::now();
                    let panels = state.panels.clone();
                    if let Err(error) = show_on_worker(&mut state, &panels, true) {
                        tracing::warn!(error = %error, "boxbg refresh failed");
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}

fn hide_all(state: &RenderState) {
    // Our own hide must go through; only the shell's show-desktop hides are
    // refused (see WM_WINDOWPOSCHANGING).
    ALLOW_HIDE.store(true, std::sync::atomic::Ordering::Relaxed);
    for hwnd in [state.fill, state.rim, state.title].into_iter().flatten() {
        unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    ALLOW_HIDE.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Set while we hide the cards ourselves so the veto in
/// `WM_WINDOWPOSCHANGING` does not block it.
static ALLOW_HIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn show_on_worker(state: &mut RenderState, panels: &[Panel], force: bool) -> Result<()> {
    // The desktop shell (Progman/DefView) must be alive: painting cards over a
    // dead shell only adds more black to an already black desktop.
    let host = crate::icons::shell_host_window() as HWND;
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
                )
            })
            .collect(),
    );
    let changed = state.signature.as_ref() != Some(&signature);

    let fill = ensure_window(&mut state.fill, Kind::Fill)?;
    let rim = ensure_window(&mut state.rim, Kind::Rim)?;
    let title = ensure_window(&mut state.title, Kind::Title)?;
    *windows().lock().unwrap_or_else(|e| e.into_inner()) = (fill as isize, rim as isize, title as isize);

    if changed {
        let offset = (left, top);
        apply_regions(fill, Kind::Fill, panels, offset);
        apply_regions(rim, Kind::Rim, panels, offset);
        apply_regions(title, Kind::Title, panels, offset);
        state.signature = Some(signature);
    }

    // Desktop band: directly above Progman, below every normal window.
    unsafe {
        place_above_desktop(host, fill, rim, title, (left, top, width, height));
        for (hwnd, alpha) in [
            (fill, panels.first().map(|p| p.fill_alpha).unwrap_or(FILL_ALPHA)),
            (rim, RIM_ALPHA),
            (title, TITLE_ALPHA),
        ] {
            SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
            // The shell can also park the cards as minimised windows (Win+D);
            // SW_SHOWNA leaves those minimised, so restore without activating.
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            } else {
                ShowWindow(hwnd, SW_SHOWNA);
            }
            if changed || force {
                // Re-paint synchronously: a layered window that lost its
                // surface (fullscreen app, DWM restart) would otherwise stay
                // blank until something else invalidates it.
                RedrawWindow(
                    hwnd,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    RDW_INVALIDATE | RDW_UPDATENOW | RDW_ERASE,
                );
            }
        }
    }
    Ok(())
}

/// Stack `fill` < `rim` < `title` immediately above the desktop host.
///
/// `HWND_BOTTOM` alone is not enough: pressing Win+D raises the desktop above
/// the normal windows, so a bottom-placed window ends up *behind* the
/// wallpaper. Inserting directly below whatever sits above the desktop keeps
/// the cards in the desktop band in both states.
unsafe fn place_above_desktop(
    host: HWND,
    fill: HWND,
    rim: HWND,
    title: HWND,
    rect: (i32, i32, i32, i32),
) {
    let (left, top, width, height) = rect;
    let ours = [fill, rim, title];
    let anchor = if host.is_null() {
        std::ptr::null_mut()
    } else {
        GetWindow(host, GW_HWNDPREV)
    };
    if ours.contains(&anchor) {
        // Already in the band: keep the relative order, only reposition.
        for hwnd in [title, rim, fill] {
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
    // Every insert lands directly below `anchor`, pushing earlier windows down,
    // so the list is reversed; with HWND_TOP the last insert is the highest.
    let order: [HWND; 3] = if anchor.is_null() {
        [fill, rim, title]
    } else {
        [title, rim, fill]
    };
    for hwnd in order {
        let after = if anchor.is_null() { HWND_TOP } else { anchor };
        SetWindowPos(hwnd, after, left, top, width, height, SWP_NOACTIVATE);
    }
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
fn apply_regions(hwnd: HWND, kind: Kind, panels: &[Panel], offset: (i32, i32)) {
    let (ox, oy) = offset;
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    let mut pills: Vec<(RECT, String, u32, usize)> = Vec::new();
    let mut fills: Vec<(RECT, u32)> = Vec::new();
    let mut cards: Vec<RECT> = Vec::new();

    let measure_dc = if kind == Kind::Title {
        unsafe { GetDC(hwnd) }
    } else {
        std::ptr::null_mut()
    };
    let font = if kind == Kind::Title {
        unsafe { create_font() }
    } else {
        std::ptr::null_mut()
    };
    let old_font = if measure_dc.is_null() || font.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { SelectObject(measure_dc, font) }
    };

    for (panel_index, panel) in panels.iter().enumerate() {
        let l = panel.rect_screen.0 - ox;
        let t = panel.rect_screen.1 - oy;
        let r = panel.rect_screen.2 - ox;
        let b = panel.rect_screen.3 - oy;
        match kind {
            Kind::Fill => {
                let piece = unsafe { CreateRoundRectRgn(l, t, r + 1, b + 1, RADIUS, RADIUS) };
                unsafe {
                    CombineRgn(region, region, piece, RGN_OR);
                    DeleteObject(piece);
                }
                // Punch out every icon's click cell so the REAL desktop icon
                // below still gets mouse messages. Slots are list-view client
                // coords; shift by the client→screen delta, then by the
                // window origin to land in our window-local space.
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
                fills.push((
                    RECT { left: l, top: t, right: r, bottom: b },
                    panel.color.unwrap_or(0x00FF_FFFF),
                ));
                cards.push(RECT { left: l, top: t, right: r, bottom: b });
            }
            Kind::Rim => {
                // Double-edge glass: a bright 1 px rim plus a dimmer hairline
                // 3 px inside. WM_PAINT fills the rects in two colours and the
                // region decides which pixels survive.
                let outer = unsafe { CreateRoundRectRgn(l, t, r + 1, b + 1, RADIUS, RADIUS) };
                let outer_hole = unsafe {
                    CreateRoundRectRgn(l + 1, t + 1, r, b, (RADIUS - 2).max(2), (RADIUS - 2).max(2))
                };
                let inner = unsafe {
                    CreateRoundRectRgn(
                        l + 3,
                        t + 3,
                        r - 2,
                        b - 2,
                        (RADIUS - 6).max(2),
                        (RADIUS - 6).max(2),
                    )
                };
                let inner_hole = unsafe {
                    CreateRoundRectRgn(
                        l + 4,
                        t + 4,
                        r - 3,
                        b - 3,
                        (RADIUS - 8).max(2),
                        (RADIUS - 8).max(2),
                    )
                };
                unsafe {
                    CombineRgn(outer, outer, outer_hole, RGN_DIFF);
                    CombineRgn(inner, inner, inner_hole, RGN_DIFF);
                    CombineRgn(region, region, outer, RGN_OR);
                    CombineRgn(region, region, inner, RGN_OR);
                    DeleteObject(outer);
                    DeleteObject(outer_hole);
                    DeleteObject(inner);
                    DeleteObject(inner_hole);
                }
                // The rect list drives the two-tone paint below (colour unused).
                fills.push((RECT { left: l, top: t, right: r, bottom: b }, 0));
            }
            Kind::Title => {
                if !panel.show_title {
                    continue;
                }
                let text_w = measure_text(measure_dc, &panel.title);
                let text_w = text_w.clamp(40, (r - l - 2 * TITLE_PAD_X - TITLE_DOT_ROOM).max(40));
                let pill = RECT {
                    left: l + TITLE_PAD_X,
                    top: t + 7,
                    right: l + TITLE_PAD_X + text_w + 2 * TITLE_PAD_X + TITLE_DOT_ROOM,
                    bottom: t + 7 + TITLE_PILL_H,
                };
                let piece = unsafe {
                    CreateRoundRectRgn(
                        pill.left,
                        pill.top,
                        pill.right + 1,
                        pill.bottom + 1,
                        TITLE_PILL_H / 2,
                        TITLE_PILL_H / 2,
                    )
                };
                unsafe {
                    CombineRgn(region, region, piece, RGN_OR);
                    DeleteObject(piece);
                }
                pills.push((
                    pill,
                    panel.title.clone(),
                    panel.color.unwrap_or(GLASS_TINT_RGB),
                    panel_index,
                ));
            }
        }
    }

    if !old_font.is_null() {
        unsafe { SelectObject(measure_dc, old_font) };
    }
    if !measure_dc.is_null() {
        unsafe { ReleaseDC(hwnd, measure_dc) };
    }

    // Publish the new paint data (drop the previous box, free its font).
    // Title carries the panels too: its pills drive the same drag state as
    // the card body, and the release handler reads panel info from here.
    let panels = if matches!(kind, Kind::Fill | Kind::Title) {
        panels.to_vec()
    } else {
        Vec::new()
    };
    let data = Box::new(PaintData {
        kind,
        pills,
        font,
        fills,
        cards,
        panels,
        origin: (ox, oy),
    });
    let ptr = Box::into_raw(data);
    unsafe {
        let old = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        if old != 0 {
            let old = Box::from_raw(old as *mut PaintData);
            if !old.font.is_null() {
                DeleteObject(old.font);
            }
        }
        SetWindowRgn(hwnd, region, 0); // region is empty for an empty title set
    }
}

fn measure_text(dc: windows_sys::Win32::Graphics::Gdi::HDC, text: &str) -> i32 {
    if dc.is_null() {
        return 80;
    }
    let label: Vec<u16> = text.encode_utf16().collect();
    let mut rc = RECT { left: 0, top: 0, right: 2000, bottom: 40 };
    unsafe {
        DrawTextW(dc, label.as_ptr(), label.len() as i32, &mut rc, 0x400 | 0x20); // CALCRECT|SINGLELINE
    }
    (rc.right - rc.left).max(0)
}

unsafe fn create_font() -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face: Vec<u16> = "Microsoft YaHei UI"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    CreateFontW(
        TITLE_FONT_H, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr(),
    )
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

    // Rim stays click-through (it is just a 1px outline). Fill and Title are
    // interactive: Fill's region has the real icon slots punched out, so the
    // card body around the icons can be hovered / dragged / right-clicked
    // while every icon itself still receives the click.
    let mut ex_style =
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_NOPARENTNOTIFY;
    if kind == Kind::Rim {
        ex_style |= WS_EX_TRANSPARENT;
    }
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

/// Which card's title pill contains this window-local point? Returns the
/// owning panel index (pills remember their panel so the pill can drive the
/// same drag state as the card body).
fn pill_at(data: &PaintData, x: i32, y: i32) -> Option<usize> {
    data.pills
        .iter()
        .find(|(r, _, _, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|p| p.3)
}

/// Which card rect contains this window-local point?
fn card_at(data: &PaintData, x: i32, y: i32) -> Option<usize> {
    data.cards.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

/// Panels with the currently dragged card shifted by its pixel delta. The
/// worker uses this for live drag feedback so the glass card follows the
/// pointer; on release the delta is snapped to icon cells and committed.
fn panels_with_drag(base: &[Panel], drag: &Option<Drag>) -> Vec<Panel> {
    let mut panels = base.to_vec();
    if let Some(d) = drag {
        let (dx, dy) = (d.dx, d.dy);
        let group = panels.get(d.card).map(|p| p.group_title.clone());
        if let Some(group) = group {
            for p in &mut panels {
                if p.group_title == group {
                    p.rect_screen.0 += dx;
                    p.rect_screen.1 += dy;
                    p.rect_screen.2 += dx;
                    p.rect_screen.3 += dy;
                    // Keep the client↔screen delta intact so apply_regions
                    // punches the icon holes at the shifted slot positions.
                    p.rect_client.0 += dx;
                    p.rect_client.1 += dy;
                    p.rect_client.2 += dx;
                    p.rect_client.3 += dy;
                    for slot in &mut p.slots_client {
                        slot.0 += dx;
                        slot.1 += dy;
                    }
                }
            }
        }
    }
    panels
}

/// Open a card item by its label: resolve against the real desktop scan so
/// hidden extensions don't matter, then ShellExecute it.
fn open_card_item(label: &str) {
    let Some(dir) = dirs::desktop_dir() else { return };
    let lower = label.trim().to_lowercase();
    let items = crate::organizer::scan_desktop(&dir);
    let found = items.iter().find(|it| {
        let name = it.name.to_lowercase();
        let stem = std::path::Path::new(&it.name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        name == lower || stem == lower
    });
    let path = found.map(|it| it.path.clone()).unwrap_or_else(|| dir.join(label.trim()));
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
    AppendMenuW(menu, MF_STRING, MENU_SETTINGS, wide("编辑卡片（打开设置）").as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_REARRANGE, wide("重新整理桌面").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_HIDE, wide("隐藏卡片（显示图标）").as_ptr());
    // Real item list: opening one launches the file/folder via ShellExecute.
    if let Some(panel) = data.panels.get(idx) {
        if !panel.labels.is_empty() {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            for (i, label) in panel.labels.iter().take(64).enumerate() {
                AppendMenuW(menu, MF_STRING, MENU_ITEM_BASE + i, wide(label).as_ptr());
            }
        }
    }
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
            if let Some(panel) = data.panels.get(idx) {
                if let Some(label) = panel.labels.get(n - MENU_ITEM_BASE) {
                    open_card_item(label);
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
        // Fill (with icon holes punched out) and title pills both claim the
        // mouse; the rim is a 1px outline and stays transparent.
        WM_NCHITTEST => {
            if kind == Some(Kind::Rim) {
                HTTRANSPARENT as isize
            } else {
                HTCLIENT as isize
            }
        }
        WM_SETCURSOR => {
            // The card body is a drag handle: show the move cursor over it.
            // Icon holes sit outside the window region, so the icons under
            // them keep Explorer's own cursor.
            if kind == Some(Kind::Fill) && (wp & 0xFFFF) == HTCLIENT as usize {
                SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                1
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_SETCURSOR => {
            // Card body AND title pill are drag handles: show the move cursor
            // over them. Icon holes sit outside the window region, so the
            // icons under them keep Explorer's own cursor.
            if matches!(kind, Some(Kind::Fill) | Some(Kind::Title))
                && (wp & 0xFFFF) == HTCLIENT as usize
            {
                SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                1
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_LBUTTONDOWN => {
            // Card body drags the card; the title pill drags it too (Fences
            // style) — both share the same drag state and the worker loop
            // does the rest. The rim stays click-through.
            if kind == Some(Kind::Fill) && !ptr.is_null() {
                if let Some(idx) = card_at(&*ptr, mx, my) {
                    SetCapture(hwnd);
                    *ui().lock().unwrap_or_else(|e| e.into_inner()) = UiState {
                        hover: Some(idx),
                        drag: Some(Drag {
                            card: idx,
                            start_x: mx,
                            start_y: my,
                            dx: 0,
                            dy: 0,
                            from_pill: false,
                        }),
                        ..Default::default()
                    };
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                }
            } else if kind == Some(Kind::Title) && !ptr.is_null() {
                if let Some(idx) = pill_at(&*ptr, mx, my) {
                    SetCapture(hwnd);
                    *ui().lock().unwrap_or_else(|e| e.into_inner()) = UiState {
                        hover: Some(idx),
                        drag: Some(Drag {
                            card: idx,
                            start_x: mx,
                            start_y: my,
                            dx: 0,
                            dy: 0,
                            from_pill: true,
                        }),
                        ..Default::default()
                    };
                    SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL as _));
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            let mut state = ui().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(d) = state.drag.as_mut() {
                d.dx = mx - d.start_x;
                d.dy = my - d.start_y;
            }
            0
        }
        WM_LBUTTONUP => {
            let dialog = {
                let mut state = ui().lock().unwrap_or_else(|e| e.into_inner());
                let drag = state.drag.take();
                state.hover = None;
                drag
            };
            ReleaseCapture();
            if let (Some(d), Some(data)) = (dialog, (!ptr.is_null()).then(|| &*ptr)) {
                if d.dx.abs() > 6 || d.dy.abs() > 6 {
                    // Commit the move, snapped to whole icon cells.
                    if let Some(panel) = data.panels.get(d.card) {
                        let (cw, ch) = panel.cell;
                        let dx_cells = ((d.dx as f32 / cw.max(1) as f32).round()) as i32;
                        let dy_cells = ((d.dy as f32 / ch.max(1) as f32).round()) as i32;
                        if dx_cells != 0 || dy_cells != 0 {
                            emit(BoxEvent::MoveCard {
                                group: panel.group_title.clone(),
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
                                from_pill: d.from_pill,
                            });
                            state.pending_at = Some(std::time::Instant::now());
                        }
                    }
                } else if !d.from_pill {
                    // No movement → a click on the card BODY: open the detail
                    // menu. (A plain release on the pill stays silent — the
                    // pill's gestures are drag and double-click.)
                    let mut pt = POINT { x: mx, y: my };
                    let (ox, oy) = data.origin;
                    if ClientToScreen(hwnd, &mut pt) != 0 {
                        show_card_menu(hwnd, data, d.card, pt.x, pt.y);
                    } else {
                        show_card_menu(hwnd, data, d.card, mx + ox, my + oy);
                    }
                }
            }
            repaint_cards();
            0
        }
        WM_RBUTTONDOWN => {
            // Body and pill both open the card menu on right-click.
            if !ptr.is_null() && matches!(kind, Some(Kind::Fill) | Some(Kind::Title)) {
                let idx = if kind == Some(Kind::Fill) {
                    card_at(&*ptr, mx, my)
                } else {
                    pill_at(&*ptr, mx, my)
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
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PaintData;
            let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let hover = ui().lock().unwrap_or_else(|e| e.into_inner()).hover;
            let kind = (!ptr.is_null()).then(|| (*ptr).kind);
            let fills: &[(RECT, u32)] = if matches!(kind, Some(Kind::Fill) | Some(Kind::Rim)) {
                &(*ptr).fills
            } else {
                &[]
            };
            if fills.is_empty() {
                // Title windows paint their pills below; this plain fill only
                // serves a degenerate empty region.
                let brush = CreateSolidBrush(0x00FF_FFFF);
                FillRect(ps.hdc, &rc, brush);
                DeleteObject(brush);
            } else if kind == Some(Kind::Rim) {
                // Two-tone double edge: the region keeps only the outer ring
                // and the inner hairline, so two rect fills suffice.
                for (rect, _) in fills {
                    let brush = CreateSolidBrush(RIM_RGB);
                    FillRect(ps.hdc, rect, brush);
                    DeleteObject(brush);
                    let inner = RECT {
                        left: rect.left + 1,
                        top: rect.top + 1,
                        right: rect.right - 1,
                        bottom: rect.bottom - 1,
                    };
                    if inner.right > inner.left && inner.bottom > inner.top {
                        let brush = CreateSolidBrush(RIM_INNER_RGB);
                        FillRect(ps.hdc, &inner, brush);
                        DeleteObject(brush);
                    }
                }
            } else {
                // Vertical glass gradient: accent-tinted top fading to white.
                for (i, (rect, color)) in fills.iter().enumerate() {
                    let hovered = hover == Some(i);
                    let bands = 8;
                    let height = (rect.bottom - rect.top).max(bands);
                    let band_h = height / bands;
                    for k in 0..bands {
                        let c = fill_band_color(*color, k as f32 / (bands - 1) as f32, hovered);
                        let brush = CreateSolidBrush(c);
                        let band = RECT {
                            left: rect.left,
                            top: rect.top + k * band_h,
                            right: rect.right,
                            bottom: if k == bands - 1 {
                                rect.bottom
                            } else {
                                rect.top + (k + 1) * band_h
                            },
                        };
                        FillRect(ps.hdc, &band, brush);
                        DeleteObject(brush);
                    }
                }
            }
            if !ptr.is_null() {
                let data = &*ptr;
                if data.kind == Kind::Title && !data.font.is_null() {
                    SelectObject(ps.hdc, data.font);
                    SetBkMode(ps.hdc, 1); // TRANSPARENT
                    SetTextColor(ps.hdc, TITLE_TEXT_RGB);
                    for (pill, text, accent, _) in &data.pills {
                        // Tinted capsule + full-colour dot: the card's accent
                        // stays legible even when the tint reads as white.
                        let brush = CreateSolidBrush(mix(0x00FF_FFFF, *accent, 0.18));
                        FillRect(ps.hdc, pill, brush);
                        DeleteObject(brush);
                        let dot = CreateSolidBrush(*accent);
                        let old = SelectObject(ps.hdc, dot);
                        let cy = (pill.top + pill.bottom) / 2;
                        Ellipse(ps.hdc, pill.left + 7, cy - 3, pill.left + 13, cy + 3);
                        SelectObject(ps.hdc, old);
                        DeleteObject(dot);
                        let mut r = *pill;
                        r.left += TITLE_PAD_X + TITLE_DOT_ROOM;
                        r.right -= 4;
                        let label: Vec<u16> = text.encode_utf16().collect();
                        DrawTextW(
                            ps.hdc,
                            label.as_ptr(),
                            label.len() as i32,
                            &mut r,
                            0x20 | 0x4 | 0x0 | 0x8000, // SINGLELINE | VCENTER | LEFT | END_ELLIPSIS
                        );
                    }
                }
            }
            EndPaint(hwnd, &mut ps);
            0
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PaintData;
            if !ptr.is_null() {
                let data = Box::from_raw(ptr);
                if !data.font.is_null() {
                    DeleteObject(data.font);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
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

/// Vertical glass gradient for one card: accent-tinted white at the top
/// fading to plain white at the bottom. Over the 20 % window alpha this reads
/// as a soft top-lit sheen instead of a flat milky rectangle; hover deepens
/// the tint (the old uniform `lighten` is gone with it).
fn fill_band_color(accent: u32, t: f32, hovered: bool) -> u32 {
    let tint = if accent == 0x00FF_FFFF { GLASS_TINT_RGB } else { accent };
    let top = mix(0x00FF_FFFF, tint, if hovered { TINT_TOP_HOVER } else { TINT_TOP });
    mix(top, 0x00FF_FFFF, t)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
