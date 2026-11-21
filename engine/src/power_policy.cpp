#include "power_policy.h"
#include "log.h"
#include <wtsapi32.h>

// GUID_MONITOR_POWER_ON (documented in powrprof.h / power setting docs)
static const GUID kGuidMonitorPowerOn = {
    0x02731015, 0x4510, 0x4526, {0x9e, 0x18, 0x33, 0x96, 0xab, 0x39, 0x7f, 0x76}};

void PowerPolicy::init(HWND window, const Settings& s) {
    window_ = window;
    settings_ = s;
    WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION);
    notify_ = RegisterPowerSettingNotification(window, &kGuidMonitorPowerOn,
                                               DEVICE_NOTIFY_WINDOW_HANDLE);
    if (!notify_) {
        NV_LOG_WARN(L"RegisterPowerSettingNotification(monitor) failed win32=%lu", GetLastError());
    }
}

void PowerPolicy::shutdown() {
    if (notify_) {
        UnregisterPowerSettingNotification(notify_);
        notify_ = nullptr;
    }
    if (window_) {
        WTSUnRegisterSessionNotification(window_);
    }
    window_ = nullptr;
}

bool PowerPolicy::is_fullscreen() const {
    HWND fg = GetForegroundWindow();
    if (!fg) return false;

    wchar_t cls[64]{};
    GetClassNameW(fg, cls, 64);
    // The desktop itself and the shell must never trigger a pause.
    if (!wcscmp(cls, L"Progman") || !wcscmp(cls, L"WorkerW") ||
        !wcscmp(cls, L"SHELLDLL_DefView") || !wcscmp(cls, L"Shell_TrayWnd")) {
        return false;
    }
    DWORD pid = 0;
    GetWindowThreadProcessId(fg, &pid);
    if (pid == GetCurrentProcessId()) return false;

    HMONITOR mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
    MONITORINFO mi{sizeof(mi)};
    if (!GetMonitorInfoW(mon, &mi)) return false;
    RECT wr{};
    if (!GetWindowRect(fg, &wr)) return false;
    // Exact-cover comparison (per the report: works for borderless-fullscreen too).
    return wr.left <= mi.rcMonitor.left && wr.top <= mi.rcMonitor.top &&
           wr.right >= mi.rcMonitor.right && wr.bottom >= mi.rcMonitor.bottom;
}

uint32_t PowerPolicy::evaluate() {
    uint32_t mask = 0;
    if (settings_.fullscreen && is_fullscreen()) mask |= NV_PAUSE_FULLSCREEN;
    if (settings_.lock && locked_.load()) mask |= NV_PAUSE_LOCK;
    if (settings_.monitor_off && !monitor_on_.load()) mask |= NV_PAUSE_MONITOROFF;
    if (settings_.battery) {
        SYSTEM_POWER_STATUS ps{};
        if (GetSystemPowerStatus(&ps) && ps.ACLineStatus == 0 && ps.BatteryLifePercent < 25 &&
            ps.BatteryLifePercent != 255) {
            mask |= NV_PAUSE_BATTERY;
        }
    }
    if (settings_.remote && GetSystemMetrics(SM_REMOTESESSION)) mask |= NV_PAUSE_REMOTE;
    last_mask_ = mask;
    return mask;
}
