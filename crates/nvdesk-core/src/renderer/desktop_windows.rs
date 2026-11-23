use crate::config::ShaderDesktopScope;
use crate::errors::Result;
use crate::renderer::DesktopRect;
use anyhow::{bail, Context};
use std::ptr;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR,
    MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetAncestor, GetClassNameW, GetCursorPos,
    GetDesktopWindow, GetForegroundWindow, GetSystemMetrics, GetWindowRect, SendMessageTimeoutW,
    SetParent, SetWindowPos, ShowWindow, GA_PARENT, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
    SWP_NOZORDER, SW_HIDE, SW_SHOW,
};

/// `MONITORINFOF_PRIMARY`; windows-sys does not export the constant.
const MONITORINFOF_PRIMARY: u32 = 1;

pub fn attach_window_to_desktop(hwnd: HWND) -> Result<()> {
    unsafe {
        let progman = find_window("Progman", None)?;
        spawn_workerw(progman);
        let host = find_desktop_host(progman).context("failed to resolve desktop host window")?;
        if host.kind != DesktopHostKind::WorkerW {
            tracing::warn!(
                host = host.kind.as_str(),
                "WorkerW host unavailable; using fallback desktop host"
            );
        }
        set_parent_checked(hwnd, host.hwnd).with_context(|| {
            format!(
                "SetParent failed for desktop render window (host={})",
                host.kind.as_str()
            )
        })?;
    }
    Ok(())
}

pub fn show_desktop_window(hwnd: HWND, visible: bool) {
    unsafe {
        ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
    }
}

pub fn place_window_over_desktop(hwnd: HWND, scope: ShaderDesktopScope) -> Result<DesktopRect> {
    let rect = desktop_coverage_rect(scope);
    if rect.width <= 0 || rect.height <= 0 {
        bail!("desktop bounds are invalid for scope {:?}", scope);
    }

    unsafe {
        // The window is reparented into the desktop host (Program Manager /
        // WorkerW), so its origin is parent-client relative. Passing the
        // virtual-screen origin again shifted the whole surface one desktop to
        // the left (Win11 25H2 saw half of the laptop panel stay static).
        let parent = GetAncestor(hwnd, GA_PARENT);
        let (x, y) = if parent.is_null() || parent == GetDesktopWindow() {
            (rect.x, rect.y)
        } else {
            let mut origin = POINT { x: 0, y: 0 };
            ClientToScreen(parent, &mut origin);
            (rect.x - origin.x, rect.y - origin.y)
        };
        let ok = SetWindowPos(
            hwnd,
            ptr::null_mut(),
            x,
            y,
            rect.width,
            rect.height,
            SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
        );
        if ok == 0 {
            bail!("SetWindowPos failed for desktop render window");
        }
    }

    Ok(rect)
}

/// Rect the wallpaper surface actually covers. The virtual scope spans every
/// non-primary display, because Win11 25H2 composites the wallpaper window
/// above the icon layer and covering the primary would swallow the icons.
pub fn desktop_coverage_rect(scope: ShaderDesktopScope) -> DesktopRect {
    match scope {
        ShaderDesktopScope::Virtual => non_primary_bounds().unwrap_or_else(virtual_desktop_rect),
        ShaderDesktopScope::Primary => primary_desktop_rect(),
    }
}

/// True when the foreground window is a real application covering a whole
/// monitor (exclusive/borderless fullscreen game, full-screen video). The
/// wallpaper surface hides itself in that case: a composited desktop window
/// keeps DWM composing and the GPU busy, which shows up as mouse lag in games.
pub fn foreground_is_fullscreen() -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() || hwnd == GetDesktopWindow() {
            return false;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        let class = String::from_utf16_lossy(&class[..len.max(0) as usize]);
        if matches!(
            class.as_str(),
            "Progman"
                | "WorkerW"
                | "SHELLDLL_DefView"
                | "Window Class"
                | "nvdesk_engine_window"
                | "nvdesk_boxbg"
                | "nvdesk_boxtitle"
        ) {
            return false;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return false;
        }
        let mon = info.rcMonitor;
        rect.left <= mon.left + 2
            && rect.top <= mon.top + 2
            && rect.right >= mon.right - 2
            && rect.bottom >= mon.bottom - 2
    }
}

/// Bounding box of every monitor that is not the primary one. Returns `None`
/// when the machine has a single display.
fn non_primary_bounds() -> Option<DesktopRect> {
    let mut monitors: Vec<RECT> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(collect_secondary_monitor),
            &mut monitors as *mut Vec<RECT> as LPARAM,
        );
    }
    let mut iter = monitors.into_iter();
    let mut bounds = iter.next()?;
    for monitor in iter {
        bounds.left = bounds.left.min(monitor.left);
        bounds.top = bounds.top.min(monitor.top);
        bounds.right = bounds.right.max(monitor.right);
        bounds.bottom = bounds.bottom.max(monitor.bottom);
    }
    Some(DesktopRect {
        x: bounds.left,
        y: bounds.top,
        width: bounds.right - bounds.left,
        height: bounds.bottom - bounds.top,
    })
}

unsafe extern "system" fn collect_secondary_monitor(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let list = &mut *(data as *mut Vec<RECT>);
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    // The work area (not the full monitor rect) keeps the wallpaper surface
    // clear of the taskbar: DWM cannot blur the flip-model surface behind the
    // taskbar's acrylic, which showed up as a grey smear on the secondary
    // display.
    if GetMonitorInfoW(monitor, &mut info) != 0 && (info.dwFlags & MONITORINFOF_PRIMARY) == 0 {
        list.push(info.rcWork);
    }
    1
}

pub fn desktop_rect_for_scope(scope: ShaderDesktopScope) -> DesktopRect {
    match scope {
        ShaderDesktopScope::Virtual => virtual_desktop_rect(),
        ShaderDesktopScope::Primary => primary_desktop_rect(),
    }
}

pub fn virtual_desktop_rect() -> DesktopRect {
    unsafe {
        DesktopRect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

pub fn primary_desktop_rect() -> DesktopRect {
    unsafe {
        DesktopRect {
            x: 0,
            y: 0,
            width: GetSystemMetrics(SM_CXSCREEN),
            height: GetSystemMetrics(SM_CYSCREEN),
        }
    }
}

pub fn cursor_position_for_scope(scope: ShaderDesktopScope) -> Option<(f32, f32)> {
    let mut point: POINT = POINT { x: 0, y: 0 };
    let ok = unsafe { GetCursorPos(&mut point) };
    if ok == 0 {
        return None;
    }
    let rect = desktop_rect_for_scope(scope);
    Some(((point.x - rect.x) as f32, (point.y - rect.y) as f32))
}

unsafe fn spawn_workerw(progman: HWND) {
    let mut _result: usize = 0;
    let _ = SendMessageTimeoutW(progman, 0x052C, 0, 0, 0, 1000, &mut _result as *mut usize);
}

unsafe fn find_window(class_name: &str, window_name: Option<&str>) -> Result<HWND> {
    let class = wide_null(class_name);
    let name_buf = window_name.map(wide_null);
    let name_ptr = name_buf.as_ref().map(|n| n.as_ptr()).unwrap_or(ptr::null());
    let hwnd = FindWindowW(class.as_ptr(), name_ptr);
    if hwnd.is_null() {
        bail!("FindWindowW could not find class {class_name}");
    }
    Ok(hwnd)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopHostKind {
    WorkerW,
    ShellHost,
    ProgmanFallback,
}

impl DesktopHostKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::WorkerW => "workerw",
            Self::ShellHost => "shell_host",
            Self::ProgmanFallback => "progman_fallback",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DesktopHost {
    hwnd: HWND,
    kind: DesktopHostKind,
}

#[derive(Debug, Clone, Copy)]
struct EnumHostCandidates {
    workerw: HWND,
    shell_host: HWND,
}

impl Default for EnumHostCandidates {
    fn default() -> Self {
        Self {
            workerw: ptr::null_mut(),
            shell_host: ptr::null_mut(),
        }
    }
}

unsafe fn find_desktop_host(progman: HWND) -> Option<DesktopHost> {
    let mut candidates = EnumHostCandidates::default();
    let _ = EnumWindows(
        Some(enum_windows_cb),
        (&mut candidates as *mut EnumHostCandidates).cast::<core::ffi::c_void>() as LPARAM,
    );
    choose_desktop_host(candidates, progman)
}

fn choose_desktop_host(candidates: EnumHostCandidates, progman: HWND) -> Option<DesktopHost> {
    if !candidates.workerw.is_null() {
        return Some(DesktopHost {
            hwnd: candidates.workerw,
            kind: DesktopHostKind::WorkerW,
        });
    }
    if !candidates.shell_host.is_null() {
        return Some(DesktopHost {
            hwnd: candidates.shell_host,
            kind: DesktopHostKind::ShellHost,
        });
    }
    if !progman.is_null() {
        return Some(DesktopHost {
            hwnd: progman,
            kind: DesktopHostKind::ProgmanFallback,
        });
    }
    None
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let shell_class = wide_null("SHELLDLL_DefView");
    let shell = FindWindowExW(hwnd, ptr::null_mut(), shell_class.as_ptr(), ptr::null());
    if shell.is_null() {
        return 1;
    }

    let out = lparam as *mut EnumHostCandidates;
    if !out.is_null() && (*out).shell_host.is_null() {
        (*out).shell_host = hwnd;
    }

    let worker_class = wide_null("WorkerW");
    let worker = FindWindowExW(ptr::null_mut(), hwnd, worker_class.as_ptr(), ptr::null());
    if !worker.is_null() {
        if !out.is_null() {
            (*out).workerw = worker;
        }
        return 0;
    }

    1
}

unsafe fn set_parent_checked(hwnd: HWND, parent: HWND) -> Result<()> {
    SetLastError(0);
    let previous_parent = SetParent(hwnd, parent);
    if previous_parent.is_null() {
        let last_error = GetLastError();
        if last_error != 0 {
            bail!("SetParent returned null (win32={last_error})");
        }
    }
    Ok(())
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_hwnd(value: isize) -> HWND {
        value as HWND
    }

    #[test]
    fn chooses_workerw_when_available() {
        let candidates = EnumHostCandidates {
            workerw: fake_hwnd(11),
            shell_host: fake_hwnd(22),
        };
        let host = choose_desktop_host(candidates, fake_hwnd(33)).expect("host should exist");
        assert_eq!(host.kind, DesktopHostKind::WorkerW);
        assert_eq!(host.hwnd, fake_hwnd(11));
    }

    #[test]
    fn falls_back_to_shell_host_when_workerw_missing() {
        let candidates = EnumHostCandidates {
            workerw: ptr::null_mut(),
            shell_host: fake_hwnd(22),
        };
        let host = choose_desktop_host(candidates, fake_hwnd(33)).expect("host should exist");
        assert_eq!(host.kind, DesktopHostKind::ShellHost);
        assert_eq!(host.hwnd, fake_hwnd(22));
    }

    #[test]
    fn falls_back_to_progman_when_no_enum_candidates() {
        let candidates = EnumHostCandidates {
            workerw: ptr::null_mut(),
            shell_host: ptr::null_mut(),
        };
        let host = choose_desktop_host(candidates, fake_hwnd(33)).expect("host should exist");
        assert_eq!(host.kind, DesktopHostKind::ProgmanFallback);
        assert_eq!(host.hwnd, fake_hwnd(33));
    }

    #[test]
    fn returns_none_when_all_hosts_missing() {
        let candidates = EnumHostCandidates {
            workerw: ptr::null_mut(),
            shell_host: ptr::null_mut(),
        };
        let host = choose_desktop_host(candidates, ptr::null_mut());
        assert!(host.is_none());
    }

    #[test]
    fn desktop_scope_virtual_uses_virtual_rect() {
        let from_scope = desktop_rect_for_scope(ShaderDesktopScope::Virtual);
        let direct = virtual_desktop_rect();
        assert_eq!(from_scope.x, direct.x);
        assert_eq!(from_scope.y, direct.y);
        assert_eq!(from_scope.width, direct.width);
        assert_eq!(from_scope.height, direct.height);
    }

    #[test]
    fn desktop_scope_primary_uses_primary_rect() {
        let from_scope = desktop_rect_for_scope(ShaderDesktopScope::Primary);
        let direct = primary_desktop_rect();
        assert_eq!(from_scope.x, direct.x);
        assert_eq!(from_scope.y, direct.y);
        assert_eq!(from_scope.width, direct.width);
        assert_eq!(from_scope.height, direct.height);
    }
}
