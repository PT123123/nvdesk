#include "log.h"
#include <shlobj.h>
#include <cstdio>
#include <cwchar>

namespace nvlog {

static CRITICAL_SECTION g_lock;
static HANDLE g_file = nullptr;
static bool g_initialized = false;

static std::wstring log_dir() {
    wchar_t* local = nullptr;
    if (SUCCEEDED(SHGetKnownFolderPath(FOLDERID_LocalAppData, 0, nullptr, &local))) {
        std::wstring dir = std::wstring(local) + L"\\nvdesk";
        CoTaskMemFree(local);
        CreateDirectoryW(dir.c_str(), nullptr);
        return dir;
    }
    return L".";
}

void init() {
    if (g_initialized) return;
    InitializeCriticalSection(&g_lock);
    std::wstring path = log_dir() + L"\\engine.log";
    std::wstring old = log_dir() + L"\\engine.log.old";
    // Rotate once at startup if the previous run filled the cap.
    WIN32_FILE_ATTRIBUTE_DATA attr{};
    if (GetFileAttributesExW(path.c_str(), GetFileExInfoStandard, &attr) &&
        attr.nFileSizeHigh > 0) {
        if (attr.nFileSizeLow > 1024 * 1024) {
            DeleteFileW(old.c_str());
            MoveFileW(path.c_str(), old.c_str());
        }
    }
    g_file = CreateFileW(path.c_str(), FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
                         nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    g_initialized = true;
    NV_LOG_INFO(L"engine log started (pid=%lu)", GetCurrentProcessId());
}

void write(const wchar_t* level, const wchar_t* fmt, ...) {
    if (!g_initialized) return;
    wchar_t line[1024];
    wchar_t body[960];
    va_list args;
    va_start(args, fmt);
    _vsnwprintf_s(body, _TRUNCATE, fmt, args);
    va_end(args);

    SYSTEMTIME st;
    GetLocalTime(&st);
    _snwprintf_s(line, _TRUNCATE, L"[%04u-%02u-%02u %02u:%02u:%02u.%03u] [%s] %s\r\n",
                 st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond,
                 st.wMilliseconds, level, body);
    OutputDebugStringW(line);

    EnterCriticalSection(&g_lock);
    if (g_file != INVALID_HANDLE_VALUE && g_file != nullptr) {
        DWORD written = 0;
        WriteFile(g_file, line, static_cast<DWORD>(wcslen(line) * sizeof(wchar_t)),
                  &written, nullptr);
    }
    LeaveCriticalSection(&g_lock);
}

} // namespace nvlog
