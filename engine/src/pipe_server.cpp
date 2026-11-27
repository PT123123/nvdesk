#include "pipe_server.h"
#include "log.h"

static const wchar_t* kPipeName = L"\\\\.\\pipe\\nvdesk-engine";

bool PipeServer::start(Dispatcher dispatch) {
    dispatch_ = dispatch;
    InitializeCriticalSection(&stats_lock_);
    stats_.ver = NVDESK_ABI_VERSION;

    pipe_ = CreateNamedPipeW(
        kPipeName,
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
        1,                              // single client (the shell)
        sizeof(NvStats) * 2,
        sizeof(NvCmd) * 2,
        0, nullptr);
    if (pipe_ == INVALID_HANDLE_VALUE) {
        NV_LOG_ERR(L"CreateNamedPipe failed win32=%lu (another engine instance?)", GetLastError());
        return false;
    }

    running_ = true;
    last_client_ms_.store(GetTickCount64(), std::memory_order_release);
    thread_ = CreateThread(nullptr, 0, thread_entry, this, 0, nullptr);
    return thread_ != nullptr;
}

void PipeServer::stop() {
    running_ = false;
    if (pipe_ != INVALID_HANDLE_VALUE) {
        CancelIoEx(pipe_, nullptr);
        DisconnectNamedPipe(pipe_);
        CloseHandle(pipe_);
        pipe_ = INVALID_HANDLE_VALUE;
    }
    if (thread_) {
        WaitForSingleObject(thread_, 2000);
        CloseHandle(thread_);
        thread_ = nullptr;
    }
    DeleteCriticalSection(&stats_lock_);
}

void PipeServer::publish_stats(const NvStats& stats) {
    EnterCriticalSection(&stats_lock_);
    stats_ = stats;
    LeaveCriticalSection(&stats_lock_);
}

ULONGLONG PipeServer::idle_ms() const {
    ULONGLONG last = last_client_ms_.load(std::memory_order_acquire);
    ULONGLONG now = GetTickCount64();
    return now > last ? now - last : 0;
}

DWORD WINAPI PipeServer::thread_entry(LPVOID self) {
    static_cast<PipeServer*>(self)->run();
    return 0;
}

void PipeServer::run() {
    NV_LOG_INFO(L"pipe server listening on %s", kPipeName);
    while (running_) {
        if (!ConnectNamedPipe(pipe_, nullptr) && GetLastError() != ERROR_PIPE_CONNECTED) {
            if (!running_) break;
            Sleep(200);
            continue;
        }
        // A client owns the engine from here on: the orphan watchdog in the
        // engine counts from the moment the client goes away again.
        client_attached_.store(true, std::memory_order_release);
        last_client_ms_.store(GetTickCount64(), std::memory_order_release);
        // One client session: fixed-size messages until EOF.
        for (;;) {
            NvCmd cmd{};
            DWORD got = 0;
            if (!ReadFile(pipe_, &cmd, sizeof(cmd), &got, nullptr)) break;
            if (got != sizeof(cmd)) {
                NV_LOG_WARN(L"short pipe read %lu bytes, dropping", got);
                continue;
            }
            if (cmd.ver != NVDESK_ABI_VERSION) {
                NV_LOG_ERR(L"ABI version mismatch: cmd.ver=%u expected=%u", cmd.ver, NVDESK_ABI_VERSION);
                break;
            }
            if (cmd.type == NV_QUERY_STATS) {
                NvStats out{};
                EnterCriticalSection(&stats_lock_);
                out = stats_;
                LeaveCriticalSection(&stats_lock_);
                DWORD written = 0;
                if (!WriteFile(pipe_, &out, sizeof(out), &written, nullptr)) break;
                continue;
            }
            if (cmd.type == NV_EXIT) {
                dispatch_(cmd);
                break;
            }
            dispatch_(cmd);
        }
        DisconnectNamedPipe(pipe_);
        client_attached_.store(false, std::memory_order_release);
        last_client_ms_.store(GetTickCount64(), std::memory_order_release);
        NV_LOG_INFO(L"client disconnected; re-listening");
    }
}

bool PipeServer::send_one_shot(const NvCmd& cmd, NvStats* reply) {
    HANDLE h = CreateFileW(kPipeName, GENERIC_READ | GENERIC_WRITE, 0, nullptr,
                           OPEN_EXISTING, 0, nullptr);
    if (h == INVALID_HANDLE_VALUE) return false;
    DWORD mode = PIPE_READMODE_MESSAGE;
    SetNamedPipeHandleState(h, &mode, nullptr, nullptr);
    DWORD written = 0;
    bool ok = WriteFile(h, &cmd, sizeof(cmd), &written, nullptr) && written == sizeof(cmd);
    if (ok && reply) {
        DWORD got = 0;
        ReadFile(h, reply, sizeof(*reply), &got, nullptr);
    }
    CloseHandle(h);
    return ok;
}
