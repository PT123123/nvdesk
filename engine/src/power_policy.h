#pragma once
#include <windows.h>
#include <atomic>
#include "nvdesk_abi.h"

// Pause policy: a bitmask of reasons. The render loop stops presenting (and
// pauses the media engine) whenever the mask is non-zero. Evaluated on a 1 s
// timer plus session/power events — never a hot poll.
class PowerPolicy {
public:
    struct Settings {
        bool fullscreen = true;
        bool lock = true;
        bool monitor_off = true;
        bool battery = false;
        bool remote = true;
    };

    void init(HWND window, const Settings& s);
    void shutdown();

    void set_settings(const Settings& s) { settings_ = s; }
    void on_session_lock() { locked_.store(true); }
    void on_session_unlock() { locked_.store(false); }
    void on_monitor_power(bool on) { monitor_on_.store(on); }

    // Recompute the volatile part (fullscreen, battery, remote) — call ~1 Hz
    // or from the render loop; the session/monitor flags are atomics written
    // by the main thread's message handlers.
    uint32_t evaluate();

private:
    bool is_fullscreen() const;
    Settings settings_{};
    HWND window_ = nullptr;
    HPOWERNOTIFY notify_ = nullptr;
    std::atomic<bool> locked_{false};
    std::atomic<bool> monitor_on_{true};
    uint32_t last_mask_ = 0;
};
