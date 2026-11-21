#pragma once
#include <windows.h>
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

private:
    void run();

    static DWORD WINAPI thread_entry(LPVOID self);
    Dispatcher dispatch_ = nullptr;
    HANDLE pipe_ = INVALID_HANDLE_VALUE;
    HANDLE thread_ = nullptr;
    volatile bool running_ = false;
    CRITICAL_SECTION stats_lock_;
    NvStats stats_{};
};
