#pragma once
#include <windows.h>
#include <string>

namespace nvlog {

// Ring log: %LOCALAPPDATA%\nvdesk\engine.log (rotated to engine.log.old at 1 MB),
// plus OutputDebugStringW so DebugView/VS see it live. Thread-safe.
void init();
void write(const wchar_t* level, const wchar_t* fmt, ...);

} // namespace nvlog

#define NV_LOG_INFO(...) nvlog::write(L"INFO", __VA_ARGS__)
#define NV_LOG_WARN(...) nvlog::write(L"WARN", __VA_ARGS__)
#define NV_LOG_ERR(...)  nvlog::write(L"ERR",  __VA_ARGS__)
// Per-frame failure logging: print the first occurrence only (a failing paint
// loop would otherwise flood the ring log).
#define NV_LOG_ERR_THROTTLED(...)          \
    do {                                   \
        static bool logged_ = false;       \
        if (!logged_) {                    \
            logged_ = true;                \
            nvlog::write(L"ERR", __VA_ARGS__); \
        }                                  \
    } while (0)
