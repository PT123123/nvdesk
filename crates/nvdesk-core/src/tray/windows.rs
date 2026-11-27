use crate::config::TrayDoubleClickAction;
use crate::errors::Result;
use crate::tray::{DesktopWidget, SessionStats, TrayEvent};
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
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowExW, FindWindowW, GetClassNameW, GetCursorPos,
    GetWindowLongPtrW, GetWindowThreadProcessId, WindowFromPoint, InsertMenuItemW, LoadIconW,
    LoadImageW, PeekMessageW, PostMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage,
    GWLP_USERDATA,
    HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MENUITEMINFOW, MFS_CHECKED,
    MFS_DISABLED, MFT_SEPARATOR, MFT_STRING, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_STRING,
    MIIM_SUBMENU, MSG, PM_REMOVE,
    SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_NOANIMATION, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CLOSE, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP,
    WNDCLASSW, WS_EX_NOACTIVATE,
};

const TRAY_ICON_ID: u32 = 1;
const WM_TRAYICON: u32 = WM_APP + 1;
/// Sent by a freshly launched instance to ask the running instance to exit
/// gracefully so the new build can take over the single-instance lock.
const WM_NVDESK_REQUEST_EXIT: u32 = WM_APP + 2;
const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\nvdesk-tray-single-instance";
/// Named pagefile-backed section holding the running instance's version as
/// ASCII. A new instance reads it to decide whether it may take the lock.
const INSTANCE_VERSION_SECTION_NAME: &str = "Local\\nvdesk-tray-single-instance-version";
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
const TRAY_COMMAND_ORGANIZER_REARRANGE: u32 = 1016;
/// First command id of the desktop-widget switches; the widget's index in
/// [`crate::tray::DesktopWidget::ALL`] is the offset.
const TRAY_COMMAND_WIDGET_BASE: u32 = 1020;
/// Posted by the desktop right-click poller: opens the desktop menu (not the
/// tray menu) at the click position carried in the lParam.
const WM_DESKTOP_MENU: u32 = WM_APP + 3;
/// Engine → tray: the user picked「隐藏」in a widget's own right-click menu
/// (the engine pops that menu on its input overlay). wParam = engine widget
/// kind (NvWidgetKind); the main loop disables the widget's config section
/// and reloads, so the hide survives restarts.
const WM_NVDESK_WIDGET_HIDE: u32 = WM_APP + 4;
/// The id the system-wide keep-awake hotkey is registered under.
const AMBIENT_HOTKEY_ID: i32 = 1;
/// The virtual key the hotkey uses: `L`.
const AMBIENT_HOTKEY_VK: u32 = b'L' as u32;

/// Broadcast that Explorer sends after its taskbar is (re)created. Without
/// handling it, the tray icon silently disappears whenever Explorer restarts
/// (which happens on this machine) and the user has no way to open settings.
static TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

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

/// Ask a running nvdesk instance (if any) to shut down gracefully and block until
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
        let _ = unsafe { PostMessageW(hwnd, WM_NVDESK_REQUEST_EXIT, 0, 0) };
        info!("asked the running nvdesk instance to exit");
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
/// Setting `NVDESK_ALLOW_MULTI_INSTANCE=1` skips the negotiation entirely so a
/// dev build can run beside an installed release (testing escape hatch; the
/// dev instance holds a suffixed mutex and does not disturb anyone).
pub fn claim_single_instance() -> Result<crate::tray::ClaimOutcome> {
    use crate::tray::ClaimOutcome;

    if std::env::var_os("NVDESK_ALLOW_MULTI_INSTANCE").is_some() {
        warn!("NVDESK_ALLOW_MULTI_INSTANCE set; claiming a dev-instance lock instead of negotiating");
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
            info!("another nvdesk instance holds the lock without advertising a version; requesting graceful exit");
            if !request_existing_instance_exit_and_wait()? {
                return Ok(ClaimOutcome::ReplacedTimedOut);
            }
            continue;
        };

        if crate::version::is_strictly_newer(&ours, &running) {
            info!(
                running_version = %running,
                this_version = %ours,
                "newer nvdesk instance is replacing the running one"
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
                "another nvdesk instance is already running; this one stands down"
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

    // Explorer broadcasts `TaskbarCreated` after its taskbar is (re)created.
    // Re-adding the icon there is the only way it survives an Explorer crash
    // or restart; otherwise the user is left without a tray entry point.
    let taskbar_created = unsafe { RegisterWindowMessageW(wide_null("TaskbarCreated").as_ptr()) };
    if taskbar_created != 0 {
        TASKBAR_CREATED.store(taskbar_created, std::sync::atomic::Ordering::Relaxed);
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
    // The takeover is armed for the whole tray session, not only while a
    // wallpaper is running: the desktop widgets and the layout tools belong
    // to the nvdesk desktop, whichever renderer owns the wallpaper.
    set_desktop_menu_enabled(true);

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
    set_desktop_menu_enabled(false);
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
        WM_NVDESK_REQUEST_EXIT => {
            if let Some(data) = get_window_data(hwnd) {
                let _ = data.event_tx.send(TrayEvent::Exit);
                tracing::info!("received graceful-exit request from a new nvdesk instance");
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
        WM_NVDESK_WIDGET_HIDE => {
            // One arm per desktop widget: route the engine's widget-menu hide
            // request into the same config-rewrite path the tray menu uses.
            if let Some(data) = get_window_data(hwnd) {
                let kind = wparam as i32;
                match DesktopWidget::from_engine_kind(kind) {
                    Some(widget) => {
                        let _ = data.event_tx.send(TrayEvent::WidgetHideFromDesktop(widget));
                    }
                    None => tracing::debug!(kind, "widget hide request for a kind without a config section"),
                }
            }
            return 0;
        }
        WM_DESKTOP_MENU => {
            // The desktop right-click menu: a richer menu than the tray one,
            // with the widget switches the user expects on the desktop.
            // One menu at a time: stale WM_DESKTOP_MENU messages (or a second
            // right-click while the first menu is still up) are dropped.
            if DESKTOP_MENU_OPEN.swap(true, Ordering::AcqRel) {
                return 0;
            }
            if let Some(data) = get_window_data(hwnd) {
                let x = (lparam as u32 & 0xFFFF) as i32;
                let y = ((lparam as u32 >> 16) & 0xFFFF) as i32;
                show_desktop_menu(hwnd, data, POINT { x, y });
            }
            DESKTOP_MENU_OPEN.store(false, Ordering::Release);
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
        _ if msg != 0
            && msg == TASKBAR_CREATED.load(std::sync::atomic::Ordering::Relaxed) =>
        {
            // Explorer recreated its taskbar (restart/crash): the old icon
            // registration is gone, so add it back or the user loses the only
            // entry point into the picker/settings window.
            if let Some(data) = get_window_data(hwnd) {
                let nid = create_notify_icon_data(hwnd, data.hinstance);
                let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
                tracing::info!(added, "taskbar recreated; tray icon re-added");
            }
            return 0;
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
    // A dev instance (NVDESK_ALLOW_MULTI_INSTANCE) runs beside an installed Nvdesk
    // and would otherwise be indistinguishable in the tray.
    let tip = if std::env::var_os("NVDESK_ALLOW_MULTI_INSTANCE").is_some() {
        format!(
            "nvdesk v{} (dev) · 引擎 ABI v{}",
            NVDESK_PRODUCT_VERSION,
            nvdesk_bridge::abi::NVDESK_ABI_VERSION
        )
    } else {
        format!("nvdesk v{}", crate::version::get_version().version_number())
    };
    fill_tip(&mut nid.szTip, &tip);
    nid
}

/// nvdesk product milestone, shown on the tray tooltip (the crate version
/// tracks the upstream Aura release this project was fused from).
pub const NVDESK_PRODUCT_VERSION: &str = "1.1";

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

/// True while the tray thread is inside the modal `TrackPopupMenu` of the
/// desktop menu. The poller uses this to avoid queueing a SECOND menu when
/// the user right-clicks again before closing the first one (the old code
/// only looked at the button state, so menus queued up and popped one after
/// another — "关不掉/反复弹").
static DESKTOP_MENU_OPEN: AtomicBool = AtomicBool::new(false);

pub fn set_desktop_menu_enabled(enabled: bool) {
    DESKTOP_MENU_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Diagnostics: is the desktop right-click takeover armed right now?
pub fn desktop_menu_enabled() -> bool {
    DESKTOP_MENU_ENABLED.load(Ordering::Relaxed)
}

/// True when a screen point hits the desktop itself (the shell's desktop
/// view) instead of a window or a desktop icon. A click on a desktop ICON
/// lands on SysListView32 and is left to Explorer.
fn hit_is_desktop_surface(pt: POINT) -> bool {
    let hit = unsafe { WindowFromPoint(pt) };
    if hit.is_null() {
        return false;
    }
    let mut cls = [0u16; 64];
    unsafe { GetClassNameW(hit, cls.as_mut_ptr(), 64) };
    let len = cls.iter().position(|&c| c == 0).unwrap_or(0);
    let class = String::from_utf16_lossy(&cls[..len]);
    const DESKTOP_CLASSES: [&str; 4] = [
        "Progman",
        "SHELLDLL_DefView",
        "WorkerW",
        "nvdesk_engine_window",
    ];
    DESKTOP_CLASSES.contains(&class.as_str())
}

/// Close the Explorer's own desktop menu (the popup window class #32768).
///
/// The close MUST be synchronous and verified. The old version posted
/// WM_CLOSE asynchronously and slept a fixed 140ms "beat" before opening our
/// menu; on a busy shell Explorer's TrackPopupMenu could open *after* that
/// beat and steal focus back, so the two menus alternated on screen (the
/// "next wallpaper / native menu keeps switching" symptom). Sending WM_CLOSE
/// with SendMessageTimeout waits until Explorer's modal menu loop actually
/// unwinds, and the loop below keeps closing until no #32768 window survives.
unsafe fn close_foreign_desktop_menus() -> bool {
    let class = wide_null("#32768");
    let self_pid = GetCurrentProcessId();
    let mut closed_any = false;
    // #32768 is the window class for ALL popup menus, ours included. Enumerate
    // every one of them and only close those owned by another process — closing
    // our own would tear down the menu we are about to show. WM_CLOSE is sent
    // synchronously so Explorer's modal TrackPopupMenu loop really unwinds.
    // Bounded passes + window count so a pathological shell cannot hang us.
    for _ in 0..8 {
        let mut any_foreign = false;
        let mut cursor: HWND = std::ptr::null_mut();
        loop {
            let menu = FindWindowExW(
                std::ptr::null_mut(),
                cursor,
                class.as_ptr(),
                std::ptr::null(),
            );
            if menu.is_null() {
                break;
            }
            cursor = menu;
            let mut menu_pid: u32 = 0;
            GetWindowThreadProcessId(menu, &mut menu_pid);
            if menu_pid == self_pid {
                continue;  // our own menu: never close it
            }
            any_foreign = true;
            closed_any = true;
            let mut result: usize = 0;
            SendMessageTimeoutW(
                menu,
                WM_CLOSE,
                0,
                0,
                SMTO_ABORTIFHUNG,
                200,
                &mut result as *mut usize,
            );
        }
        if !any_foreign {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    closed_any
}

/// Take over the desktop right-click menu at a screen position: close the
/// Explorer's own menu and open nvdesk's desktop menu there (the desktop
/// menu, not the tray menu: it carries the widget switches and the
/// desktop-layout tools). Returns false when the point is not the desktop.
pub fn take_over_desktop_menu_at(x: i32, y: i32) -> bool {
    let pt = POINT { x, y };
    if !hit_is_desktop_surface(pt) {
        return false;
    }
    unsafe { close_foreign_desktop_menus() };
    let Some(hwnd) = TRAY_HWND.get() else {
        return false;
    };
    let packed = ((pt.y as u32 & 0xFFFF) << 16) | (pt.x as u32 & 0xFFFF);
    unsafe { PostMessageW(*hwnd as HWND, WM_DESKTOP_MENU, 0, packed as LPARAM) };
    true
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
                // The desktop itself: the shell's desktop view, or the nvdesk
                // engine window when it owns the desktop (both topologies put
                // the click on the engine window in the classic case, on the
                // shell view in the raised case). A click on a desktop ICON
                // lands on SysListView32 and is left to Explorer.
                if !hit_is_desktop_surface(pt) {
                    continue;
                }
                // A menu from the previous click is still up: drop this click
                // instead of queueing a second WM_DESKTOP_MENU behind it.
                if DESKTOP_MENU_OPEN.load(Ordering::Acquire) {
                    while GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000 != 0 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    continue;
                }
                // Wait for the button release, then re-read the cursor: the
                // menu belongs at the RELEASE point, not where the press
                // started (old code kept the stale press coordinates).
                while GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000 != 0 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                if GetCursorPos(&mut pt) == 0 || DESKTOP_MENU_OPEN.load(Ordering::Acquire) {
                    continue;
                }
                if !hit_is_desktop_surface(pt) {
                    continue;
                }
                // Deterministic handover: wait for Explorer's menu to actually
                // appear, then close it synchronously and VERIFY it is gone.
                // A fixed sleep used to race Explorer — if its menu opened a
                // few ms late it would pop back over ours (the flicker where
                // "next wallpaper" and the native menu kept switching).
                // Bounded by 400ms so a right-click on a slow shell still gets
                // a menu instead of nothing.
                let class = wide_null("#32768");
                let self_pid = GetCurrentProcessId();
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(400);
                loop {
                    let mut cursor: HWND = std::ptr::null_mut();
                    let mut foreign_seen = false;
                    loop {
                        let menu = FindWindowExW(
                            std::ptr::null_mut(), cursor, class.as_ptr(), std::ptr::null(),
                        );
                        if menu.is_null() {
                            break;
                        }
                        cursor = menu;
                        let mut menu_pid: u32 = 0;
                        GetWindowThreadProcessId(menu, &mut menu_pid);
                        if menu_pid != self_pid {
                            foreign_seen = true;
                            break;
                        }
                    }
                    if foreign_seen {
                        close_foreign_desktop_menus();
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // Open the nvdesk desktop menu at the click position.
                take_over_desktop_menu_at(pt.x, pt.y);
                // The old "close once right after PostMessage" missed Explorer's
                // late WM_CONTEXTMENU: our menu was already up, nobody closed
                // the native one, and the two alternated on screen. Sweep for
                // a bounded window AFTER ours is posted. Only foreign-PID
                // menus are touched, so our own TrackPopupMenu stays alive.
                thread::Builder::new()
                    .name("nvdesk-desktop-menu-sweep".into())
                    .spawn(|| {
                        let until = Instant::now() + Duration::from_millis(900);
                        let mut ours_opened = false;
                        while Instant::now() < until {
                            if DESKTOP_MENU_OPEN.load(Ordering::Acquire) {
                                ours_opened = true;
                            } else if ours_opened {
                                break; // user dismissed our menu; stop sweeping
                            }
                            close_foreign_desktop_menus();
                            std::thread::sleep(Duration::from_millis(60));
                        }
                    })
                    .ok();
                // Debounce on BOTH the button and the menu: until now a fast
                // second right-click queued a menu that popped up as soon as
                // the first one closed.
                while GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000 != 0 {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
                let menu_guard = Instant::now() + Duration::from_secs(60);
                while DESKTOP_MENU_OPEN.load(Ordering::Acquire) && Instant::now() < menu_guard {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
                std::thread::sleep(std::time::Duration::from_millis(80));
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
    let lyrics_label = wide_null(if nvdesk_lyrics_enabled(&data.config_path) {
        "歌词（关闭）"
    } else {
        "歌词（开启）"
    });
    let organizer_label = wide_null(if nvdesk_organizer_enabled(&data.config_path) {
        "桌面格子（关闭）"
    } else {
        "桌面格子（开启）"
    });
    let organizer_rearrange_label = wide_null("重新整理桌面格子");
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
        TRAY_COMMAND_ORGANIZER_REARRANGE,
        organizer_rearrange_label.as_ptr(),
    ) {
        tracing::warn!("failed to add organizer re-arrange tray menu item");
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

/// The desktop right-click menu. It replaces Explorer's desktop menu while
/// the nvdesk wallpaper owns the desktop: wallpaper actions, one switch per
/// desktop widget and the desktop-layout tools.
unsafe fn show_desktop_menu(hwnd: HWND, data: &mut WindowData, anchor: POINT) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        tracing::warn!("CreatePopupMenu failed for the desktop menu");
        return;
    }

    let next_label = wide_null("下一张壁纸");
    let settings_label = wide_null("打开设置");
    let widgets_label = wide_null("桌面组件");
    let organizer_label = wide_null(if organizer_enabled(&data.config_path) {
        "桌面格子（关闭）"
    } else {
        "桌面格子（开启）"
    });
    let organizer_rearrange_label = wide_null("重新整理桌面格子");
    let tidy_icons_label = wide_null("图标整理");
    let restore_icons_label = wide_null("恢复图标位置");
    let exit_label = wide_null("退出 nvdesk");

    let mut position: u32 = 0;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_NEXT, next_label.as_ptr()) {
        tracing::warn!("failed to add Next item to the desktop menu");
    }
    position += 1;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_SETTINGS, settings_label.as_ptr()) {
        tracing::warn!("failed to add Settings item to the desktop menu");
    }
    position += 1;
    if !insert_separator_menu_item(menu, position) {
        tracing::warn!("failed to add separator to the desktop menu");
    }
    position += 1;

    // One switch per desktop widget; the checkmark is the configured state.
    let submenu = CreatePopupMenu();
    if submenu.is_null() {
        tracing::warn!("CreatePopupMenu failed for the widget submenu");
    } else {
        let states = desktop_widget_states(&data.config_path);
        for (index, widget) in DesktopWidget::ALL.iter().enumerate() {
            let enabled = states
                .iter()
                .find(|(candidate, _)| candidate == widget)
                .map(|(_, enabled)| *enabled)
                .unwrap_or(false);
            let label = wide_null(widget.label());
            if !insert_check_menu_item(
                submenu,
                index as u32,
                TRAY_COMMAND_WIDGET_BASE + index as u32,
                label.as_ptr(),
                enabled,
            ) {
                tracing::warn!(widget = widget.label(), "failed to add widget item");
            }
        }
        if !insert_submenu_item(menu, position, widgets_label.as_ptr(), submenu) {
            tracing::warn!("failed to add the widget submenu");
            DestroyMenu(submenu);
        }
    }
    position += 1;

    if !insert_separator_menu_item(menu, position) {
        tracing::warn!("failed to add separator to the desktop menu");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_ORGANIZER,
        organizer_label.as_ptr(),
    ) {
        tracing::warn!("failed to add organizer item to the desktop menu");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_ORGANIZER_REARRANGE,
        organizer_rearrange_label.as_ptr(),
    ) {
        tracing::warn!("failed to add organizer re-arrange item to the desktop menu");
    }
    position += 1;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_TIDY_ICONS, tidy_icons_label.as_ptr())
    {
        tracing::warn!("failed to add tidy-icons item to the desktop menu");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_RESTORE_ICONS,
        restore_icons_label.as_ptr(),
    ) {
        tracing::warn!("failed to add restore-icons item to the desktop menu");
    }
    position += 1;
    if !insert_separator_menu_item(menu, position) {
        tracing::warn!("failed to add separator to the desktop menu");
    }
    position += 1;
    if !insert_command_menu_item(menu, position, TRAY_COMMAND_EXIT, exit_label.as_ptr()) {
        tracing::warn!("failed to add Exit item to the desktop menu");
    }

    SetForegroundWindow(hwnd);
    let selected_command = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NOANIMATION,
        anchor.x,
        anchor.y,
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

/// The configured on/off state of every desktop widget.
///
/// The menu draws a checkmark per widget, so it needs the real parse: a
/// hand-rolled scan for one key drifts from what the daemon applied.
fn desktop_widget_states(config_path: &Path) -> Vec<(DesktopWidget, bool)> {
    let Ok(loaded) = crate::config::load_from_path_with_warnings(config_path) else {
        tracing::warn!(
            path = %config_path.display(),
            "desktop menu: config unreadable; every widget is shown as off"
        );
        return DesktopWidget::ALL.iter().map(|widget| (*widget, false)).collect();
    };
    let config = loaded.config;
    vec![
        (DesktopWidget::Clock, config.clock.enabled),
        (DesktopWidget::Lyrics, config.lyrics.enabled),
        (DesktopWidget::Weather, config.weather.enabled),
        (DesktopWidget::Note, config.note.enabled),
        (DesktopWidget::Sysmon, config.sysmon.enabled),
        (DesktopWidget::Calendar, config.calendar.enabled),
        (DesktopWidget::Network, config.network.enabled),
        (DesktopWidget::Disk, config.disk.enabled),
        (DesktopWidget::Uptime, config.uptime.enabled),
        (DesktopWidget::Countdown, config.countdown.enabled),
        (DesktopWidget::Battery, config.battery.enabled),
        (DesktopWidget::Stocks, config.stocks.enabled),
        (DesktopWidget::Proctop, config.proctop.enabled),
    ]
}

/// `organizer.enabled` as the config file has it.
fn organizer_enabled(config_path: &Path) -> bool {
    crate::config::load_from_path_with_warnings(config_path)
        .map(|loaded| loaded.config.organizer.enabled)
        .unwrap_or(false)
}

unsafe fn handle_tray_command(_hwnd: HWND, data: &mut WindowData, command_id: u32) {    match command_id {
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
        TRAY_COMMAND_ORGANIZER_REARRANGE => {
            let _ = data.event_tx.send(TrayEvent::ReorganizeOrganizer);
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
        id if id >= TRAY_COMMAND_WIDGET_BASE
            && id < TRAY_COMMAND_WIDGET_BASE + DesktopWidget::ALL.len() as u32 =>
        {
            let index = (id - TRAY_COMMAND_WIDGET_BASE) as usize;
            if let Some(widget) = DesktopWidget::ALL.get(index) {
                let _ = data.event_tx.send(TrayEvent::ToggleWidget(*widget));
            }
        }
        _ => {}
    }
}

/// Reads `lyrics.enabled` from the config with the real parser: the tray
/// needs one scalar for the menu label, and a hand-rolled scan drifts from
/// what the daemon actually applied.
fn nvdesk_lyrics_enabled(config_path: &Path) -> bool {
    crate::config::load_from_path_with_warnings(config_path)
        .map(|loaded| loaded.config.lyrics.enabled)
        .unwrap_or(false)
}

/// Reads `organizer.enabled` the same way [`nvdesk_lyrics_enabled`] does.
fn nvdesk_organizer_enabled(config_path: &Path) -> bool {
    organizer_enabled(config_path)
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
        bail!("ShellExecuteW failed to open the nvdesk settings file");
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

/// A switch with a checkmark when the feature is on.
unsafe fn insert_check_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
    command_id: u32,
    label: *const u16,
    checked: bool,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_ID | MIIM_STRING | MIIM_FTYPE | MIIM_STATE;
    menu_item.fType = MFT_STRING;
    menu_item.fState = if checked { MFS_CHECKED } else { 0 };
    menu_item.wID = command_id;
    menu_item.dwTypeData = label as *mut u16;
    InsertMenuItemW(menu, position, 1, &menu_item) != 0
}

/// A submenu (the popup owns its items; the parent owns the entry).
unsafe fn insert_submenu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
    label: *const u16,
    submenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_SUBMENU | MIIM_STRING;
    menu_item.dwTypeData = label as *mut u16;
    menu_item.hSubMenu = submenu;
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
        // this test publishes to its own section name: while nvdesk itself runs,
        // the real section already exists and reading it by name would return
        // that instance's text instead of ours.
        let name = format!("Local\\nvdesk-version-section-test-{}", std::process::id());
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
