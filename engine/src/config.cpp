#include "config.h"
#include <shlobj.h>

static std::wstring nvdesk_dir() {
    wchar_t* local = nullptr;
    if (SUCCEEDED(SHGetKnownFolderPath(FOLDERID_LocalAppData, 0, nullptr, &local))) {
        std::wstring dir = std::wstring(local) + L"\\nvdesk";
        CoTaskMemFree(local);
        CreateDirectoryW(dir.c_str(), nullptr);
        return dir;
    }
    return L".";
}

std::wstring EngineConfig::ini_path() const {
    return nvdesk_dir() + L"\\engine.ini";
}

static std::wstring get_str(const std::wstring& path, const wchar_t* section,
                            const wchar_t* key, const wchar_t* fallback) {
    wchar_t buf[1024]{};
    GetPrivateProfileStringW(section, key, fallback, buf, 1024, path.c_str());
    return buf;
}

EngineConfig EngineConfig::load() {
    EngineConfig c;
    std::wstring p = c.ini_path();
    c.path = get_str(p, L"media", L"path", L"");
    c.volume_permille = GetPrivateProfileIntW(L"media", L"volume", c.volume_permille, p.c_str());
    c.muted = GetPrivateProfileIntW(L"media", L"muted", c.muted, p.c_str());
    c.clock_enabled = GetPrivateProfileIntW(L"widgets", L"clock_enabled", c.clock_enabled, p.c_str());
    c.clock_align = GetPrivateProfileIntW(L"widgets", L"clock_align", c.clock_align, p.c_str());
    c.clock_scale_ppm = GetPrivateProfileIntW(L"widgets", L"clock_scale_ppm", c.clock_scale_ppm, p.c_str());
    c.lyrics_enabled = GetPrivateProfileIntW(L"widgets", L"lyrics_enabled", c.lyrics_enabled, p.c_str());
    c.lyrics_align = GetPrivateProfileIntW(L"widgets", L"lyrics_align", c.lyrics_align, p.c_str());
    c.lyrics_scale_ppm = GetPrivateProfileIntW(L"widgets", L"lyrics_scale_ppm", c.lyrics_scale_ppm, p.c_str());
    c.text_enabled = GetPrivateProfileIntW(L"widgets", L"text_enabled", c.text_enabled, p.c_str());
    c.text_align = GetPrivateProfileIntW(L"widgets", L"text_align", c.text_align, p.c_str());
    c.text_scale_ppm = GetPrivateProfileIntW(L"widgets", L"text_scale_ppm", c.text_scale_ppm, p.c_str());
    c.sysmon_enabled = GetPrivateProfileIntW(L"widgets", L"sysmon_enabled", c.sysmon_enabled, p.c_str());
    c.sysmon_align = GetPrivateProfileIntW(L"widgets", L"sysmon_align", c.sysmon_align, p.c_str());
    c.sysmon_scale_ppm = GetPrivateProfileIntW(L"widgets", L"sysmon_scale_ppm", c.sysmon_scale_ppm, p.c_str());
    c.note_enabled = GetPrivateProfileIntW(L"widgets", L"note_enabled", c.note_enabled, p.c_str());
    c.note_align = GetPrivateProfileIntW(L"widgets", L"note_align", c.note_align, p.c_str());
    c.note_scale_ppm = GetPrivateProfileIntW(L"widgets", L"note_scale_ppm", c.note_scale_ppm, p.c_str());
    c.clock_monitor = GetPrivateProfileIntW(L"widgets", L"clock_monitor", c.clock_monitor, p.c_str());
    c.lyrics_monitor = GetPrivateProfileIntW(L"widgets", L"lyrics_monitor", c.lyrics_monitor, p.c_str());
    c.text_monitor = GetPrivateProfileIntW(L"widgets", L"text_monitor", c.text_monitor, p.c_str());
    c.sysmon_monitor = GetPrivateProfileIntW(L"widgets", L"sysmon_monitor", c.sysmon_monitor, p.c_str());
    c.note_monitor = GetPrivateProfileIntW(L"widgets", L"note_monitor", c.note_monitor, p.c_str());
    c.pause_fullscreen = GetPrivateProfileIntW(L"power", L"pause_fullscreen", c.pause_fullscreen, p.c_str());
    c.pause_lock = GetPrivateProfileIntW(L"power", L"pause_lock", c.pause_lock, p.c_str());
    c.pause_monitor_off = GetPrivateProfileIntW(L"power", L"pause_monitor_off", c.pause_monitor_off, p.c_str());
    c.pause_battery = GetPrivateProfileIntW(L"power", L"pause_battery", c.pause_battery, p.c_str());
    c.pause_remote = GetPrivateProfileIntW(L"power", L"pause_remote", c.pause_remote, p.c_str());
    return c;
}

void EngineConfig::save() const {
    std::wstring p = ini_path();
    WritePrivateProfileStringW(L"media", L"path", path.c_str(), p.c_str());
    WritePrivateProfileStringW(L"media", L"volume", std::to_wstring(volume_permille).c_str(), p.c_str());
    WritePrivateProfileStringW(L"media", L"muted", std::to_wstring(muted).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"clock_enabled", std::to_wstring(clock_enabled).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"clock_align", std::to_wstring(clock_align).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"clock_scale_ppm", std::to_wstring(clock_scale_ppm).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"lyrics_enabled", std::to_wstring(lyrics_enabled).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"lyrics_align", std::to_wstring(lyrics_align).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"lyrics_scale_ppm", std::to_wstring(lyrics_scale_ppm).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"text_enabled", std::to_wstring(text_enabled).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"text_align", std::to_wstring(text_align).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"text_scale_ppm", std::to_wstring(text_scale_ppm).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"sysmon_enabled", std::to_wstring(sysmon_enabled).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"sysmon_align", std::to_wstring(sysmon_align).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"sysmon_scale_ppm", std::to_wstring(sysmon_scale_ppm).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"note_enabled", std::to_wstring(note_enabled).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"note_align", std::to_wstring(note_align).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"note_scale_ppm", std::to_wstring(note_scale_ppm).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"clock_monitor", std::to_wstring(clock_monitor).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"lyrics_monitor", std::to_wstring(lyrics_monitor).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"text_monitor", std::to_wstring(text_monitor).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"sysmon_monitor", std::to_wstring(sysmon_monitor).c_str(), p.c_str());
    WritePrivateProfileStringW(L"widgets", L"note_monitor", std::to_wstring(note_monitor).c_str(), p.c_str());
    WritePrivateProfileStringW(L"power", L"pause_fullscreen", std::to_wstring(pause_fullscreen).c_str(), p.c_str());
    WritePrivateProfileStringW(L"power", L"pause_lock", std::to_wstring(pause_lock).c_str(), p.c_str());
    WritePrivateProfileStringW(L"power", L"pause_monitor_off", std::to_wstring(pause_monitor_off).c_str(), p.c_str());
    WritePrivateProfileStringW(L"power", L"pause_battery", std::to_wstring(pause_battery).c_str(), p.c_str());
    WritePrivateProfileStringW(L"power", L"pause_remote", std::to_wstring(pause_remote).c_str(), p.c_str());
}
