#pragma once
#include <windows.h>
#include <atomic>
#include "nvdesk_abi.h"

// Named pipe server: \\.\pipe\nvdesk-engine
// Fixed-size NvCmd in / NvStats out (message mode). Single client (the Rust
// shell). The pipe thread never touches D3D — commands are marshalled to the
// main window via PostMessage, stats are read from an atomic snapshot.
class PipeServer {
public:
    using Dispatcher = void (*)(const NvCmd& cmd);

    bool start(Dispatcher dispatch);
    void stop();
    void publish_stats(const NvStats& stats);  // thread-safe snapshot update

    static bool send_one_shot(const NvCmd& cmd, NvStats* reply);  // client helper (scripts/tests)

    /// True while a client holds the pipe open. The daemon is the only
    /// legitimate client, so the engine is an orphan whenever this is false.
    bool client_attached() const { return client_attached_.load(std::memory_order_acquire); }

    /// Milliseconds since the pipe last had a client (or since boot when it
    /// never had one). Only meaningful while `client_attached()` is false.
    ULONGLONG idle_ms() const;

private:
    void run();

    static DWORD WINAPI thread_entry(LPVOID self);
    Dispatcher dispatch_ = nullptr;
    HANDLE pipe_ = INVALID_HANDLE_VALUE;
    HANDLE thread_ = nullptr;
    volatile bool running_ = false;
    CRITICAL_SECTION stats_lock_;
    NvStats stats_{};
    // Client bookkeeping for the orphan watchdog (Engine::on_timer_tick).
    std::atomic<bool> client_attached_{false};
    std::atomic<ULONGLONG> last_client_ms_{0};  // GetTickCount64 at the last attach/detach
};
