use crate::config::TrayDoubleClickAction;
use crate::errors::Result;
use crate::tray::{SessionStats, TrayEvent};
use anyhow::{anyhow, bail};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP, FILE_MAP_READ,
    FILE_MAP_WRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowW, GetClassNameW, GetCursorPos, GetWindowLongPtrW,
    WindowFromPoint, InsertMenuItemW, LoadIconW, LoadImageW, PeekMessageW, PostMessageW,
    RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage,
    GWLP_USERDATA,
    HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MENUITEMINFOW, MFS_DISABLED,
    MFT_SEPARATOR, MFT_STRING, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_STRING, MSG, PM_REMOVE,
    SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_NOANIMATION, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CLOSE, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP,
    WNDCLASSW, WS_EX_NOACTIVATE,
};

const TRAY_ICON_ID: u32 = 1;
const WM_TRAYICON: u32 = WM_APP + 1;
/// Sent by a freshly launched instance to ask the running instance to exit
/// gracefully so the new build can take over the single-instance lock.
const WM_AURA_REQUEST_EXIT: u32 = WM_APP + 2;
const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\aura-tray-single-instance";
/// Named pagefile-backed section holding the running instance's version as
/// ASCII. A new instance reads it to decide whether it may take the lock.
const INSTANCE_VERSION_SECTION_NAME: &str = "Local\\aura-tray-single-instance-version";
const INSTANCE_VERSION_SECTION_LEN: usize = 64;
const INSTANCE_VERSION_MAX_TEXT: usize = INSTANCE_VERSION_SECTION_LEN - 1;
const TRAY_REPLACEMENT_TIMEOUT: Duration = Duration::from_secs(15);
const TRAY_ICON_RESOURCE_ID: u16 = 101;
const TRAY_COMMAND_SETTINGS: u32 = 1004;
const TRAY_COMMAND_EXIT: u32 = 1005;
const TRAY_COMMAND_NEXT: u32 = 1006;
const TRAY_COMMAND_AMBIENT_SCREEN: u32 = 1007;
const TRAY_COMMAND_DESKTOP_ICONS: u32 = 1010;
const TRAY_COMMAND_LYRICS: u32 = 1011;
const TRAY_COMMAND_TIDY_ICONS: u32 = 1013;
const TRAY_COMMAND_RESTORE_ICONS: u32 = 1014;
const TRAY_COMMAND_ORGANIZER: u32 = 1015;
/// The id the system-wide keep-awake hotkey is registered under.
const AMBIENT_HOTKEY_ID: i32 = 1;
/// The virtual key the hotkey uses: `L`.
const AMBIENT_HOTKEY_VK: u32 = b'L' as u32;

/// Opts the process into dark mode so native popup menus render dark.
/// Uses the undocumented `SetPreferredAppMode` export from uxtheme.dll
/// (ordinal 135); without it, TrackPopupMenu stays light-themed with
/// unreadable light text on a white background.
unsafe fn enable_dark_mode_for_menus() {
    let uxtheme = GetModuleHandleW(wide_null("uxtheme.dll").as_ptr());
    if uxtheme.is_null() {
        return;
    }
    let Some(proc) = GetProcAddress(uxtheme, 135usize as *const u8) else {
        return;
    };
    let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(proc);
    set_preferred_app_mode(1); // PreferredAppMode::AllowDark
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
    /// Named page-backed section advertising this process's version. Dies with
    /// the guard so a replacement probe never reads a stale version.
    version_section: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
        if !self.version_section.is_null() {
            unsafe {
                CloseHandle(self.version_section);
            }
        }
    }
}

pub fn try_acquire_single_instance() -> Result<Option<SingleInstanceGuard>> {
    let name = wide_null(SINGLE_INSTANCE_MUTEX_NAME);
    let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        bail!("CreateMutexW failed");
    }

    let last_error = unsafe { GetLastError() };
    if last_error == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }

    let version_section = publish_instance_version();
    Ok(Some(SingleInstanceGuard {
        handle,
        version_section,
    }))
}

/// Publishes our version into a named section so a starting instance can tell
/// which build holds the lock. Best effort: failure only costs the version gate.
fn publish_instance_version() -> HANDLE {
    publish_version_section(INSTANCE_VERSION_SECTION_NAME)
}

/// Publishes `text` into a named pagefile-backed section and returns the section
/// handle. The object disappears once the last handle closes, so keeping the
/// handle alive *is* the advertisement.
fn publish_version_section(name_str: &str) -> HANDLE {
    let name = wide_null(name_str);
    let size: u32 = u32::try_from(INSTANCE_VERSION_SECTION_LEN).unwrap();
    // INVALID_HANDLE_VALUE asks for a pagefile-backed section; the named object
    // disappears once the last handle closes, i.e. when we drop the guard.
    let section = unsafe {
        CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            ptr::null(),
            PAGE_READWRITE,
            0,
            size,
            name.as_ptr(),
        )
    };
    if section.is_null() {
        warn!("could not publish the instance version (CreateFileMappingW)");
        return section;
    }
    let view =
        unsafe { MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, INSTANCE_VERSION_SECTION_LEN) };
    if view.Value.is_null() {
        unsafe {
            CloseHandle(section);
        }
        return ptr::null_mut();
    }
    let text = version_text();
    let mut bytes = [0u8; INSTANCE_VERSION_SECTION_LEN];
    bytes[..text.len()].copy_from_slice(text.as_bytes());
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            view.Value.cast::<u8>(),
            INSTANCE_VERSION_SECTION_LEN,
        );
        UnmapViewOfFile(view);
    }
    section
}

fn version_text() -> String {
    let info = crate::version::get_version();
    let mut text = info.version.clone();
    if !info.version_prerelease.is_empty() {
        text.push('-');
        text.push_str(&info.version_prerelease);
    }
    if text.len() > INSTANCE_VERSION_MAX_TEXT {
        text.truncate(INSTANCE_VERSION_MAX_TEXT);
    }
    text
}

/// The version advertised by the instance currently holding the lock, if any.
/// None means "no channel" — an older build, or an instance that already began
/// releasing its lock.
pub(crate) fn running_instance_version() -> Option<String> {
    read_version_section(INSTANCE_VERSION_SECTION_NAME)
}

/// Reads the version text out of a named instance section, if it exists.
fn read_version_section(name_str: &str) -> Option<String> {
    let name = wide_null(name_str);
    let section = unsafe { OpenFileMappingW(FILE_MAP_READ as FILE_MAP, 0, name.as_ptr()) };
    if section.is_null() {
        return None;
    }
    let view = unsafe { MapViewOfFile(section, FILE_MAP_READ, 0, 0, INSTANCE_VERSION_SECTION_LEN) };
    if view.Value.is_null() {
        unsafe {
            CloseHandle(section);
        }
        return None;
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(view.Value.cast::<u8>(), INSTANCE_VERSION_SECTION_LEN)
    };
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let text = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
    unsafe {
        UnmapViewOfFile(view);
        CloseHandle(section);
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Ask a running aura instance (if any) to shut down gracefully and block until
/// its single-instance lock is released, so the caller can take over.
///
/// Returns Ok(true) when the lock came free, Ok(false) when the running
/// instance did not exit within the timeout.
///
/// This powers the "new build replaces the old one" flow: instead of the new
/// process exiting because the lock is held, it signals the existing instance
/// through its tray window and then waits for that instance to drop the mutex.
pub fn request_existing_instance_exit_and_wait() -> Result<bool> {
    let hwnd = unsafe { FindWindowW(wide_null("aura_tray_window").as_ptr(), ptr::null_mut()) };
    if !hwnd.is_null() {
        let _ = unsafe { PostMessageW(hwnd, WM_AURA_REQUEST_EXIT, 0, 0) };
        info!("asked the running aura instance to exit");
    } else {
        warn!("could not locate the running instance window; will just wait for the lock to clear");
    }

    let name = wide_null(SINGLE_INSTANCE_MUTEX_NAME);
    let deadline = Instant::now() + TRAY_REPLACEMENT_TIMEOUT;
    loop {
        let handle = unsafe { CreateMutexW(ptr::null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            bail!("CreateMutexW failed while waiting for the existing instance");
        }
        let last_error = unsafe { GetLastError() };
        if last_error == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(150));
            continue;
        }
        // The lock is now free (and briefly owned by us); release it so the
        // caller's real acquire succeeds.
        unsafe {
            CloseHandle(handle);
        }
        return Ok(true);
    }
}

/// Take the single-instance lock, deciding politely who owns it.
///
/// A strictly newer build asks the running instance to exit gracefully and
/// waits for its lock; an equal or older build never disturbs the running
/// instance and reports that it should stand down.
///
/// Setting `AURA_ALLOW_MULTI_INSTANCE=1` skips the negotiation entirely so a
/// dev build can run beside an installed release (testing escape hatch; the
/// dev instance holds a suffixed mutex and does not disturb anyone).
pub fn claim_single_instance() -> Result<crate::tray::ClaimOutcome> {
    use crate::tray::ClaimOutcome;

    if std::env::var_os("AURA_ALLOW_MULTI_INSTANCE").is_some() {
        warn!("AURA_ALLOW_MULTI_INSTANCE set; claiming a dev-instance lock instead of negotiating");
        let name = wide_null(&format!("{SINGLE_INSTANCE_MUTEX_NAME}-dev-{}", std::process::id()));
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            bail!("CreateMutexW (dev lock) failed");
        }
        let version_section = publish_instance_version();
        return Ok(ClaimOutcome::Primary(SingleInstanceGuard {
            handle,
            version_section,
        }));
    }

    let ours = version_text();
    for attempt in 0..3u32 {
        if let Some(guard) = try_acquire_single_instance()? {
            return Ok(ClaimOutcome::Primary(guard));
        }

        let Some(running) = running_instance_version() else {
            // No version advertised: an older build, or one already releasing
            // the lock. Keep the pre-existing "new replaces whatever runs"
            // behaviour.
            info!("another aura instance holds the lock without advertising a version; requesting graceful exit");
            if !request_existing_instance_exit_and_wait()? {
                return Ok(ClaimOutcome::ReplacedTimedOut);
            }
            continue;
        };

        if crate::version::is_strictly_newer(&ours, &running) {
            info!(
                running_version = %running,
                this_version = %ours,
                "newer aura instance is replacing the running one"
            );
            if !request_existing_instance_exit_and_wait()? {
                return Ok(ClaimOutcome::ReplacedTimedOut);
            }
            continue;
        }

        if attempt == 0 {
            info!(
                running_version = %running,
                this_version = %ours,
                "another aura instance is already running; this one stands down"
            );
        }
        thread::sleep(Duration::from_millis(250));
        if let Some(running) = running_instance_version() {
            if !crate::version::is_strictly_newer(&ours, &running) {
                return Ok(ClaimOutcome::AlreadyRunning { version: running });
            }
        }
    }
    Ok(ClaimOutcome::ReplacedTimedOut)
}

pub struct TrayController {
    shutdown_tx: Sender<()>,
    join_handle: Option<JoinHandle<()>>,
}

impl Drop for TrayController {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(());
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn spawn(
    config_path: PathBuf,
    event_tx: UnboundedSender<TrayEvent>,
    session_stats: Arc<SessionStats>,
) -> Result<TrayController> {
    let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

    let join_handle = thread::spawn(move || {
        if let Err(error) =
            run_tray_loop(config_path, event_tx, session_stats, shutdown_rx, ready_tx)
        {
            tracing::error!(error = %error, "tray loop failed");
        }
    });

    let ready = ready_rx
        .recv()
        .map_err(|_| anyhow!("tray thread terminated during startup"))?;
    ready?;

    Ok(TrayController {
        shutdown_tx,
        join_handle: Some(join_handle),
    })
}

struct WindowData {
    event_tx: UnboundedSender<TrayEvent>,
    session_stats: Arc<SessionStats>,
    hinstance: HINSTANCE,
    config_path: PathBuf,
}

fn run_tray_loop(
    config_path: PathBuf,
    event_tx: UnboundedSender<TrayEvent>,
    session_stats: Arc<SessionStats>,
    shutdown_rx: Receiver<()>,
    ready_tx: Sender<Result<()>>,
) -> Result<()> {
    unsafe {
        enable_dark_mode_for_menus();
    }
    let class_name = wide_null("aura_tray_window");
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(ptr::null()) };

    let wnd_class = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        // The class icon is what Task Manager and Alt-Tab fall back to for
        // this window; without it they show the generic application icon.
        hIcon: load_tray_icon(hinstance),
        ..unsafe { std::mem::zeroed() }
    };
    let atom = unsafe { RegisterClassW(&wnd_class) };
    if atom == 0 {
        let _ = ready_tx.send(Err(anyhow!("RegisterClassW failed")));
        return Ok(());
    }

    let user_data = Box::new(WindowData {
        event_tx,
        session_stats: session_stats.clone(),
        hinstance,
        config_path: config_path.clone(),
    });
    let user_data_ptr = Box::into_raw(user_data);

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            user_data_ptr as *const _,
        )
    };
    if hwnd.is_null() {
        unsafe {
            drop(Box::from_raw(user_data_ptr));
        }
        let _ = ready_tx.send(Err(anyhow!("CreateWindowExW failed")));
        return Ok(());
    }

    // Published for the nvdesk engine: a desktop right-click on the wallpaper
    // window is forwarded to THIS hwnd so the shell's own context menu opens.
    let _ = TRAY_HWND.set(hwnd as usize);

    let nid = create_notify_icon_data(hwnd, hinstance);
    let add_ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
    if add_ok == 0 {
        unsafe {
            DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(Err(anyhow!("Shell_NotifyIconW(NIM_ADD) failed")));
        return Ok(());
    }

    let _ = ready_tx.send(Ok(()));
    tracing::info!("tray icon initialized");

    // The desktop right-click hook: while the nvdesk wallpaper owns the
    // desktop, right-clicks there open the nvdesk menu (see the hook docs).
    spawn_desktop_menu_poller();

    // The keep-awake overlay has a system-wide hotkey so it can be summoned
    // without reaching for the tray. A three-key chord keeps it out of the
    // way of ordinary typing, and the overlay never locks the session, so a
    // stray press is harmless.
    let hotkey_registered = unsafe {
        RegisterHotKey(
            hwnd,
            AMBIENT_HOTKEY_ID,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            AMBIENT_HOTKEY_VK,
        )
    } != 0;
    if !hotkey_registered {
        tracing::warn!("could not register the Ctrl+Alt+L hotkey; another application owns it");
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if shutdown_rx.try_recv().is_ok() {
            break;
        }

        thread::sleep(Duration::from_millis(50));
    }

    unsafe {
        if hotkey_registered {
            UnregisterHotKey(hwnd, AMBIENT_HOTKEY_ID);
        }
        Shell_NotifyIconW(NIM_DELETE, &nid);
        DestroyWindow(hwnd);
    }
    tracing::info!("tray icon shutdown complete");
    Ok(())
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let create_struct =
                lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !create_struct.is_null() {
                let data_ptr = (*create_struct).lpCreateParams as isize;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, data_ptr);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        WM_AURA_REQUEST_EXIT => {
            if let Some(data) = get_window_data(hwnd) {
                let _ = data.event_tx.send(TrayEvent::Exit);
                tracing::info!("received graceful-exit request from a new aura instance");
            }
            return 0;
        }
        WM_HOTKEY => {
            if wparam as i32 == AMBIENT_HOTKEY_ID {
                if let Some(data) = get_window_data(hwnd) {
                    let _ = data.event_tx.send(TrayEvent::ToggleAmbientScreen);
                }
            }
            return 0;
        }
        WM_TRAYICON => {
            let event_code = lparam as u32;
            if let Some(data) = get_window_data(hwnd) {
                match event_code {
                    WM_LBUTTONDBLCLK => {
                        if !data.session_stats.is_shader_active() {
                            match crate::config::read_tray_double_click(&data.config_path) {
                                TrayDoubleClickAction::Next => {
                                    let _ = data.event_tx.send(TrayEvent::NextWallpaper);
                                }
                                TrayDoubleClickAction::Picker => {
                                    let _ = data.event_tx.send(TrayEvent::OpenWallpaperPicker);
                                }
                            }
                        }
                    }
                    WM_RBUTTONUP => {
                        show_context_menu(hwnd, data);
                    }
                    _ => {}
                }
            }
            return 0;
        }
        WM_NCDESTROY => {
            let ptr_value = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if ptr_value != 0 {
                let ptr = ptr_value as *mut WindowData;
                drop(Box::from_raw(ptr));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        _ => {}
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn get_window_data(hwnd: HWND) -> Option<&'static mut WindowData> {
    let ptr_value = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ptr_value == 0 {
        None
    } else {
        Some(&mut *(ptr_value as *mut WindowData))
    }
}

fn create_notify_icon_data(hwnd: HWND, hinstance: HINSTANCE) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = load_tray_icon(hinstance);
    // A dev instance (AURA_ALLOW_MULTI_INSTANCE) runs beside an installed Aura
    // and would otherwise be indistinguishable in the tray.
    let tip = if std::env::var_os("AURA_ALLOW_MULTI_INSTANCE").is_some() {
        format!(
            "nvdesk v{} (dev) · 引擎 ABI v{}",
            NVDESK_PRODUCT_VERSION,
            nvdesk_bridge::abi::NVDESK_ABI_VERSION
        )
    } else {
        format!("Aura v{}", crate::version::get_version().version_number())
    };
    fill_tip(&mut nid.szTip, &tip);
    nid
}

/// nvdesk product milestone, shown on the tray tooltip (the crate version
/// still tracks the upstream Aura release it fused from).
pub const NVDESK_PRODUCT_VERSION: &str = "0.3";

/// The tray message window, published once created. The engine forwards
/// desktop right-clicks here (same WM_TRAYICON protocol as the icon).
pub fn tray_hwnd() -> Option<usize> {
    TRAY_HWND.get().copied()
}

static TRAY_HWND: OnceLock<usize> = OnceLock::new();

/// When the nvdesk wallpaper owns the desktop, right-clicks ON THE DESKTOP
/// open the nvdesk menu instead of the Explorer desktop menu. The daemon
/// flips this switch when the video renderer starts/stops; the low-level
/// mouse hook only intercepts while it is set.
static DESKTOP_MENU_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_desktop_menu_enabled(enabled: bool) {
    DESKTOP_MENU_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Desktop right-click monitor: a plain worker thread polling the right
/// button. NO low-level hook — LL hooks run synchronously inside the input
/// pipeline and quantize every mouse event to the hook thread's scheduler
/// latency (measured: ~50ms per event even for a passive hook → system-wide
/// mouse lag). A 10ms poll on a normal thread costs nothing on the input
/// path; the Explorer desktop menu that opens anyway gets closed before the
/// nvdesk menu takes over.
fn spawn_desktop_menu_poller() {
    thread::Builder::new()
        .name("nvdesk-desktop-menu-poll".into())
        .spawn(|| unsafe {
            const VK_RBUTTON: i32 = 0x02;
            const WM_CLOSE: u32 = 0x0010;
            loop {
                // 10ms cadence is plenty for a context menu; the thread is a
                // normal worker, off the input path entirely.
                std::thread::sleep(std::time::Duration::from_millis(10));
                if !DESKTOP_MENU_ENABLED.load(Ordering::Relaxed) {
                    continue;
                }
                // right button currently DOWN?
                if GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000 == 0 {
                    continue;
                }
                let mut pt = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut pt) == 0 {
                    continue;
                }
                let hit = WindowFromPoint(pt);
                let mut cls = [0u16; 64];
                GetClassNameW(hit, cls.as_mut_ptr(), 64);
                let len = cls.iter().position(|&c| c == 0).unwrap_or(0);
                let class = String::from_utf16_lossy(&cls[..len]);
                if class != "Progman" && class != "SHELLDLL_DefView" && class != "WorkerW" {
                    continue;
                }
                // wait for the button release, then a beat for Explorer's own
                // desktop menu to appear
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    if GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000 == 0 {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(140));
                // close the Explorer desktop menu if it opened
                let mut closed_any = false;
                for _ in 0..3 {
                    let menu = FindWindowW(wide_null("#32768").as_ptr(), std::ptr::null());
                    if !menu.is_null() {
                        PostMessageW(menu, WM_CLOSE, 0, 0);
                        closed_any = true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
                let _ = closed_any;
                // open the nvdesk menu at the cursor (same protocol as the
                // tray icon right-click)
                if let Some(hwnd) = TRAY_HWND.get() {
                    PostMessageW(*hwnd as HWND, WM_TRAYICON, 0, WM_RBUTTONUP as LPARAM);
                }
                // debounce so one right-click cannot queue multiple menus
                while GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000 != 0 {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        })
        .expect("spawn desktop menu poller");
}

unsafe fn show_context_menu(hwnd: HWND, data: &mut WindowData) {
    let mut anchor_point: POINT = std::mem::zeroed();
    if GetCursorPos(&mut anchor_point) == 0 {
        tracing::warn!("GetCursorPos failed for tray menu");
        return;
    }

    let menu = CreatePopupMenu();
    if menu.is_null() {
        tracing::warn!("CreatePopupMenu failed");
        return;
    }

    let settings_label = wide_null("设置");
    let ambient_screen_label = wide_null("锁屏（仿真保活）");
    let ambient_hint_label = wide_null("仿真界面：不会锁定 Windows；Esc 退出");
    let exit_label = wide_null("退出");
    let next_label = wide_null("下一张");
    let icons_label = wide_null(if nvdesk_bridge::icons::icons_visible() {
        "桌面图标（隐藏）"
    } else {
        "桌面图标（显示）"
    });
    let lyrics_label = wide_null(if nvdesk_lyrics_enabled() {
        "歌词（关闭）"
    } else {
        "歌词（开启）"
    });
    let organizer_label = wide_null(if nvdesk_organizer_enabled() {
        "桌面格子（关闭）"
    } else {
        "桌面格子（开启）"
    });
    let tidy_icons_label = wide_null("图标整理");
    let restore_icons_label = wide_null("恢复图标位置");

    // The right-click menu is intentionally minimal: the wallpaper picker and
    // the settings form now share one tabbed window, so "设置" opens it and the
    // double-click action (configurable) covers the common "open" gesture.
    // "下一张" keeps the instant switch reachable even when the double-click
    // opens the window instead.
    let mut position: u32 = 0;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_NEXT, next_label.as_ptr()) {
        tracing::warn!("failed to add Next tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_SETTINGS,
        settings_label.as_ptr(),
    ) {
        tracing::warn!("failed to add Settings tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_DESKTOP_ICONS,
        icons_label.as_ptr(),
    ) {
        tracing::warn!("failed to add desktop icons tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_LYRICS, lyrics_label.as_ptr()) {
        tracing::warn!("failed to add lyrics tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_ORGANIZER, organizer_label.as_ptr()) {
        tracing::warn!("failed to add organizer tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_TIDY_ICONS,
        tidy_icons_label.as_ptr(),
    ) {
        tracing::warn!("failed to add tidy-icons tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_RESTORE_ICONS,
        restore_icons_label.as_ptr(),
    ) {
        tracing::warn!("failed to add restore-icons tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_AMBIENT_SCREEN,
        ambient_screen_label.as_ptr(),
    ) {
        tracing::warn!("failed to add ambient screen tray menu item");
    }
    position += 1;
    if !insert_disabled_menu_item(menu, position, ambient_hint_label.as_ptr()) {
        tracing::warn!("failed to add ambient screen hint tray menu item");
    }
    position += 1;
    if !insert_separator_menu_item(menu, position) {
        tracing::warn!("failed to add separator tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_EXIT, exit_label.as_ptr()) {
        tracing::warn!("failed to add Exit tray menu item");
    }

    SetForegroundWindow(hwnd);
    let selected_command = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NOANIMATION,
        anchor_point.x,
        anchor_point.y,
        0,
        hwnd,
        ptr::null(),
    );
    if selected_command != 0 {
        handle_tray_command(hwnd, data, selected_command as u32);
    }
    PostMessageW(hwnd, WM_NULL, 0, 0);

    DestroyMenu(menu);
}

unsafe fn handle_tray_command(_hwnd: HWND, data: &mut WindowData, command_id: u32) {
    match command_id {
        TRAY_COMMAND_NEXT => {
            let _ = data.event_tx.send(TrayEvent::NextWallpaper);
        }
        TRAY_COMMAND_SETTINGS => {
            let _ = data.event_tx.send(TrayEvent::OpenSettings);
        }
        TRAY_COMMAND_DESKTOP_ICONS => {
            let _ = data.event_tx.send(TrayEvent::ToggleDesktopIcons);
        }
        TRAY_COMMAND_LYRICS => {
            let _ = data.event_tx.send(TrayEvent::ToggleLyrics);
        }
        TRAY_COMMAND_ORGANIZER => {
            let _ = data.event_tx.send(TrayEvent::ToggleOrganizer);
        }
        TRAY_COMMAND_TIDY_ICONS => {
            let _ = data.event_tx.send(TrayEvent::TidyIcons);
        }
        TRAY_COMMAND_RESTORE_ICONS => {
            let _ = data.event_tx.send(TrayEvent::RestoreIcons);
        }
        TRAY_COMMAND_AMBIENT_SCREEN => {
            let _ = data.event_tx.send(TrayEvent::ToggleAmbientScreen);
        }
        TRAY_COMMAND_EXIT => {
            let _ = data.event_tx.send(TrayEvent::Exit);
        }
        _ => {}
    }
}

/// Reads `lyrics.enabled` from the HCL config without a full parse: the tray
/// only needs one scalar and re-reading the file keeps the menu label fresh.
fn nvdesk_lyrics_enabled() -> bool {
    let Some(path) = read_tray_config_path() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let mut in_lyrics = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("lyrics") && line.contains('{') {
            in_lyrics = true;
            // inline form: `lyrics = { enabled = true, ... }`
            if line.contains("enabled") && line.contains("true") {
                return true;
            }
            continue;
        }
        if in_lyrics {
            if line.contains('}') {
                in_lyrics = false;
                continue;
            }
            if line.starts_with("enabled") {
                return line.contains("true");
            }
        }
    }
    false
}

/// Reads `organizer.enabled` from the HCL config the same way
/// [`nvdesk_lyrics_enabled`] does — one scalar for the tray menu label.
fn nvdesk_organizer_enabled() -> bool {
    let Some(path) = read_tray_config_path() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('#') && line.starts_with("organizer") && line.contains('{') {
            in_section = true;
            // inline form: `organizer = { enabled = true, monitor = 0 }`
            if line.contains("enabled") {
                return line.contains("true");
            }
            continue;
        }
        if in_section {
            if line.contains('}') {
                in_section = false;
                continue;
            }
            if line.starts_with("enabled") {
                return line.contains("true");
            }
        }
    }
    false
}

fn read_tray_config_path() -> Option<std::path::PathBuf> {
    let home = dirs::home_dir()?;
    let path = home.join(".config").join("aura.hcl");
    path.is_file().then_some(path)
}

pub fn open_settings(path: &Path) -> Result<()> {
    let operation = wide_null("open");
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let path = wide_null(&path.to_string_lossy());
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            operation.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        bail!("ShellExecuteW failed to open the Aura settings file");
    }
    Ok(())
}

unsafe fn insert_command_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
    command_id: u32,
    label: *const u16,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_ID | MIIM_STRING | MIIM_FTYPE;
    menu_item.fType = MFT_STRING;
    menu_item.wID = command_id;
    menu_item.dwTypeData = label as *mut u16;
    InsertMenuItemW(menu, position, 1, &menu_item) != 0
}

unsafe fn insert_separator_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_FTYPE;
    menu_item.fType = MFT_SEPARATOR;
    InsertMenuItemW(menu, position, 1, &menu_item) != 0
}

/// A greyed-out line that only documents a shortcut.
unsafe fn insert_disabled_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
    label: *const u16,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_FTYPE | MIIM_STRING | MIIM_STATE;
    menu_item.fType = MFT_STRING;
    menu_item.fState = MFS_DISABLED;
    menu_item.dwTypeData = label as *mut u16;
    InsertMenuItemW(menu, position, 1, &menu_item) != 0
}

/// The application icon from the embedded resources (resource ID 101), for
/// window titles, the taskbar and Task Manager. Falls back to the default
/// application icon when the resource is missing.
pub fn load_app_icon() -> HICON {
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    load_tray_icon(hinstance)
}

fn load_tray_icon(hinstance: HINSTANCE) -> HICON {
    let custom = unsafe {
        LoadImageW(
            hinstance,
            make_int_resource(TRAY_ICON_RESOURCE_ID),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) as HICON
    };
    if !custom.is_null() {
        tracing::info!(
            resource_id = TRAY_ICON_RESOURCE_ID,
            "loaded custom tray icon"
        );
        return custom;
    }

    tracing::warn!(
        resource_id = TRAY_ICON_RESOURCE_ID,
        "custom tray icon not found, falling back to default"
    );
    unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
}

fn make_int_resource(id: u16) -> *const u16 {
    id as usize as *const u16
}

fn fill_tip(buf: &mut [u16], text: &str) {
    if buf.is_empty() {
        return;
    }
    let mut encoded = text.encode_utf16().collect::<Vec<_>>();
    encoded.truncate(buf.len().saturating_sub(1));
    let len = encoded.len();
    buf[..len].copy_from_slice(&encoded);
    buf[len] = 0;
    for item in &mut buf[(len + 1)..] {
        *item = 0;
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_version_disappears_with_the_section_handle() {
        // The version channel lives in the global named-object namespace, so
        // this test publishes to its own section name: while aura itself runs,
        // the real section already exists and reading it by name would return
        // that instance's text instead of ours.
        let name = format!("Local\\aura-version-section-test-{}", std::process::id());
        assert_eq!(
            read_version_section(&name),
            None,
            "control: a fresh section name advertises nothing"
        );
        let section = publish_version_section(&name);
        assert!(!section.is_null(), "publishing the section failed");
        assert_eq!(
            read_version_section(&name).as_deref(),
            Some(version_text().as_str())
        );

        unsafe {
            CloseHandle(section);
        }
        assert_eq!(read_version_section(&name), None);
    }
}
