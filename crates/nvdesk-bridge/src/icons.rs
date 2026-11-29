//! Desktop-icon visibility: `WM_COMMAND 0x7402` to SHELLDLL_DefView (the
//! "View → Show desktop icons" toggle) with the SysListView32/FolderView
//! fallback the report recommends (iconHider/IconSwitch approach).

#![cfg(windows)]

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::ffi::c_void;
use tracing::warn;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HWND, LPARAM, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetClientRect, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindowVisible, PostMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOW,
};

const WM_COMMAND: u32 = 0x0111;
const ID_TOGGLE_DESKTOP_ICONS: usize = 0x7402;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The top-level window owning SHELLDLL_DefView (Progman, or a WorkerW on
/// some builds). Does NOT send 0x052C — pure read.
fn shell_host() -> Option<HWND> {
    unsafe {
        let progman_class = wide("Progman");
        let progman = FindWindowW(progman_class.as_ptr(), std::ptr::null());
        if !progman.is_null() {
            let def_class = wide("SHELLDLL_DefView");
            let def = FindWindowExW(progman, std::ptr::null_mut(), def_class.as_ptr(), std::ptr::null());
            if !def.is_null() {
                return Some(progman);
            }
        }
        // Fallback: scan top-level windows for one that owns DefView.
        struct Ctx {
            found: HWND,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            let ctx = &mut *(lparam as *mut Ctx);
            let def_class = wide("SHELLDLL_DefView");
            if !FindWindowExW(hwnd, std::ptr::null_mut(), def_class.as_ptr(), std::ptr::null())
                .is_null()
            {
                ctx.found = hwnd;
                return 0;
            }
            1
        }
        let mut ctx = Ctx {
            found: std::ptr::null_mut(),
        };
        windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows(
            Some(cb),
            &mut ctx as *mut Ctx as LPARAM,
        );
        (!ctx.found.is_null()).then_some(ctx.found)
    }
}

/// The icons list view: `host → SHELLDLL_DefView → SysListView32("FolderView")`.
fn icon_list() -> Option<HWND> {
    let host = shell_host()?;
    list_in_host(host)
}

fn list_in_host(host: HWND) -> Option<HWND> {
    unsafe {
        let def_class = wide("SHELLDLL_DefView");
        let def = FindWindowExW(host, std::ptr::null_mut(), def_class.as_ptr(), std::ptr::null());
        if def.is_null() {
            return None;
        }
        let list_class = wide("SysListView32");
        let list_name = wide("FolderView");
        let list = FindWindowExW(def, std::ptr::null_mut(), list_class.as_ptr(), list_name.as_ptr());
        (!list.is_null()).then_some(list)
    }
}

/// One desktop icon host (the rework's unit of arrangement): a top-level
/// window (Progman, or a per-monitor WorkerW) owning a
/// `SHELLDLL_DefView → SysListView32("FolderView")`, bound to its monitor.
#[derive(Debug, Clone)]
pub struct DesktopHost {
    pub host: HWND,
    pub list: HWND,
    /// EnumDisplayMonitors order (1-based), matching the daemon's monitor
    /// indexing convention (0 = primary).
    pub monitor: u32,
    pub dpi: u32,
    pub rect: (i32, i32, i32, i32),
}

/// Enumerate every desktop icon host on the machine. Windows keeps one
/// icon list view per monitor (each with its own lattice flow), so the
/// organizer can arrange every screen independently. Hosts whose monitor
/// cannot be determined are dropped; an empty result means "no shell".
pub fn desktop_hosts() -> Vec<DesktopHost> {
    use windows_sys::Win32::Foundation::LPARAM;
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, MONITORINFO,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

    unsafe {
        // Monitors in OS enumeration order.
        let mut monitors: Vec<(windows_sys::Win32::Graphics::Gdi::HMONITOR, (i32, i32, i32, i32))> =
            Vec::new();
        unsafe extern "system" fn mon_cb(
            hmon: windows_sys::Win32::Graphics::Gdi::HMONITOR,
            _hdc: windows_sys::Win32::Graphics::Gdi::HDC,
            _rc: *mut windows_sys::Win32::Foundation::RECT,
            lp: LPARAM,
        ) -> i32 {
            let out = &mut *(lp as *mut Vec<(windows_sys::Win32::Graphics::Gdi::HMONITOR, (i32, i32, i32, i32))>);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                out.push((
                    hmon,
                    (mi.rcMonitor.left, mi.rcMonitor.top, mi.rcMonitor.right, mi.rcMonitor.bottom),
                ));
            }
            1
        }
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(mon_cb),
            &mut monitors as *mut _ as LPARAM,
        );

        // Candidate hosts: Progman first, then every top-level WorkerW.
        let mut candidates: Vec<HWND> = Vec::new();
        let progman_class = wide("Progman");
        let progman = FindWindowW(progman_class.as_ptr(), std::ptr::null());
        if !progman.is_null() {
            candidates.push(progman);
        }
        struct Ctx {
            found: Vec<HWND>,
        }
        unsafe extern "system" fn host_cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            let ctx = &mut *(lparam as *mut Ctx);
            let mut cls = [0u16; 64];
            let n = windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(
                hwnd,
                cls.as_mut_ptr(),
                64,
            ) as usize;
            let want: Vec<u16> = "WorkerW".encode_utf16().collect();
            if n == want.len() && cls[..n] == want[..] {
                ctx.found.push(hwnd);
            }
            1
        }
        let mut ctx = Ctx { found: Vec::new() };
        windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows(
            Some(host_cb),
            &mut ctx as *mut Ctx as LPARAM,
        );
        candidates.extend(ctx.found);

        let mut out: Vec<DesktopHost> = Vec::new();
        for host in candidates {
            let Some(list) = list_in_host(host) else {
                continue;
            };
            // Which monitor? The list view's own rect centre.
            let mut rc: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
            if GetWindowRect(list, &mut rc) == 0 {
                continue;
            }
            let cx = (rc.left + rc.right) / 2;
            let cy = (rc.top + rc.bottom) / 2;
            let mut matched: Option<(usize, (i32, i32, i32, i32))> = None;
            for (i, (_hmon, rect)) in monitors.iter().enumerate() {
                if cx >= rect.0 && cx < rect.2 && cy >= rect.1 && cy < rect.3 {
                    matched = Some((i, *rect));
                    break;
                }
            }
            // A list view can be sized to the whole virtual desktop (spanning
            // monitors): fall back to the host rect centre, then to primary.
            let (index, rect) = match matched {
                Some(m) => m,
                None => {
                    let mut hr: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
                    GetWindowRect(host, &mut hr);
                    let (hx, hy) = ((hr.left + hr.right) / 2, (hr.top + hr.bottom) / 2);
                    monitors
                        .iter()
                        .enumerate()
                        .find(|(_, r)| hx >= r.1 .0 && hx < r.1 .2 && hy >= r.1 .1 && hy < r.1 .3)
                        .map(|(i, r)| (i, r.1))
                        .unwrap_or((0, monitors.first().map(|m| m.1).unwrap_or((0, 0, 0, 0))))
                }
            };
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            let dpi = if GetDpiForMonitor(
                monitors[index].0 as *mut std::ffi::c_void,
                MDT_EFFECTIVE_DPI,
                &mut dpi_x,
                &mut dpi_y,
            ) == 0
            {
                dpi_x
            } else {
                96
            };
            out.push(DesktopHost {
                host,
                list,
                monitor: (index + 1) as u32,
                dpi,
                rect,
            });
        }
        out.sort_by_key(|h| h.monitor);
        out
    }
}

/// Whether Explorer's desktop shell (Progman/DefView host) is alive. When the
/// shell process is gone the desktop renders black and every icon/window
/// operation fails — callers should skip work instead of spawning panels.
pub fn shell_available() -> bool {
    shell_host().is_some()
}

/// HWND of the window hosting SHELLDLL_DefView (0 when the shell is gone).
/// Callers compare it across ticks to detect an Explorer restart, which
/// re-flows the whole icon layout.
pub fn shell_host_window() -> isize {
    shell_host().map(|hwnd| hwnd as isize).unwrap_or(0)
}

/// HWND of SHELLDLL_DefView, the desktop icon view inside the shell host.
/// Widget-ish windows are stacked directly below it so they behave like part
/// of the desktop (Win+D keeps them) while the icons stay legible on top.
pub fn desktop_view_window() -> isize {
    let Some(host) = shell_host() else {
        return 0;
    };
    unsafe {
        let def_class = wide("SHELLDLL_DefView");
        FindWindowExW(host, std::ptr::null_mut(), def_class.as_ptr(), std::ptr::null()) as isize
    }
}

/// Resurrect a missing Explorer shell (desktop + taskbar). Windows normally
/// restarts explorer after a crash, but 25H2 can be left with only a
/// folder-host `explorer.exe /factory,...` process while Progman and
/// Shell_TrayWnd are gone — the whole screen stays black until a new
/// explorer.exe is launched (verified on this machine). A plain launch only
/// opens a folder window while those zombie processes exist, so the second
/// attempt clears them first.
pub fn ensure_shell_running(timeout: std::time::Duration) -> bool {
    if shell_available() {
        return true;
    }
    let half = timeout / 2;
    if launch_shell(half) {
        return true;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/IM", "explorer.exe"])
        .output();
    launch_shell(timeout.saturating_sub(half))
}

fn launch_shell(timeout: std::time::Duration) -> bool {
    let _ = std::process::Command::new("explorer.exe").spawn();
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if shell_available() {
            return true;
        }
    }
    false
}

/// Current desktop-icon visibility; `true` when icons are shown (or unknown).
pub fn icons_visible() -> bool {
    match icon_list() {
        Some(list) => unsafe { IsWindowVisible(list) != 0 },
        None => true,
    }
}

/// Set icon visibility to an absolute state (only toggles when needed).
pub fn set_icons_visible(visible: bool) -> Result<()> {
    let host = shell_host().context("no shell host (SHELLDLL_DefView) found")?;
    let current = icons_visible();
    if current == visible {
        return Ok(());
    }
    let mut result: usize = 0;
    unsafe {
        let ok = SendMessageTimeoutW(
            host,
            WM_COMMAND,
            ID_TOGGLE_DESKTOP_ICONS as WPARAM,
            0,
            SMTO_ABORTIFHUNG,
            1000,
            &mut result,
        );
        if ok == 0 {
            anyhow::bail!("SendMessageTimeoutW(0x7402) timed out");
        }
    }
    Ok(())
}

/// Fallback for builds where 0x7402 is a no-op: show/hide the list view itself.
pub fn set_icons_visible_hardway(visible: bool) -> Result<()> {
    let list = icon_list().context("no desktop icon list view found")?;
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
            list,
            if visible { SW_SHOW } else { SW_HIDE },
        );
    }
    Ok(())
}

/// Toggle; returns the resulting visibility.
pub fn toggle_icons() -> Result<bool> {
    let target = !icons_visible();
    set_icons_visible(target)?;
    if icons_visible() != target {
        set_icons_visible_hardway(target)?;
    }
    Ok(icons_visible())
}

// --- grid tidy (v0.5 subset: snap-to-grid + restore, no drag orchestration) --

const LVM_FIRST: u32 = 0x1000;
const LVM_GETITEMCOUNT: u32 = LVM_FIRST + 4;
const LVM_SETITEMPOSITION: u32 = LVM_FIRST + 15;
const LVM_GETITEMPOSITION: u32 = LVM_FIRST + 16;
const LVM_SETITEMPOSITION32: u32 = LVM_FIRST + 49;
const LVM_GETITEMSPACING: u32 = LVM_FIRST + 51;
/// LVM_GETITEMTEXTW — reads one item's label through a remote LVITEMW whose
/// pszText points at a remote UTF-16 buffer.
const LVM_GETITEMTEXTW: u32 = LVM_FIRST + 115;
const LVIF_TEXT: u32 = 0x0001;
/// LVS_AUTOARRANGE — Explorer re-snaps every position itself, so manual
/// placement is a silent no-op and tidying is unnecessary.
const LVS_AUTOARRANGE: i32 = 0x0100;
const GWL_STYLE: i32 = -16;
const SMTO_ABORTIFHUNG_TIMEOUT_MS: u32 = 1000;

/// Cross-process LVITEMW (x64, 88 bytes — layout asserted below).
#[repr(C)]
struct LVITEMW {
    mask: u32,
    i_item: i32,
    i_sub_item: i32,
    state: u32,
    state_mask: u32,
    psz_text: *mut u16,
    cch_text_max: i32,
    i_image: i32,
    l_param: isize,
    i_indent: i32,
    i_group_id: i32,
    c_columns: u32,
    pu_columns: *mut i32,
    pi_col_fmt: *mut i32,
    i_group: *mut i32,
}
const _: () = assert!(size_of::<LVITEMW>() == 88);

/// One saved icon position (list-view index + position at snapshot time).
/// `label` is empty for snapshots written by older builds — restore then
/// falls back to matching by index.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IconPosition {
    index: i32,
    x: i32,
    y: i32,
    label: String,
}

/// What a tidy pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TidyReport {
    /// Icons seen in the desktop list view.
    pub total: usize,
    /// Icons whose snapped position differs from where they were.
    pub moved: usize,
    /// Grid dimensions used (columns, rows).
    pub grid: (usize, usize),
}

fn list_message(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    let mut result: usize = 0;
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            SMTO_ABORTIFHUNG_TIMEOUT_MS,
            &mut result,
        );
    }
    result as isize
}

/// `true` when the message was actually delivered (not timed out / aborted).
fn list_message_delivered(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> bool {
    let mut result: usize = 0;
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            SMTO_ABORTIFHUNG_TIMEOUT_MS,
            &mut result,
        ) != 0
    }
}

/// [`list_message`] for reads whose remote buffer would otherwise hold STALE
/// data: a timed-out LVM_GETITEMPOSITION / LVM_GETITEMTEXTW never rewrites
/// the shared buffer, so the next ReadProcessMemory returns the PREVIOUS
/// icon's coordinates (or `(0,0)`) and the snapshot pairs icon N's position
/// with icon N-1's label. Bail instead of guessing.
fn list_message_strict(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<isize> {
    let mut result: usize = 0;
    let delivered = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            SMTO_ABORTIFHUNG_TIMEOUT_MS,
            &mut result,
        )
    };
    if delivered == 0 {
        anyhow::bail!("list message timed out (msg={msg})");
    }
    Ok(result as isize)
}

/// The explorer process that owns `hwnd`, opened for cross-process ListView
/// reads (LVM_GETITEMPOSITION writes the POINT through a remote buffer;
/// LVM_GETITEMTEXTW writes through a remote LVITEMW + UTF-16 text buffer).
struct RemoteProcess {
    /// The list view the messages go to — needed by Drop to drain Explorer's
    /// posted-message queue BEFORE freeing the remote bulk buffer.
    list: HWND,
    process: HANDLE,
    buffer: *mut c_void,
    /// remote staging: [0..88) = LVITEMW, [128..) = label text buffer
    text_buf: *mut c_void,
    /// Bulk POINT array for the live drag follower's posted batches (grown
    /// on demand; one slot per icon so concurrent posted messages never
    /// share a cell).
    bulk: *mut c_void,
    bulk_cap: usize,
}

const TEXT_BUF_SIZE: usize = 2048;
const TEXT_AREA_OFFSET: usize = 128;
const TEXT_MAX_CHARS: i32 = ((TEXT_BUF_SIZE - TEXT_AREA_OFFSET) / 2 - 1) as i32;

impl RemoteProcess {
    fn for_window(hwnd: HWND) -> Result<Self> {
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 {
                anyhow::bail!("no pid for the icon list view");
            }
            let process = OpenProcess(
                PROCESS_QUERY_INFORMATION | PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE,
                0,
                pid,
            );
            if process.is_null() {
                anyhow::bail!("OpenProcess(explorer) failed win32={}", GetLastError());
            }
            let buffer = VirtualAllocEx(
                process,
                std::ptr::null(),
                8,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            );
            if buffer.is_null() {
                CloseHandle(process);
                anyhow::bail!("VirtualAllocEx failed");
            }
            let text_buf = VirtualAllocEx(
                process,
                std::ptr::null(),
                TEXT_BUF_SIZE,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            );
            if text_buf.is_null() {
                VirtualFreeEx(process, buffer, 0, MEM_RELEASE);
                CloseHandle(process);
                anyhow::bail!("VirtualAllocEx(text) failed");
            }
            Ok(Self { list: hwnd, process, buffer, text_buf, bulk: std::ptr::null_mut(), bulk_cap: 0 })
        }
    }

    /// One icon's label (Explorer shows files without extension by default).
    fn get_item_text(&self, list: HWND, index: i32) -> Result<String> {
        unsafe {
            let item = LVITEMW {
                mask: LVIF_TEXT,
                i_item: index,
                i_sub_item: 0,
                state: 0,
                state_mask: 0,
                psz_text: self.text_buf.add(TEXT_AREA_OFFSET) as *mut u16,
                cch_text_max: TEXT_MAX_CHARS,
                i_image: 0,
                l_param: 0,
                i_indent: 0,
                i_group_id: 0,
                c_columns: 0,
                pu_columns: std::ptr::null_mut(),
                pi_col_fmt: std::ptr::null_mut(),
                i_group: std::ptr::null_mut(),
            };
            if WriteProcessMemory(
                self.process,
                self.text_buf,
                (&item as *const LVITEMW) as *const c_void,
                size_of::<LVITEMW>(),
                std::ptr::null_mut(),
            ) == 0
            {
                anyhow::bail!("WriteProcessMemory(LVITEMW) failed win32={}", GetLastError());
            }
            list_message_strict(list, LVM_GETITEMTEXTW, index as usize, self.text_buf as isize)?;
            let mut raw = vec![0u8; TEXT_BUF_SIZE - TEXT_AREA_OFFSET];
            if ReadProcessMemory(
                self.process,
                self.text_buf.add(TEXT_AREA_OFFSET),
                raw.as_mut_ptr() as *mut c_void,
                raw.len(),
                std::ptr::null_mut(),
            ) == 0
            {
                anyhow::bail!("ReadProcessMemory(text) failed");
            }
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            Ok(String::from_utf16_lossy(&units))
        }
    }

    /// Send the message and read back the 8-byte struct the remote side wrote
    /// through the shared buffer. Strict delivery: on a timeout the buffer
    /// keeps the previous icon's coordinates.
    fn get_position(&self, list: HWND, index: i32) -> Result<(i32, i32)> {
        unsafe {
            let delivered = list_message_strict(
                list,
                LVM_GETITEMPOSITION,
                index as usize,
                self.buffer as isize,
            )?;
            if delivered == 0 {
                anyhow::bail!("LVM_GETITEMPOSITION returned FALSE for icon {index}");
            }
            let mut raw = [0u8; 8];
            if ReadProcessMemory(
                self.process,
                self.buffer,
                raw.as_mut_ptr() as *mut c_void,
                8,
                std::ptr::null_mut(),
            ) == 0
            {
                anyhow::bail!("ReadProcessMemory failed");
            }
            let x = i32::from_le_bytes(raw[0..4].try_into()?);
            let y = i32::from_le_bytes(raw[4..8].try_into()?);
            Ok((x, y))
        }
    }

    /// Move one icon. Returns the position read back afterwards; `changed`
    /// tells whether the move took at all. Explorer may snap coordinates onto
    /// its own grid origin, so the caller compares against the read-back, not
    /// against the request.
    fn set_position(&self, list: HWND, index: i32, x: i32, y: i32) -> Result<((i32, i32), bool)> {
        let before = self.get_position(list, index)?;
        if before == (x, y) {
            return Ok((before, false));
        }
        let packed = (((y as u32) & 0xFFFF) << 16 | (x as u32) & 0xFFFF) as isize;
        list_message_delivered(list, LVM_SETITEMPOSITION, index as usize, packed);
        std::thread::sleep(std::time::Duration::from_millis(60));
        let after = self.get_position(list, index)?;
        if after != before {
            return Ok((after, true));
        }
        unsafe {
            let point = [x, y];
            if WriteProcessMemory(
                self.process,
                self.buffer,
                point.as_ptr() as *const c_void,
                8,
                std::ptr::null_mut(),
            ) == 0
            {
                anyhow::bail!("WriteProcessMemory failed win32={}", GetLastError());
            }
        }
        list_message_delivered(list, LVM_SETITEMPOSITION32, index as usize, self.buffer as isize);
        std::thread::sleep(std::time::Duration::from_millis(60));
        let after = self.get_position(list, index)?;
        if after != before {
            return Ok((after, true));
        }
        // Explorer snapped it back where it was — treat as settled, not fatal.
        Ok((before, false))
    }
}

impl Drop for RemoteProcess {
    fn drop(&mut self) {
        unsafe {
            if !self.buffer.is_null() {
                VirtualFreeEx(self.process, self.buffer, 0, MEM_RELEASE);
            }
            if !self.text_buf.is_null() {
                VirtualFreeEx(self.process, self.text_buf, 0, MEM_RELEASE);
            }
            if !self.bulk.is_null() {
                // Posted LVM_SETITEMPOSITION32 messages carry POINTERS into
                // this buffer as their lparam. Freeing while Explorer still
                // has one queued makes explorer.exe read freed remote memory.
                // Send a synchronous message as a drain barrier: it only
                // returns once Explorer's thread pumped its queue. If even
                // that times out the shell is hung — LEAK the buffer (a few
                // pages in a dying process) instead of risking a crash.
                let mut result: usize = 0;
                let drained = SendMessageTimeoutW(
                    self.list,
                    LVM_GETITEMCOUNT,
                    0,
                    0,
                    SMTO_ABORTIFHUNG,
                    2_000,
                    &mut result,
                );
                if drained != 0 {
                    // The barrier is best-effort: give any stragglers one
                    // scheduling tick, then free.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    VirtualFreeEx(self.process, self.bulk, 0, MEM_RELEASE);
                } else {
                    warn!("leaking the remote bulk buffer: Explorer's message queue did not drain");
                }
            }
            if !self.process.is_null() {
                CloseHandle(self.process);
            }
        }
    }
}

/// `%LOCALAPPDATA%\nvdesk` — the state directory for icons/organizer
/// journals. Falls back to `%USERPROFILE%\AppData\Local\nvdesk` and finally
/// the temp dir; NEVER the current working directory (a daemon started from
/// an arbitrary shell would otherwise scatter its state files there —
/// lyrics.rs already fixed the same class of bug).
pub(crate) fn state_dir() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var("USERPROFILE").ok().and_then(|profile| {
                if profile.is_empty() {
                    None
                } else {
                    Some(std::path::PathBuf::from(profile)
                        .join("AppData")
                        .join("Local"))
                }
            })
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("nvdesk")
}

/// Snapshot file: one `index x y` line per icon, written before a tidy so
/// `restore_icons` can put everything back.
fn snapshot_path() -> std::path::PathBuf {
    let dir = state_dir();
    let _ = std::fs::create_dir_all(&dir);
    dir.join("icon-positions.txt")
}

fn save_snapshot(positions: &[IconPosition]) -> Result<()> {
    let mut body = String::new();
    for p in positions {
        // 4th column = label (may contain spaces); restore matches by label
        // first so an index shift between snapshot and restore cannot move
        // the wrong icons. Older snapshots without the column still load.
        body.push_str(&format!("{} {} {} {}\n", p.index, p.x, p.y, p.label));
    }
    let path = snapshot_path();
    // Keep one generation of the previous layout: a tidy overwrites the
    // snapshot, and the previous file is the only way back if the tidy is
    // regretted (restore always targets the newest snapshot).
    if path.exists() {
        let mut backup = path.clone();
        backup.set_file_name("icon-positions.prev.txt");
        let _ = std::fs::copy(&path, &backup);
    }
    std::fs::write(&path, body).context("writing icon position snapshot")
}

/// Pure parser for the snapshot body: `index x y [label...]` per line. The
/// label is optional (snapshots written by older builds) and may contain
/// spaces; malformed lines are skipped.
fn parse_snapshot(raw: &str) -> Vec<IconPosition> {
    let mut positions = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(index), Some(x), Some(y)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        // Optional 4th column: the label (may contain spaces → rest of line).
        let label = parts.next().map(|_| line.splitn(4, ' ').nth(3).unwrap_or("")).unwrap_or("");
        if let (Ok(index), Ok(x), Ok(y)) = (index.parse(), x.parse(), y.parse()) {
            positions.push(IconPosition { index, x, y, label: label.to_string() });
        }
    }
    positions
}

fn load_snapshot() -> Result<Vec<IconPosition>> {
    let raw = std::fs::read_to_string(snapshot_path()).context("no icon position snapshot")?;
    let positions = parse_snapshot(&raw);
    if positions.is_empty() {
        anyhow::bail!("snapshot is empty");
    }
    Ok(positions)
}

/// The grid slot order, persisted across tidy passes: Explorer snaps moves
/// onto its own label-aware grid, so re-sorting from snapped positions on a
/// second pass would reshuffle the slots forever. One icon index per line,
/// line k = slot k.
fn order_path() -> std::path::PathBuf {
    let mut path = snapshot_path();
    path.set_file_name("icon-order.txt");
    path
}

fn load_order(count: usize) -> Option<Vec<i32>> {
    let raw = std::fs::read_to_string(order_path()).ok()?;
    let indices: Vec<i32> = raw
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    let unique = indices.len() == count
        && {
            let mut seen = indices.clone();
            seen.sort_unstable();
            seen.dedup();
            seen.len() == count
        }
        && indices.iter().all(|i| (0..count as i32).contains(i));
    unique.then_some(indices)
}

fn save_order(indices: &[i32]) -> Result<()> {
    let mut body = String::new();
    for index in indices {
        body.push_str(&format!("{index}\n"));
    }
    std::fs::write(order_path(), body).context("writing icon order journal")
}

/// Raw look at the first `n` icon positions (probe/diagnostics only).
pub fn peek_positions(n: usize) -> Result<Vec<(i32, i32)>> {
    let list = icon_list().context("no desktop icon list view found")?;
    let remote = RemoteProcess::for_window(list)?;
    let mut out = Vec::new();
    for i in 0..n as i32 {
        out.push(remote.get_position(list, i)?);
    }
    Ok(out)
}

/// The desktop list view's window style bits (probe/diagnostics only).
/// `style & 0x100` is LVS_AUTOARRANGE — when set, Explorer owns the grid and
/// every manual placement is re-flowed (the organizer bails in that case).
pub fn peek_style() -> Result<i32> {
    let list = icon_list().context("no desktop icon list view found")?;
    Ok(unsafe { GetWindowLongPtrW(list, GWL_STYLE) } as i32)
}

/// Every spacing candidate the grid planner will consider (raw API values +
/// halves) — diagnostics for "why did it pick this cell".
pub fn peek_spacing_candidates() -> Result<Vec<(i32, i32)>> {
    spacing_candidates()
}

/// Icon spacing (cx, cy) and the list-view client rect — diagnostics.
pub fn peek_metrics() -> Result<(i32, i32, i32, i32)> {
    let list = icon_list().context("no desktop icon list view found")?;
    let spacing = list_message(list, LVM_GETITEMSPACING, 0, 0);
    let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        GetClientRect(list, &mut client);
    }
    Ok((
        (spacing & 0xFFFF) as i32,
        ((spacing >> 16) & 0xFFFF) as i32,
        client.right,
        client.bottom,
    ))
}

/// Try LVM_ARRANGE(LVA_SNAPTOGRID) and report a few positions before/after.
/// Probe/diagnostics only.
pub fn diagnose_arrange() -> Result<String> {
    const LVM_ARRANGE: u32 = LVM_FIRST + 22;
    const LVA_SNAPTOGRID: isize = 5;
    let list = icon_list().context("no desktop icon list view found")?;
    let remote = RemoteProcess::for_window(list)?;
    let before: Vec<(i32, i32)> = (0..5)
        .map(|i| remote.get_position(list, i))
        .collect::<Result<_>>()?;
    let delivered = list_message_delivered(list, LVM_ARRANGE, 0, LVA_SNAPTOGRID);
    std::thread::sleep(std::time::Duration::from_millis(600));
    let after: Vec<(i32, i32)> = (0..5)
        .map(|i| remote.get_position(list, i))
        .collect::<Result<_>>()?;
    Ok(format!("delivered={delivered} before={before:?} after={after:?}"))
}

/// Derive the desktop's own grid origin: the modal residue of every icon
/// position modulo the cell size. Icons on an "align to grid" desktop sit on
/// a lattice whose origin is NOT (0,0), and Explorer accepts exact lattice
/// targets while snapping off-lattice ones unpredictably.
fn derive_lattice(positions: &[IconPosition], cell_w: i32, cell_h: i32) -> (i32, i32) {
    let mut xs = vec![0i32; cell_w as usize];
    let mut ys = vec![0i32; cell_h as usize];
    let xs_len = xs.len();
    let ys_len = ys.len();
    for p in positions {
        xs[(p.x.rem_euclid(cell_w) as usize) % xs_len] += 1;
        ys[(p.y.rem_euclid(cell_h) as usize) % ys_len] += 1;
    }
    let x0 = xs
        .iter()
        .enumerate()
        .max_by_key(|(_, n)| **n)
        .map(|(i, _)| i as i32)
        .unwrap_or(0);
    let y0 = ys
        .iter()
        .enumerate()
        .max_by_key(|(_, n)| **n)
        .map(|(i, _)| i as i32)
        .unwrap_or(0);
    (x0, y0)
}

/// Raw spacing candidates from LVM_GETITEMSPACING (wParam 0 = small, 1 =
/// normal) plus their HALF cells.
///
/// Measured on this machine (2026-11, Win11 25H2): the desktop icons sit on a
/// 75x122 grid while both API candidates report 150x244 / 75x103 — the label-
/// aware flow layout runs at half the reported cell in both axes, and neither
/// raw candidate explains the real positions. Every candidate gets a fair shot
/// in [`select_grid`] (best on-lattice hit count wins), so the planner derives
/// slots on the SAME grid Explorer actually uses instead of one twice as sparse
/// (which is what made panels and icons drift apart).
fn spacing_candidates() -> Result<Vec<(i32, i32)>> {
    let list = icon_list().context("no desktop icon list view found")?;
    let mut out: Vec<(i32, i32)> = Vec::new();
    for wparam in [0usize, 1usize] {
        let raw = list_message(list, LVM_GETITEMSPACING, wparam, 0);
        let w = (raw & 0xFFFF) as i32;
        let h = ((raw >> 16) & 0xFFFF) as i32;
        for (cw, ch) in [(w, h), (w / 2, h / 2)] {
            if (8..=512).contains(&cw) && (8..=512).contains(&ch) && !out.contains(&(cw, ch)) {
                out.push((cw, ch));
            }
        }
    }
    if out.is_empty() {
        anyhow::bail!("implausible icon spacing from LVM_GETITEMSPACING");
    }
    Ok(out)
}

/// Pick the (spacing, lattice) pair that explains the most measured positions.
fn select_grid(positions: &[IconPosition]) -> Option<((i32, i32), (i32, i32), usize)> {
    select_grid_from(positions, &spacing_candidates().ok()?)
}

/// Pure core of [`select_grid`]: best on-lattice hit count over the candidates.
fn select_grid_from(
    positions: &[IconPosition],
    candidates: &[(i32, i32)],
) -> Option<((i32, i32), (i32, i32), usize)> {
    let mut best: Option<((i32, i32), (i32, i32), usize)> = None;
    for &(w, h) in candidates {
        let lattice = derive_lattice(positions, w, h);
        let hits = positions
            .iter()
            .filter(|p| (p.x - lattice.0) % w == 0 && (p.y - lattice.1) % h == 0)
            .count();
        let better = match &best {
            Some((_, _, best_hits)) => hits > *best_hits,
            None => true,
        };
        if better {
            best = Some(((w, h), lattice, hits));
        }
    }
    best
}

/// Snap every desktop icon onto the spacing grid (column-major, preserving
/// the current visual order). The pre-tidy layout is saved for
/// `restore_icons`. Icons stay on the primary desktop area — no drag
/// orchestration, no grouping (report §Lattice stays out of scope here).
pub fn tidy_icons() -> Result<TidyReport> {
    let list = icon_list().context("no desktop icon list view found")?;
    let style = unsafe { GetWindowLongPtrW(list, GWL_STYLE) } as i32;
    if style & LVS_AUTOARRANGE != 0 {
        anyhow::bail!("auto-arrange is enabled (icons are already gridded)");
    }
    let count = list_message(list, LVM_GETITEMCOUNT, 0, 0);
    if count <= 0 {
        anyhow::bail!("desktop icon list reports {count} items");
    }
    let remote = RemoteProcess::for_window(list)?;
    let mut positions = Vec::with_capacity(count as usize);
    for i in 0..count {
        let (x, y) = remote.get_position(list, i as i32)?;
        // Labels go into the snapshot so restore_icons can match by label
        // when Explorer shifted the item indices since the snapshot.
        let label = remote.get_item_text(list, i as i32).unwrap_or_default();
        positions.push(IconPosition { index: i as i32, x, y, label });
    }
    let Some((spacing, lattice, _hits)) = select_grid(&positions) else {
        anyhow::bail!("no usable icon spacing candidate");
    };
    let (cell_w, cell_h) = spacing;
    save_snapshot(&positions)?;

    // Visual order: top-to-bottom, left-to-right; the grid is filled
    // column-major like Explorer's own auto-arrange. A persisted order (from
    // an earlier tidy of the same icon set) is reused so repeated tidies
    // converge instead of reshuffling.
    let order_indices: Vec<i32> = match load_order(count as usize) {
        Some(order) => order,
        None => {
            let mut sorted = positions.clone();
            sorted.sort_by_key(|p| (p.y, p.x));
            let indices: Vec<i32> = sorted.iter().map(|p| p.index).collect();
            save_order(&indices)?;
            indices
        }
    };

    let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        if GetClientRect(list, &mut client) == 0 {
            anyhow::bail!("GetClientRect(icon list) failed");
        }
    }
    let client_w = (client.right - client.left).max(cell_w);
    let client_h = (client.bottom - client.top).max(cell_h);
    let (origin_x, origin_y) = lattice;
    let cols = (((client_w - origin_x) / cell_w).max(0) + 1) as usize;
    let rows = (((client_h - origin_y) / cell_h).max(0) + 1) as usize;
    if cols.saturating_mul(rows) < positions.len() {
        anyhow::bail!("grid {cols}x{rows} is too small for {} icons", positions.len());
    }

    // Lattice targets are accepted verbatim by Explorer (see derive_lattice),
    // so an icon already on its slot is settled (a second tidy is a no-op).
    let mut moved = 0usize;
    let mut stuck = 0usize;
    for (k, &icon_index) in order_indices.iter().enumerate() {
        let item = &positions[icon_index as usize];
        let col = (k / rows) as i32;
        let row = (k % rows) as i32;
        let gx = origin_x + col * cell_w;
        let gy = origin_y + row * cell_h;
        if (item.x, item.y) == (gx, gy) {
            continue; // exactly on its slot
        }
        match remote.set_position(list, item.index, gx, gy) {
            Ok((after, changed)) => {
                if after == (gx, gy) {
                    moved += 1; // landed exactly on its slot
                } else if !changed {
                    stuck += 1; // Explorer refused the move outright
                } else {
                    // Accepted a different cell (cascade) — still progress.
                    moved += 1;
                }
            }
            Err(error) => return Err(error),
        }
    }
    if stuck > positions.len() / 2 {
        anyhow::bail!("desktop refused most position changes ({stuck} stuck)");
    }
    Ok(TidyReport { total: positions.len(), moved, grid: (cols, rows) })
}

/// Pure restore planner: match snapshot entries to the current items by
/// LABEL first and fall back to the raw index, returning the
/// `(current_index, target_x, target_y)` moves. Label matching is what keeps
/// a same-count add+remove or Explorer's re-sort from moving the WRONG icons
/// (index matching silently scrambled the desktop while reporting success).
/// Duplicates consume matches in snapshot order, so three files all showing
/// "报告" still restore three distinct slots.
fn match_restore_plan(
    snapshot: &[IconPosition],
    current: &[DesktopIcon],
) -> Vec<(i32, i32, i32)> {
    let mut matched: Vec<(i32, i32, i32)> = Vec::with_capacity(snapshot.len());
    let mut taken: HashSet<i32> = HashSet::new();
    for p in snapshot {
        let label_match = if p.label.is_empty() {
            None
        } else {
            current.iter().position(|c| {
                !taken.contains(&c.index)
                    && !c.label.is_empty()
                    && c.label.eq_ignore_ascii_case(&p.label)
            })
        };
        let slot = label_match.unwrap_or(p.index as usize);
        let Some(item) = current.get(slot) else {
            continue;
        };
        taken.insert(item.index);
        if (item.x, item.y) != (p.x, p.y) {
            matched.push((item.index, p.x, p.y));
        }
    }
    matched
}

/// Put every icon back where `tidy_icons` found it. Requires the icon count
/// to be unchanged since the snapshot.
pub fn restore_icons() -> Result<usize> {
    let list = icon_list().context("no desktop icon list view found")?;
    let count = list_message(list, LVM_GETITEMCOUNT, 0, 0);
    let snapshot = load_snapshot()?;
    if count != snapshot.len() as isize {
        anyhow::bail!(
            "icon count changed since the snapshot (now {count}, snapshot {})",
            snapshot.len()
        );
    }
    let remote = RemoteProcess::for_window(list)?;
    // Measure where every icon is NOW (with labels when readable).
    let mut current: Vec<DesktopIcon> = Vec::with_capacity(count as usize);
    for i in 0..count as i32 {
        let (x, y) = remote.get_position(list, i)?;
        let label = remote.get_item_text(list, i).unwrap_or_default();
        current.push(DesktopIcon { index: i, x, y, label });
    }
    for (index, x, y) in &match_restore_plan(&snapshot, &current) {
        let (actual, _changed) = remote.set_position(list, *index, *x, *y)?;
        if actual != (*x, *y) {
            // Snap may keep it one cell off; re-issue once.
            remote.set_position(list, *index, *x, *y)?;
        }
    }
    // Positions are back to the pre-tidy layout; the slot order journal is
    // stale for a fresh sort but harmless to keep — drop it so the next tidy
    // re-derives the order from where the icons actually are.
    let _ = std::fs::remove_file(order_path());
    Ok(snapshot.len())
}

// --- organizer support: one-sweep snapshot + a moving handle -----------------

/// One desktop icon as the organizer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopIcon {
    /// SysListView32 item index (stable for the sweep).
    pub index: i32,
    /// Position in list-view CLIENT coordinates.
    pub x: i32,
    pub y: i32,
    /// Label as Explorer renders it (files: usually without extension).
    pub label: String,
}

/// Everything one organizer pass needs from the icon list view, gathered in a
/// single cross-process sweep.
#[derive(Debug, Clone)]
pub struct IconSnapshot {
    pub icons: Vec<DesktopIcon>,
    /// Explorer's label-aware icon cell spacing (LVM_GETITEMSPACING).
    pub spacing: (i32, i32),
    /// Modal lattice origin in client coords (see derive_lattice) — slot
    /// targets must sit exactly on this lattice or Explorer mangles them.
    pub lattice: (i32, i32),
    /// List-view client size (spans the whole desktop).
    pub client: (i32, i32),
    /// Where client (0,0) sits in SCREEN coordinates — converts panel rects
    /// for a background window.
    pub client_origin_screen: (i32, i32),
}

/// One-sweep snapshot: count, positions, labels, spacing, lattice, geometry.
///
/// Spacing candidates: LVM_GETITEMSPACING wParam 0 = small-icon spacing,
/// 1 = normal. The desktop's ACTIVE grid matches either depending on view
/// mode / Windows build (measured: 150x244 then 75x103 on the same machine),
/// and targeting the wrong one gets every move unpredictably re-snapped.
/// Pick the candidate whose lattice explains the most current positions.
pub fn snapshot_icons() -> Result<IconSnapshot> {
    let list = icon_list().context("no desktop icon list view found")?;
    snapshot_list(list)
}

/// One host's icon sweep (multi-monitor rework): everything [`snapshot_icons`]
/// does, for an explicit list view.
pub fn snapshot_list(list: HWND) -> Result<IconSnapshot> {
    let style = unsafe { GetWindowLongPtrW(list, GWL_STYLE) } as i32;
    if style & LVS_AUTOARRANGE != 0 {
        anyhow::bail!("auto-arrange is enabled (Explorer owns the grid)");
    }
    let count = list_message(list, LVM_GETITEMCOUNT, 0, 0);
    if count <= 0 {
        anyhow::bail!("desktop icon list reports {count} items");
    }

    let remote = RemoteProcess::for_window(list)?;
    let mut icons = Vec::with_capacity(count as usize);
    let mut positions = Vec::with_capacity(count as usize);
    for i in 0..count as i32 {
        let (x, y) = remote.get_position(list, i)?;
        let label = remote.get_item_text(list, i)?;
        positions.push(IconPosition { index: i, x, y, label: label.clone() });
        icons.push(DesktopIcon { index: i, x, y, label });
    }

    // spacing + lattice by best on-lattice hit count across candidates (raw
    // API values and their halves — see spacing_candidates).
    let Some((spacing, lattice, _hits)) = select_grid(&positions) else {
        anyhow::bail!("no usable icon spacing candidate");
    };

    let mut client = RECT::default();
    unsafe { GetClientRect(list, &mut client) };
    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(list, &mut pt) };
    Ok(IconSnapshot {
        icons,
        spacing,
        lattice,
        client: (client.right, client.bottom),
        client_origin_screen: (pt.x, pt.y),
    })
}

/// Persistent moving handle for one organizer pass (one remote allocation set
/// for the whole sweep instead of per-icon).
pub struct IconMover {
    list: HWND,
    remote: RemoteProcess,
}

/// Save the CURRENT icon positions as the restore point (same file the grid
/// tidy uses, so `restore_icons` covers organizer moves too).
pub fn save_restore_point() -> Result<usize> {
    let list = icon_list().context("no desktop icon list view found")?;
    let count = list_message(list, LVM_GETITEMCOUNT, 0, 0);
    if count <= 0 {
        anyhow::bail!("desktop icon list reports {count} items");
    }
    let remote = RemoteProcess::for_window(list)?;
    let mut positions = Vec::with_capacity(count as usize);
    for i in 0..count as i32 {
        let (x, y) = remote.get_position(list, i)?;
        let label = remote.get_item_text(list, i).unwrap_or_default();
        positions.push(IconPosition { index: i, x, y, label });
    }
    save_snapshot(&positions)?;
    Ok(positions.len())
}

impl IconMover {
    pub fn open() -> Result<Self> {
        let list = icon_list().context("no desktop icon list view found")?;
        Ok(Self { list, remote: RemoteProcess::for_window(list)? })
    }

    /// Mover bound to one host's list view (multi-monitor rework).
    pub fn for_list(list: HWND) -> Result<Self> {
        Ok(Self { list, remote: RemoteProcess::for_window(list)? })
    }

    /// Move one icon; returns the position Explorer accepted (read back).
    pub fn move_icon(&self, index: i32, x: i32, y: i32) -> Result<(i32, i32)> {
        self.remote.set_position(self.list, index, x, y).map(|(pos, _)| pos)
    }

    /// Fire-and-forget BULK move for the live drag follower: writes every
    /// (index, x, y) into one remote array and POSTS one message per icon —
    /// no round-trips, so a 30-icon card streams out in microseconds and
    /// Explorer applies the batch on its own queue. The organizer pass on
    /// release re-verifies every position.
    pub fn post_positions(&mut self, batch: &[(i32, i32, i32)]) -> Result<usize> {
        if batch.is_empty() {
            return Ok(0);
        }
        unsafe {
            if self.remote.bulk_cap < batch.len() {
                if !self.remote.bulk.is_null() {
                    VirtualFreeEx(self.remote.process, self.remote.bulk, 0, MEM_RELEASE);
                    self.remote.bulk = std::ptr::null_mut();
                }
                let cap = (batch.len() + 63) / 64 * 64;
                let alloc = VirtualAllocEx(
                    self.remote.process,
                    std::ptr::null(),
                    cap * 8,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_READWRITE,
                );
                if alloc.is_null() {
                    anyhow::bail!("VirtualAllocEx(bulk) failed");
                }
                self.remote.bulk = alloc;
                self.remote.bulk_cap = cap;
            }
            let mut points: Vec<[i32; 2]> = batch.iter().map(|&(_, x, y)| [x, y]).collect();
            if WriteProcessMemory(
                self.remote.process,
                self.remote.bulk,
                points.as_mut_ptr() as *const c_void,
                points.len() * 8,
                std::ptr::null_mut(),
            ) == 0
            {
                anyhow::bail!("WriteProcessMemory(bulk) failed win32={}", GetLastError());
            }
            let base = self.remote.bulk as isize;
            let mut posted = 0usize;
            for (i, &(index, _, _)) in batch.iter().enumerate() {
                if PostMessageW(
                    self.list,
                    LVM_SETITEMPOSITION32,
                    index as usize,
                    base + (i * 8) as isize,
                ) != 0
                {
                    posted += 1;
                }
            }
            Ok(posted)
        }
    }

    /// Synchronous bulk move: every icon is moved with a SENT (not posted)
    /// message, so when this returns Explorer has already processed the whole
    /// batch and no earlier queued batch can land after it. The live-drag
    /// follower uses this so the release arrange can never be overwritten by
    /// one of our batches still sitting in Explorer's posted queue. Packed
    /// LVM_SETITEMPOSITION coordinates: no remote buffer, no WriteProcessMemory.
    pub fn send_positions(&self, batch: &[(i32, i32, i32)]) -> Result<usize> {
        let mut sent = 0usize;
        for &(index, x, y) in batch {
            let packed = (((y as u32) & 0xFFFF) << 16 | (x as u32) & 0xFFFF) as isize;
            if list_message_delivered(self.list, LVM_SETITEMPOSITION, index as usize, packed) {
                sent += 1;
            } else {
                anyhow::bail!("LVM_SETITEMPOSITION timed out for icon {index}");
            }
        }
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icon(index: i32, x: i32, y: i32, label: &str) -> IconPosition {
        IconPosition { index, x, y, label: label.to_string() }
    }

    fn current(index: i32, x: i32, y: i32, label: &str) -> DesktopIcon {
        DesktopIcon { index, x, y, label: label.to_string() }
    }

    #[test]
    fn snapshot_parses_old_and_new_formats() {
        // Old format: no label column.
        let parsed = parse_snapshot("0 100 200\n1 300 400\nbroken\n\nx y z\n");
        assert_eq!(
            parsed,
            vec![icon(0, 100, 200, ""), icon(1, 300, 400, "")]
        );
        // New format: label may contain spaces; shell junk rows are skipped.
        let parsed = parse_snapshot("0 100 200 报告\n1 300 400 我的项目 v2\n");
        assert_eq!(
            parsed,
            vec![icon(0, 100, 200, "报告"), icon(1, 300, 400, "我的项目 v2")]
        );
    }

    #[test]
    fn restore_matches_by_label_when_indices_shift() {
        // Same count, but Explorer re-sorted: the snapshot's index 0 item
        // ("报告") is now item index 2. Index matching would move the WRONG
        // icon; label matching follows the file.
        let snapshot = vec![icon(0, 100, 200, "报告"), icon(1, 300, 400, "工具")];
        let now = vec![
            current(0, 300, 400, "工具"),
            current(1, 999, 999, "别的"),
            current(2, 100, 200, "报告"),
        ];
        let plan = match_restore_plan(&snapshot, &now);
        // Both are already at their target positions → no moves needed.
        assert!(plan.is_empty(), "no moves when every icon is in place");

        // Now displace them: the moved entries reference the CURRENT index.
        let now = vec![
            current(0, 0, 0, "工具"),
            current(1, 1, 1, "别的"),
            current(2, 2, 2, "报告"),
        ];
        let plan = match_restore_plan(&snapshot, &now);
        assert_eq!(plan, vec![(2, 100, 200), (0, 300, 400)]);
    }

    #[test]
    fn restore_falls_back_to_index_without_labels() {
        // Snapshot written by an older build (no labels) — behaviour must be
        // identical to the old index-based restore.
        let snapshot = vec![icon(0, 100, 200, ""), icon(1, 300, 400, "")];
        let now = vec![current(0, 0, 0, "无所谓"), current(1, 1, 1, "也无所谓")];
        let plan = match_restore_plan(&snapshot, &now);
        assert_eq!(plan, vec![(0, 100, 200), (1, 300, 400)]);
    }

    #[test]
    fn restore_duplicate_labels_consume_matches_in_order() {
        // Three files all showing "报告": each snapshot row gets a distinct
        // current item instead of all three pointing at the first match.
        let snapshot = vec![
            icon(0, 100, 100, "报告"),
            icon(1, 200, 100, "报告"),
            icon(2, 300, 100, "报告"),
        ];
        let now = vec![
            current(0, 9, 9, "报告"),
            current(1, 9, 9, "报告"),
            current(2, 9, 9, "报告"),
        ];
        let plan = match_restore_plan(&snapshot, &now);
        let moved_indices: Vec<i32> = plan.iter().map(|(i, _, _)| *i).collect();
        assert_eq!(moved_indices, vec![0, 1, 2], "one distinct slot per row");
        let targets: Vec<(i32, i32)> = plan.iter().map(|&(_, x, y)| (x, y)).collect();
        assert_eq!(targets, vec![(100, 100), (200, 100), (300, 100)]);
    }

    /// Measured on this machine (2026-11): the desktop runs on a 75x122 grid
    /// while the API reports 150x244 / 75x103. The half-cell candidate must
    /// win, or every planned slot lands two cells away from where Explorer
    /// actually puts the icon (the "panels drift from icons" bug).
    #[test]
    fn half_cell_candidate_wins_on_the_real_grid() {
        let mut positions = Vec::new();
        let mut index = 0;
        for col in 0..6 {
            for row in 0..11 {
                positions.push(IconPosition {
                    index,
                    x: 4411 + col * 75,
                    y: 171 + row * 122,
                    label: String::new(),
                });
                index += 1;
            }
        }
        let candidates = vec![(150, 244), (75, 103), (75, 122)];
        let (spacing, lattice, hits) =
            select_grid_from(&positions, &candidates).expect("a candidate must fit");
        assert_eq!(spacing, (75, 122), "half-cell spacing must beat both raw values");
        assert_eq!((lattice.0, lattice.1), (4411 % 75, 171 % 122));
        assert_eq!(hits, positions.len(), "every measured icon sits on the grid");
    }

    #[test]
    fn full_cell_grid_still_wins_when_that_is_what_is_measured() {
        // A classic desktop on the raw spacing must keep selecting it.
        let positions: Vec<IconPosition> = (0..30)
            .map(|k| IconPosition {
                index: k,
                x: 22 + (k / 5) * 150,
                y: 171 + (k % 5) * 244,
                label: String::new(),
            })
            .collect();
        let candidates = vec![(150, 244), (75, 122)];
        let (spacing, _, hits) =
            select_grid_from(&positions, &candidates).expect("a candidate must fit");
        assert_eq!(spacing, (150, 244));
        assert_eq!(hits, positions.len());
    }

    // These touch the real desktop; run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn toggle_roundtrip() {
        let before = icons_visible();
        toggle_icons().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_ne!(icons_visible(), before);
        toggle_icons().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(icons_visible(), before);
    }
}
