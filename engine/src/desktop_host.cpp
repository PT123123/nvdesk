#include "desktop_host.h"
#include "log.h"

namespace {

struct HostScan {
    HWND shell_host = nullptr;  // top-level window that owns SHELLDLL_DefView
    HWND workerw = nullptr;     // top-level WorkerW created *after* shell_host
};

BOOL CALLBACK enum_top_level(HWND hwnd, LPARAM lparam) {
    auto* scan = reinterpret_cast<HostScan*>(lparam);
    HWND def_view = FindWindowExW(hwnd, nullptr, L"SHELLDLL_DefView", nullptr);
    if (!def_view) return TRUE;
    scan->shell_host = hwnd;
    // The classic topology spawns a bare top-level WorkerW directly after the
    // window that holds the icons. FindWindowExW(NULL, hwnd, ...) searches
    // top-level windows following `hwnd` in z-order.
    scan->workerw = FindWindowExW(nullptr, hwnd, L"WorkerW", nullptr);
    return FALSE;  // first match wins
}

HWND find_def_view(HWND progman) {
    HWND def = FindWindowExW(progman, nullptr, L"SHELLDLL_DefView", nullptr);
    if (def) return def;
    // Some builds hang DefView off a WorkerW instead of Progman.
    HostScan scan{};
    EnumWindows(enum_top_level, reinterpret_cast<LPARAM>(&scan));
    if (scan.shell_host) {
        return FindWindowExW(scan.shell_host, nullptr, L"SHELLDLL_DefView", nullptr);
    }
    return nullptr;
}

bool is_raised_desktop(HWND progman) {
    // Windows 11 24H2+ marks Progman with WS_EX_NOREDIRECTIONBITMAP once the
    // desktop moved onto a DComp-driven "raised" layer.
    LONG_PTR ex = GetWindowLongPtrW(progman, GWL_EXSTYLE);
    return (ex & WS_EX_NOREDIRECTIONBITMAP) != 0;
}

void place_under_def_view(HWND window, HWND def_view) {
    if (!def_view) return;
    // Insert directly *after* (below) the icon layer among siblings.
    SetWindowPos(window, def_view, 0, 0, 0, 0,
                 SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
}

void size_to_desktop(HWND window) {
    // The window is a CHILD of the desktop host: child coordinates are
    // relative to the parent's client area, and painting is clipped to it.
    // On Win11 25H2 the raised desktop's Progman spans only the icon-bearing
    // monitors (measured: 3480x1085 across two of three monitors), so the
    // window must cover exactly the parent's client rect — sizing it to the
    // virtual screen put most of it outside the parent and invisible.
    HWND parent = GetAncestor(window, GA_PARENT);
    if (parent) {
        RECT cr{};
        if (GetClientRect(parent, &cr)) {
            int w = cr.right - cr.left;
            int h = cr.bottom - cr.top;
            if (w > 0 && h > 0) {
                SetWindowPos(window, nullptr, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                return;
            }
        }
    }
    // No parent yet (top-level fallback): cover the virtual screen.
    int x = GetSystemMetrics(SM_XVIRTUALSCREEN);
    int y = GetSystemMetrics(SM_YVIRTUALSCREEN);
    int w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    int h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    SetWindowPos(window, nullptr, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
}

} // namespace

bool DesktopHost::resolve_host() {
    HWND progman = FindWindowW(L"Progman", nullptr);
    if (!progman) {
        NV_LOG_WARN(L"Progman not found (explorer not running?)");
        topology_ = NV_TOPOLOGY_NONE;
        host_ = nullptr;
        return false;
    }

    if (is_raised_desktop(progman)) {
        topology_ = NV_TOPOLOGY_LAYERED;
        host_ = progman;
        return true;
    }

    // Classic topology: force the second WorkerW to exist, then use it.
    SendMessageTimeoutW(progman, 0x052C, 0xD, 0, SMTO_NORMAL, 1000, nullptr);
    HostScan scan{};
    EnumWindows(enum_top_level, reinterpret_cast<LPARAM>(&scan));
    topology_ = NV_TOPOLOGY_CLASSIC;
    if (scan.workerw) {
        host_ = scan.workerw;
    } else if (scan.shell_host) {
        host_ = scan.shell_host;  // fallback: parent onto the icon host itself
        NV_LOG_WARN(L"no sibling WorkerW; falling back to shell host (icons may overlap)");
    } else {
        host_ = progman;
        NV_LOG_WARN(L"no shell host; falling back to Progman");
    }
    return true;
}

bool DesktopHost::mount(HWND window) {
    if (!resolve_host()) return false;

    if (topology_ == NV_TOPOLOGY_LAYERED) {
        // Raised desktop (24H2+/25H2): measured exhaustively — no HWND content
        // slot exists between the DWM wallpaper layer and the icon layer
        // (Progman children, top-level FALSE targets, swapchain windows: all
        // invisible). The only composing slot is the DComp TOPMOST band on a
        // top-level window at HWND_BOTTOM. The band is invisible to some
        // capture flows (their screencapture went blank), so the window is
        // ALSO excluded from capture via WDA_EXCLUDEFROMCAPTURE: the live
        // desktop shows the wallpaper, capture tools see the static one.
        // Desktop icons end up covered — the shell hides them while the
        // wallpaper runs and restores them on unmount.
        topmost_target_ = true;
        // The window starts as WS_POPUP/top-level, but a previous mount on a
        // classic topology reparented it into WorkerW and flipped it to
        // WS_CHILD. Explorer restarts and OS upgrades can flip the topology
        // between mounts, so normalise back to a top-level popup before using
        // virtual-screen coordinates: for a child, vx/vy would be interpreted
        // relative to the parent's client area and the whole wallpaper band
        // shifts by the parent's screen origin (the classic "wallpaper lands
        // on the wrong monitor" symptom on multi-display laptops).
        if (GetAncestor(window, GA_PARENT) != nullptr) {
            SetParent(window, nullptr);
        }
        LONG_PTR style = GetWindowLongPtrW(window, GWL_STYLE);
        if ((style & WS_CHILD) != 0) {
            style &= ~WS_CHILD;
            style |= WS_POPUP;
            SetWindowLongPtrW(window, GWL_STYLE, style);
        }
        int vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        int vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        int vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        int vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        // HWND_BOTTOM must actually take effect: SWP_NOZORDER here would keep
        // the previous z-order and silently ignore HWND_BOTTOM (Win32 docs).
        // That left the band in the topmost slot across remounts (Explorer
        // restart / display change / revive), so on a multi-monitor desktop
        // the wallpaper sat above the icon layer on some screens and below it
        // on others — the "wallpaper not aligned / not covering" symptom.
        // Only SWP_NOACTIVATE: keep the requested bottom insertion.
        SetWindowPos(window, HWND_BOTTOM, vx, vy, vw, vh, SWP_NOACTIVATE);
        ShowWindow(window, SW_SHOW);
        // NVDESK_CAPTURE_VISIBLE=1 skips the exclusion so CopyFromScreen can
        // verify engine pixels (organizer boxes etc.); the exclusion stays on
        // for normal runs — screenshot tools would otherwise show a topmost
        // band that blanks some capture flows.
        wchar_t cap_flag[8] = {};
        bool capture_visible =
            GetEnvironmentVariableW(L"NVDESK_CAPTURE_VISIBLE", cap_flag, 8) > 0
            && wcscmp(cap_flag, L"0") != 0;
        if (capture_visible) {
            NV_LOG_WARN(L"NVDESK_CAPTURE_VISIBLE set — window is CAPTURABLE (debug)");
        } else if (!SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE)) {
            NV_LOG_WARN(L"SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed win32=%lu",
                        GetLastError());
        }
        raised_mounted_ = IsWindowVisible(window) != 0;
        NV_LOG_INFO(L"mount topology=layered (raised, top-level bottom window) "
                    L"rect=%d,%d %dx%d verified=%d",
                    vx, vy, vw, vh, raised_mounted_ ? 1 : 0);
        return raised_mounted_;
    }

    topmost_target_ = false;
    bool already_child = GetAncestor(window, GA_PARENT) == host_;
    if (!already_child) {
        if (!SetParent(window, host_)) {
            NV_LOG_ERR(L"SetParent(window, host=%p) failed win32=%lu", host_, GetLastError());
            return false;
        }
        // Strip top-level-only bits so the window behaves as a child.
        LONG_PTR style = GetWindowLongPtrW(window, GWL_STYLE);
        style |= WS_CHILD;
        style &= ~WS_POPUP;
        SetWindowLongPtrW(window, GWL_STYLE, style);
        size_to_desktop(window);
        ShowWindow(window, SW_SHOW);
    } else {
        size_to_desktop(window);  // display topology may have changed
        ShowWindow(window, SW_SHOW);
    }

    bool ok = GetAncestor(window, GA_PARENT) == host_;
    NV_LOG_INFO(L"mount topology=classic host=%p verified=%d", host_, ok ? 1 : 0);
    return ok;
}

void DesktopHost::unmount(HWND window) {
    if (topology_ == NV_TOPOLOGY_LAYERED) {
        ShowWindow(window, SW_HIDE);
    } else if (GetAncestor(window, GA_PARENT) == host_) {
        SetParent(window, nullptr);
        LONG_PTR style = GetWindowLongPtrW(window, GWL_STYLE);
        style |= WS_POPUP;
        style &= ~WS_CHILD;
        SetWindowLongPtrW(window, GWL_STYLE, style);
        ShowWindow(window, SW_HIDE);
    }
    host_ = nullptr;
    topology_ = NV_TOPOLOGY_NONE;
    topmost_target_ = false;
    raised_mounted_ = false;
}

bool DesktopHost::is_attached(HWND window) const {
    if (topology_ == NV_TOPOLOGY_LAYERED) {
        return raised_mounted_ && IsWindowVisible(window);
    }
    if (!host_ || !IsWindow(host_)) return false;
    if (GetAncestor(window, GA_PARENT) != host_) return false;
    if (!IsWindowVisible(host_)) return false;
    return true;
}
