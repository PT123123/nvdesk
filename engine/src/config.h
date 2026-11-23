#pragma once
#include <string>

// The engine's INI is a *state cache*, not the source of truth.
// The Rust shell (nvdesk daemon) owns the HCL config and pushes everything over the
// pipe; the INI only lets the engine boot standalone (e.g. launched by hand) with
// its last-known media and widget settings.
struct EngineConfig {
    // [media]
    std::wstring path;        // last media file (empty = demo gradient)
    int volume_permille = 0;  // 0..1000
    int muted = 1;
    // [widgets]
    int clock_enabled = 0;
    int clock_align = 3;      // NvAlign top-right
    int clock_scale_ppm = 1000;
    int lyrics_enabled = 0;
    int lyrics_align = 0;     // NvAlign bottom-center
    int lyrics_scale_ppm = 1000;
    int text_enabled = 0;     // generic text widget (weather / headlines)
    int text_align = 1;       // NvAlign top-left
    int text_scale_ppm = 1000;
    int sysmon_enabled = 0;   // generic text widget slot 1 (CPU / RAM monitor)
    int sysmon_align = 1;
    int sysmon_scale_ppm = 1000;
    int note_enabled = 0;     // generic text widget slot 2 (sticky note)
    int note_align = 1;
    int note_scale_ppm = 1000;
    // Slots 3..8 (calendar/network/disk/uptime/countdown/battery) are persisted
    // directly by main.cpp's NV_WIDGET_UPSERT handler via the INI keys array;
    // the INI is a write-only state cache, boot() seeds runtime state from HCL.

    // Widget display anchor: 0 = whole virtual screen (legacy), 1..N = monitor.
    int clock_monitor = 0;
    int lyrics_monitor = 0;
    int text_monitor = 0;
    int sysmon_monitor = 0;
    int note_monitor = 0;
    // [power]
    int pause_fullscreen = 1;
    int pause_lock = 1;
    int pause_monitor_off = 1;
    int pause_battery = 0;
    int pause_remote = 1;

    static EngineConfig load();
    void save() const;

    std::wstring ini_path() const;
};
