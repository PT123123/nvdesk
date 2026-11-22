// wallpaper-engine.exe — the nvdesk C++ engine.
//
// Owns the desktop window and the single D3D11/DComp tree while *video mode*
// is active. The Rust shell (aura daemon) drives it over the named pipe; when
// image/shader mode owns the desktop, the shell sends NV_SET_MEDIA{path=""}
// and this process unhooks and idles (see docs/adr/0001-architecture.md).
//
// Threading:
//   main thread   — message loop, timers, desktop mount/watchdog, pipe dispatch
//   render thread — D3D11/DComp init, media/image players, present cadence
//   pipe thread   — blocking ConnectNamedPipe/ReadFile, marshals via PostMessage
#include <windows.h>
#include <windowsx.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <d2d1_1.h>
#include <dcomp.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfmediaengine.h>
#include <psapi.h>
#include <shellapi.h>
#include <shlwapi.h>
#include <wtsapi32.h>
#include <wrl/client.h>
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdio>
#include <cwctype>
#include <deque>
#include <string>

namespace wrl = Microsoft::WRL;

#include "nvdesk_abi.h"
#include "log.h"
#include "config.h"
#include "desktop_host.h"
#include "dcomp_tree.h"
#include "media_player.h"
#include "image_player.h"
#include "power_policy.h"
#include "pipe_server.h"

static const wchar_t* kEngineMutex = L"Local\\nvdesk-engine";
static const wchar_t* kExitEvent = L"Local\\nvdesk-engine-exit";
static const wchar_t* kWindowClass = L"nvdesk_engine_window";
static const UINT kMsgCmd = WM_APP + 3;  // pipe cmd marshalled to the main thread
static UINT g_msgTaskbarCreated = 0;

enum MediaMode { MEDIA_NONE = 0, MEDIA_VIDEO, MEDIA_IMAGE, MEDIA_DEMO };

static MediaMode mode_for_path(const std::wstring& path) {
    if (path.empty()) return MEDIA_NONE;
    const wchar_t* ext = PathFindExtensionW(path.c_str());
    if (!ext || !*ext) return MEDIA_VIDEO;
    std::wstring e = ext;
    for (auto& c : e) c = static_cast<wchar_t>(towlower(c));
    if (e == L".mp4" || e == L".mkv" || e == L".webm" || e == L".mov" || e == L".avi" ||
        e == L".m4v" || e == L".ts" || e == L".wmv")
        return MEDIA_VIDEO;
    return MEDIA_IMAGE;  // gif/jpg/png/webp/bmp via WIC
}

// ---------------------------------------------------------------------------
// media engine event sink

class EngineNotify : public IMFMediaEngineNotify {
public:
    std::atomic<ULONG> ref_{1};
    std::atomic<bool> can_play{false};
    std::atomic<bool> ended{false};
    std::atomic<bool> error{false};

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** out) override {
        if (!out) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IMFMediaEngineNotify) {
            AddRef();
            *out = static_cast<IMFMediaEngineNotify*>(this);
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return ref_.fetch_add(1) + 1; }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG r = ref_.fetch_sub(1) - 1;
        if (r == 0) delete this;
        return r;
    }
    HRESULT STDMETHODCALLTYPE EventNotify(DWORD event, DWORD_PTR param1, DWORD param2) override {
        (void)param1;
        (void)param2;
        switch (event) {
            case MF_MEDIA_ENGINE_EVENT_CANPLAY:
            case MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA:
                can_play.store(true);
                break;
            case MF_MEDIA_ENGINE_EVENT_ENDED:
                ended.store(true);
                break;
            case MF_MEDIA_ENGINE_EVENT_ERROR:
                error.store(true);
                break;
            default:
                break;
        }
        return S_OK;
    }
};

// ---------------------------------------------------------------------------
// shared state

struct EngineCore {
    std::atomic<uint32_t> pause_mask{0};
    std::atomic<ULONGLONG> present_frames{0};
    std::atomic<uint32_t> dropped{0};
    std::atomic<bool> running{true};
    std::atomic<int> mode{MEDIA_NONE};
    std::atomic<bool> manual_pause{false};

    CRITICAL_SECTION q_lock{};
    std::deque<NvCmd> queue;

    // lyrics (render thread reads; written only through the command queue)
    std::wstring lyric_current;
    std::wstring lyric_next;
    ULONGLONG lyric_feed_time = 0;
    int lyric_fade_ms = 300;
    int lyric_fade_bucket = -1;

    // config mirrors (written via command queue on the render thread)
    int volume_permille = 0;
    bool muted = true;
    bool loop_media = true;
    bool clock_enabled = false;
    int clock_align = NV_ALIGN_TOP_RIGHT;
    int clock_scale = 1000;
    bool lyrics_enabled = false;
    int lyrics_align = NV_ALIGN_BOTTOM_CENTER;
    int lyrics_scale = 1000;

    // Generic text widget slots (kind NV_WIDGET_TEXT..NV_WIDGET_LAST_GENERIC →
    // index 0..NVDESK_TEXT_SLOT_COUNT-1), fed via NV_TEXT_FEED. All writes go
    // through the command queue.
    struct TextSlot {
        bool enabled = false;
        int align = NV_ALIGN_TOP_LEFT;
        int scale = 1000;
        int monitor = 0;
        std::wstring content;
        bool dirty = false;
    };
    static const int TEXT_SLOT_COUNT = NVDESK_TEXT_SLOT_COUNT;
    TextSlot text_slot[TEXT_SLOT_COUNT];

    // Organizer boxes (staging filled by NV_BOX_META/ITEM, swapped on COMMIT).
    struct BoxInfo {
        std::wstring title;
        int monitor = 0;
        int x = 0, y = 0, w = 0, h = 0;
        uint32_t accent = 0;
        std::vector<std::wstring> items;
    };
    std::vector<BoxInfo> boxes_staging;
    std::vector<BoxInfo> boxes_live;
    bool boxes_dirty = false;
    int hover_box = -1;
    int hover_item = -1;

    // display anchor per widget: 0 = whole virtual screen, 1..N = monitor
    int clock_monitor = 0;
    int lyrics_monitor = 0;

    // set by the command queue when a widget must repaint immediately
    bool clock_dirty = false;

    static int text_slot_index(uint32_t kind) {
        if (kind < NV_WIDGET_TEXT || kind > NV_WIDGET_LAST_GENERIC) kind = NV_WIDGET_TEXT;
        return int(kind) - int(NV_WIDGET_TEXT);
    }
};

// ---------------------------------------------------------------------------
// demo gradient painter (D2D, used when no media is set — mount validation)

struct DemoPaint {
    ULONGLONG now;
};

static void demo_painter(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
    auto* p = static_cast<DemoPaint*>(user);
    static ID2D1RadialGradientBrush* brush = nullptr;  // render-thread only
    static D2D1_SIZE_F brush_size = {0, 0};

    if (!brush || brush_size.width != size.width || brush_size.height != size.height) {
        if (brush) brush->Release();
        brush = nullptr;
        D2D1_GRADIENT_STOP stops[3] = {
            {0.f, D2D1_COLOR_F{0.95f, 0.45f, 0.25f, 1.f}},
            {0.55f, D2D1_COLOR_F{0.30f, 0.75f, 0.85f, 1.f}},
            {1.f, D2D1_COLOR_F{0.45f, 0.30f, 0.85f, 1.f}},
        };
        wrl::ComPtr<ID2D1GradientStopCollection> coll;
        ctx->CreateGradientStopCollection(stops, 3, coll.GetAddressOf());
        if (!coll) return;
        D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES rb{};
        rb.center = D2D1_POINT_2F{size.width / 2, size.height / 2};
        rb.gradientOriginOffset = D2D1_POINT_2F{0, 0};
        rb.radiusX = size.width * 0.9f;
        rb.radiusY = size.height * 0.9f;
        D2D1_BRUSH_PROPERTIES bp = {1.f,
                                    D2D1_MATRIX_3X2_F{1, 0, 0, 1, 0, 0}};
        ctx->CreateRadialGradientBrush(rb, bp, coll.Get(), &brush);
        brush_size = size;
    }
    if (!brush) return;
    // slow orbit of the gradient center — proves the desktop layer is alive
    float t = (p->now % 12000) / 12000.f * 6.2831853f;
    brush->SetCenter(D2D1_POINT_2F{size.width / 2 + size.width * 0.18f * sinf(t),
                                   size.height / 2 + size.height * 0.18f * cosf(t * 1.3f)});
    ctx->BeginDraw();
    ctx->Clear(D2D1_COLOR_F{0.12f, 0.14f, 0.22f, 1.f});
    ctx->FillRectangle(D2D1_RECT_F{0, 0, size.width, size.height}, brush);
    ctx->EndDraw();
}

// ---------------------------------------------------------------------------
// the engine application

class Engine {
public:
    static Engine& instance() {
        static Engine e;
        return e;
    }

    HWND window() const { return window_; }
    EngineCore& core() { return core_; }
    PowerPolicy& power() { return power_; }
    DesktopHost& host() { return host_; }
    EngineConfig& config() { return config_; }

    bool boot(bool demo, bool hidden) {
        nvlog::init();
        config_ = EngineConfig::load();
        demo_ = demo;
        hidden_ = hidden;
        if (demo) config_.path.clear();

        mutex_ = CreateMutexW(nullptr, TRUE, kEngineMutex);
        if (mutex_ && GetLastError() == ERROR_ALREADY_EXISTS) {
            NV_LOG_WARN(L"another engine instance owns %s; exiting", kEngineMutex);
            return false;
        }
        g_msgTaskbarCreated = RegisterWindowMessageW(L"TaskbarCreated");

        WNDCLASSEXW wc{sizeof(wc)};
        wc.lpfnWndProc = wnd_proc;
        wc.hInstance = hinstance_;
        wc.lpszClassName = kWindowClass;
        RegisterClassExW(&wc);

        window_ = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, kWindowClass,
                                  L"nvdesk-engine", WS_POPUP, 0, 0, 100, 100, nullptr,
                                  nullptr, hinstance_, nullptr);
        if (!window_) {
            NV_LOG_ERR(L"CreateWindowEx failed win32=%lu", GetLastError());
            return false;
        }
        InitializeCriticalSection(&core_.q_lock);

        exit_watch_ = CreateEventW(nullptr, TRUE, FALSE, kExitEvent);
        wait_thread_ = CreateThread(nullptr, 0, exit_watch_entry, this, 0, nullptr);

        // Resolve the desktop topology FIRST: the DComp target's topmost flag
        // (raised desktop) must be known when the render thread initializes.
        if (!host_.preflight()) {
            NV_LOG_WARN(L"desktop preflight failed (explorer not running?); "
                        L"the watchdog will retry mounting");
        }

        // Render thread owns the D3D device and creates the DComp target for
        // our HWND; mounting (SetParent) happens on this thread afterwards.
        render_thread_ = CreateThread(nullptr, 0, render_entry, this, 0, nullptr);
        for (int i = 0; i < 300 && !tree_ready_.load(); ++i) Sleep(10);
        if (!tree_ready_.load()) {
            NV_LOG_ERR(L"render init timed out");
            return false;
        }

        power_.init(window_, PowerPolicy::Settings{
                                    config_.pause_fullscreen != 0, config_.pause_lock != 0,
                                    config_.pause_monitor_off != 0, config_.pause_battery != 0,
                                    config_.pause_remote != 0});

        if (!hidden && !host_.mount(window_)) {
            NV_LOG_ERR(L"desktop mount failed");
            // keep running: the watchdog will retry every 2s
        }
        if (!config_.path.empty() || demo_) {
            // Queue (never call apply_media directly from this thread): the
            // media objects live on the render thread.
            NvCmd cmd{};
            cmd.ver = NVDESK_ABI_VERSION;
            cmd.type = NV_SET_MEDIA;
            wcscpy_s(cmd.path, config_.path.c_str());
            cmd.a[1] = config_.muted;
            cmd.a[2] = config_.volume_permille;
            if (config_.path.empty()) {
                // --demo boot: empty path means the demo gradient, NOT detach.
                cmd.flags = NV_SET_MEDIA_FLAGS_DEMO;
            }
            push(cmd);
        }

        if (!pipe_.start([](const NvCmd& c) { Engine::instance().handle_command(c); })) {
            NV_LOG_ERR(L"pipe server failed to start");
            return false;
        }
        {
            // Seed the stats so a query that arrives before the first 1s
            // timer tick sees the real topology (the daemon hides icons and
            // arms its desktop menu based on it, immediately after connect).
            NvStats seed{};
            seed.ver = NVDESK_ABI_VERSION;
            seed.hooked = (!hidden_ && host_.is_attached(window_)) ? 1u : 0u;
            seed.topology = hidden_ ? NV_TOPOLOGY_NONE : host_.topology();
            pipe_.publish_stats(seed);
        }
        SetTimer(window_, 1, 1000, nullptr);
        NV_LOG_INFO(L"engine booted (demo=%d hidden=%d)", demo_ ? 1 : 0, hidden_ ? 1 : 0);
        return true;
    }

    void shutdown() {
        core_.running.store(false);
        if (window_) KillTimer(window_, 1);
        pipe_.stop();
        power_.shutdown();
        host_.unmount(window_);
        if (render_thread_) {
            WaitForSingleObject(render_thread_, 3000);
            CloseHandle(render_thread_);
            render_thread_ = nullptr;
        }
        if (wait_thread_) {
            CloseHandle(wait_thread_);
            wait_thread_ = nullptr;
        }
        if (exit_watch_) CloseHandle(exit_watch_);
        DeleteCriticalSection(&core_.q_lock);
        if (mutex_) {
            ReleaseMutex(mutex_);
            CloseHandle(mutex_);
        }
        NV_LOG_INFO(L"engine shutdown complete");
    }

    void handle_command(const NvCmd& cmd) {
        switch (cmd.type) {
            case NV_EXIT:
                NV_LOG_INFO(L"NV_EXIT received");
                PostMessageW(window_, WM_CLOSE, 0, 0);
                return;
            case NV_REHOOK:
                host_.mount(window_);
                return;
            case NV_SET_MEDIA: {
                std::wstring path = cmd.path;
                bool demo_requested = (cmd.flags & NV_SET_MEDIA_FLAGS_DEMO) != 0;
                bool overlay_requested = (cmd.flags & NV_SET_MEDIA_FLAGS_OVERLAY) != 0;
                config_.path = demo_requested ? L"" : path;
                if (!path.empty()) {
                    int vol = cmd.a[2] >= 0 && cmd.a[2] <= 1000 ? cmd.a[2] : config_.volume_permille;
                    config_.volume_permille = vol;
                    config_.muted = cmd.a[1] != 0;
                }
                config_.save();
                if (path.empty() && !demo_requested && !overlay_requested) {
                    set_hidden(true);
                    NvCmd hide = cmd;
                    hide.type = NV_SET_MEDIA;
                    push(hide);
                    return;
                }
                if (hidden_) set_hidden(false);
                push(cmd);
                return;
            }
            case NV_SET_VOLUME:
                config_.volume_permille = cmd.a[0];
                config_.save();
                push(cmd);
                return;
            case NV_WIDGET_UPSERT: {
                bool enabled = cmd.a[1] != 0;
                if (cmd.a[0] == NV_WIDGET_CLOCK) {
                    config_.clock_enabled = enabled ? 1 : 0;
                    config_.clock_align = cmd.a[2];
                    config_.clock_scale_ppm = cmd.rgba ? cmd.rgba : 1000;
                    config_.clock_monitor = (int)cmd.monitor;
                } else if (cmd.a[0] == NV_WIDGET_LYRICS) {
                    config_.lyrics_enabled = enabled ? 1 : 0;
                    config_.lyrics_align = cmd.a[2];
                    config_.lyrics_scale_ppm = cmd.rgba ? cmd.rgba : 1000;
                    config_.lyrics_monitor = (int)cmd.monitor;
                } else if (cmd.a[0] >= NV_WIDGET_TEXT && cmd.a[0] <= NV_WIDGET_LAST_GENERIC) {
                    // per-slot persistence: text_*/sysmon_*/note_*/calendar_*/…
                    // key order mirrors NvWidgetKind order (see nvdesk_abi.h).
                    const wchar_t* keys[NVDESK_TEXT_SLOT_COUNT] = {
                        L"text", L"sysmon", L"note", L"calendar", L"network",
                        L"disk", L"uptime", L"countdown", L"battery", L"stocks",
                        L"proctop"};
                    const wchar_t* k = keys[EngineCore::text_slot_index(cmd.a[0])];
                    wchar_t key[64];
                    swprintf_s(key, L"%s_enabled", k);
                    WritePrivateProfileStringW(L"widgets", key, enabled ? L"1" : L"0",
                                               config_.ini_path().c_str());
                    swprintf_s(key, L"%s_align", k);
                    WritePrivateProfileStringW(L"widgets", key, std::to_wstring(cmd.a[2]).c_str(),
                                               config_.ini_path().c_str());
                    swprintf_s(key, L"%s_scale_ppm", k);
                    WritePrivateProfileStringW(L"widgets", key,
                                               std::to_wstring(cmd.rgba ? cmd.rgba : 1000).c_str(),
                                               config_.ini_path().c_str());
                    swprintf_s(key, L"%s_monitor", k);
                    WritePrivateProfileStringW(L"widgets", key, std::to_wstring(cmd.monitor).c_str(),
                                               config_.ini_path().c_str());
                }
                config_.save();
                push(cmd);
                return;
            }
            case NV_PAUSE:
                core_.manual_pause.store(true);
                return;
            case NV_RESUME:
                core_.manual_pause.store(false);
                return;
            case NV_LYRIC_FEED:
            case NV_LYRIC_NEXT:
            case NV_LYRIC_CLEAR:
            case NV_TEXT_FEED:
            case NV_BOX_BEGIN:
            case NV_BOX_META:
            case NV_BOX_ITEM:
            case NV_BOX_COMMIT:
            case NV_BOX_HOVER:
                push(cmd);
                return;
            default:
                NV_LOG_WARN(L"unknown cmd type=%u", cmd.type);
                return;
        }
    }

    void set_hidden(bool hidden) {
        if (hidden_ == hidden) return;
        hidden_ = hidden;
        if (hidden) {
            host_.unmount(window_);
            NV_LOG_INFO(L"desktop unhooked (another mode owns it)");
        } else {
            host_.mount(window_);
        }
    }

    void on_timer_tick() {
        // 2s-equivalent watchdog (folded into the 1s tick)
        if (!hidden_ && core_.mode.load() != MEDIA_NONE && !host_.is_attached(window_)) {
            NV_LOG_WARN(L"desktop attach lost; remounting");
            host_.mount(window_);
        }
        publish_stats();
    }

private:
    Engine() = default;
    Engine(const Engine&) = delete;

    static DWORD WINAPI render_entry(LPVOID self) {
        static_cast<Engine*>(self)->render_loop();
        return 0;
    }

    static DWORD WINAPI exit_watch_entry(LPVOID self) {
        auto* e = static_cast<Engine*>(self);
        if (e->exit_watch_) {
            WaitForSingleObject(e->exit_watch_, INFINITE);
            PostMessageW(e->window_, WM_CLOSE, 0, 0);
        }
        return 0;
    }

    void push(const NvCmd& cmd) {
        EnterCriticalSection(&core_.q_lock);
        core_.queue.push_back(cmd);
        LeaveCriticalSection(&core_.q_lock);
    }

    void drain_commands() {
        for (;;) {
            NvCmd cmd{};
            {
                EnterCriticalSection(&core_.q_lock);
                if (core_.queue.empty()) {
                    LeaveCriticalSection(&core_.q_lock);
                    return;
                }
                cmd = core_.queue.front();
                core_.queue.pop_front();
                LeaveCriticalSection(&core_.q_lock);
            }
            apply_command(cmd);
        }
    }

    void apply_command(const NvCmd& cmd) {
        switch (cmd.type) {
            case NV_SET_MEDIA:
                apply_media(cmd);
                return;
            case NV_SET_VOLUME:
                core_.volume_permille = cmd.a[0];
                media_.set_volume(float(cmd.a[0]));
                return;
            case NV_WIDGET_UPSERT:
                if (cmd.a[0] == NV_WIDGET_CLOCK) {
                    core_.clock_enabled = cmd.a[1] != 0;
                    core_.clock_align = cmd.a[2];
                    core_.clock_scale = cmd.rgba ? (int)cmd.rgba : 1000;
                    core_.clock_monitor = (int)cmd.monitor;
                    core_.clock_dirty = true;  // re-anchor now
                } else if (cmd.a[0] == NV_WIDGET_LYRICS) {
                    core_.lyrics_enabled = cmd.a[1] != 0;
                    core_.lyrics_align = cmd.a[2];
                    core_.lyrics_scale = cmd.rgba ? (int)cmd.rgba : 1000;
                    core_.lyrics_monitor = (int)cmd.monitor;
                    core_.lyric_fade_bucket = -1;
                } else if (cmd.a[0] >= NV_WIDGET_TEXT && cmd.a[0] <= NV_WIDGET_LAST_GENERIC) {
                    auto& slot = core_.text_slot[EngineCore::text_slot_index(cmd.a[0])];
                    slot.enabled = cmd.a[1] != 0;
                    slot.align = cmd.a[2];
                    slot.scale = cmd.rgba ? (int)cmd.rgba : 1000;
                    slot.monitor = (int)cmd.monitor;
                    slot.dirty = true;
                    if (!slot.enabled) {
                        slot.content.clear();
                        tree_.clear_text_widget(EngineCore::text_slot_index(cmd.a[0]));
                        tree_.commit();
                    }
                }
                return;
            case NV_TEXT_FEED: {
                int idx = EngineCore::text_slot_index((uint32_t)cmd.a[0]);
                auto& slot = core_.text_slot[idx];
                slot.content = cmd.path;
                slot.dirty = true;
                return;
            }
            case NV_LYRIC_FEED:
                core_.lyric_current = cmd.path;
                core_.lyric_feed_time = GetTickCount64();
                core_.lyric_fade_ms = cmd.a[0] > 0 ? cmd.a[0] : 300;
                core_.lyric_fade_bucket = -1;  // force repaint
                return;
            case NV_LYRIC_NEXT:
                core_.lyric_next = cmd.path;
                if (core_.lyric_next.empty()) {
                    // Empty preview: also wipe the surface pixels, not just the
                    // cached string (the render loop only redraws when
                    // lyric_next is non-empty).
                    tree_.clear_lyric_next();
                    tree_.commit();
                }
                return;
            case NV_LYRIC_CLEAR:
                core_.lyric_current.clear();
                core_.lyric_next.clear();
                tree_.clear_lyrics();
                tree_.commit();
                return;
            case NV_BOX_BEGIN:
                core_.boxes_staging.clear();
                return;
            case NV_BOX_META: {
                EngineCore::BoxInfo box;
                box.title = cmd.path;
                box.monitor = (int)cmd.monitor;
                box.x = cmd.a[0];
                box.y = cmd.a[1];
                box.w = cmd.a[2];
                box.h = cmd.a[3];
                box.accent = cmd.rgba;
                core_.boxes_staging.push_back(std::move(box));
                return;
            }
            case NV_BOX_ITEM:
                if (!core_.boxes_staging.empty()) {
                    core_.boxes_staging.back().items.push_back(cmd.path);
                }
                return;
            case NV_BOX_COMMIT:
                core_.boxes_live = std::move(core_.boxes_staging);
                core_.boxes_staging.clear();
                core_.boxes_dirty = true;
                return;
            case NV_BOX_HOVER:
                core_.hover_box = cmd.a[0];
                core_.hover_item = cmd.a[1];
                core_.boxes_dirty = true;
                return;
            default:
                return;
        }
    }

    void apply_media(const NvCmd& cmd) {
        std::wstring path = cmd.path;
        bool demo_requested = (cmd.flags & NV_SET_MEDIA_FLAGS_DEMO) != 0;
        MediaMode mode = (demo_ || demo_requested) ? MEDIA_DEMO : mode_for_path(path);
        core_.mode.store(mode);
        overlay_ready_ = false;
        notify_->can_play.store(false);
        notify_->ended.store(false);
        notify_->error.store(false);

        if (mode == MEDIA_VIDEO) {
            image_.close();
            tree_.show_media_surface(false);
            tree_.ensure_video_swapchain();
            if (media_.open(path)) {
                media_.set_loop(core_.loop_media);
                media_.set_volume(core_.muted ? 0.f : float(core_.volume_permille));
                media_.set_muted(core_.muted);
                video_open_tick_ = GetTickCount64();
                video_got_frame_ = false;
                NV_LOG_INFO(L"video opened: %s", path.c_str());
            } else {
                NV_LOG_ERR(L"video open failed: %s — falling back to demo", path.c_str());
                tree_.show_media_surface(true);
                core_.mode.store(MEDIA_DEMO);
            }
        } else if (mode == MEDIA_IMAGE) {
            media_.close();
            tree_.release_video_swapchain();
            if (image_.open(tree_.d2d(), path)) {
                tree_.show_media_surface(true);
                paint_media_surface();  // first frame
                tree_.commit();
            } else {
                NV_LOG_ERR(L"image open failed: %s", path.c_str());
                tree_.show_media_surface(false);
                core_.mode.store(MEDIA_NONE);
            }
        } else if (mode == MEDIA_DEMO) {
            media_.close();
            image_.close();
            tree_.show_media_surface(true);
        } else {  // MEDIA_NONE: release everything, keep the process resident
            media_.close();
            image_.close();
            tree_.show_media_surface(false);
            tree_.release_video_swapchain();
        }
    }

    // Never leave the raised band black: retire the failed video session and
    // show the demo gradient until the next NV_SET_MEDIA.
    void fall_back_to_demo(const wchar_t* why) {
        NV_LOG_WARN(L"%s; falling back to the demo gradient", why);
        media_.close();
        notify_->error.store(false);
        core_.mode.store(MEDIA_DEMO);
        tree_.release_video_swapchain();
        tree_.show_media_surface(true);
        video_got_frame_ = false;
    }

    void paint_media_surface() {
        int mode = core_.mode.load();
        if (mode == MEDIA_DEMO) {
            DemoPaint p{GetTickCount64()};
            tree_.begin_media_surface_paint(demo_painter, &p);
        } else if (mode == MEDIA_IMAGE && image_.valid()) {
            paint_media_frame();
        }
    }

    struct ImagePaintCtx {
        ImagePlayer* player;
    };

    static void image_painter(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
        auto* p = static_cast<ImagePaintCtx*>(user);
        ID2D1Bitmap* bmp = p->player->current_frame();
        if (!bmp) return;
        D2D1_RECT_F dst = p->player->fit_rect(size.width, size.height);
        ctx->BeginDraw();
        ctx->Clear(D2D1_COLOR_F{0, 0, 0, 1});  // letterbox black
        ctx->DrawBitmap(bmp, dst, 1.f, D2D1_INTERPOLATION_MODE_LINEAR);
        ctx->EndDraw();
    }

    void paint_media_frame() {
        ImagePaintCtx p{&image_};
        tree_.begin_media_surface_paint(image_painter, &p);
    }

    void render_loop() {
        // The DComp tree is sized to the WINDOW's client area, not the virtual
        // screen: the desktop window is a child of Progman and cannot paint
        // outside it, and huge DComp surfaces exceed D2D's per-device bitmap
        // limits (measured: 6976x2176 fails E_INVALIDARG, 32x32 fine).
        RECT crc{};
        GetClientRect(window_, &crc);
        int vw = crc.right;
        int vh = crc.bottom;
        if (vw <= 0 || vh <= 0) { vw = 1920; vh = 1080; }

        notify_ = new EngineNotify();
        if (!tree_.init(window_, vw, vh)) {
            NV_LOG_ERR(L"DCompTree init failed; render thread exiting");
            tree_ready_.store(false);
            core_.running.store(false);
            return;
        }
        // The MF DXGI manager wraps OUR device so TransferVideoFrame lands in
        // the same swapchain the DComp tree presents (zero-copy, report §8.3).
        wrl::ComPtr<IMFDXGIDeviceManager> mgr;
        UINT token = 0;
        if (SUCCEEDED(MFCreateDXGIDeviceManager(&token, mgr.GetAddressOf()))) {
            mgr->ResetDevice(tree_.d3d(), token);
            media_.init(mgr.Get(), notify_);
        } else {
            NV_LOG_ERR(L"MFCreateDXGIDeviceManager failed");
        }
        tree_ready_.store(true);

        ULONGLONG last_demo_paint = 0;
        ULONGLONG last_clock_minute = (ULONGLONG)-1;
        const void* last_image_frame = nullptr;

        // Monitor rects in SCREEN coordinates, translated to window-local
        // coordinates on use (the window covers the Progman parent's client
        // area, whose screen origin is the window's own origin — not the
        // virtual screen's). Used for per-widget display anchoring.
        std::vector<RECT> monitor_rects;
        auto refresh_monitors = [&]() {
            monitor_rects.clear();
            EnumDisplayMonitors(
                nullptr, nullptr,
                [](HMONITOR, HDC, LPRECT rc, LPARAM lp) -> BOOL {
                    auto* v = reinterpret_cast<std::vector<RECT>*>(lp);
                    v->push_back(RECT{rc->left, rc->top, rc->right, rc->bottom});
                    return TRUE;
                },
                reinterpret_cast<LPARAM>(&monitor_rects));
        };
        refresh_monitors();
        auto anchor_for = [&](int monitor_id) -> RECT {
            RECT wr{};
            GetWindowRect(window_, &wr);
            if (monitor_id <= 0 || monitor_id > (int)monitor_rects.size()) {
                // whole-window fallback: the anchor is the window itself
                return RECT{0, 0, vw, vh};
            }
            const RECT& mr = monitor_rects[monitor_id - 1];
            return RECT{mr.left - wr.left, mr.top - wr.top, mr.right - wr.left,
                        mr.bottom - wr.top};
        };

        while (core_.running.load()) {
            drain_commands();

            // --- display geometry: follow resolution/monitor changes ------
            // Poll the window's own client area (the desktop window tracks the
            // Progman parent via size_to_desktop, and a child cannot paint
            // outside its parent — the virtual screen rect is irrelevant here).
            if (!tree_.target_attached() && host_.is_attached(window_)) {
                // The DComp target must be created after the window is
                // positioned and shown (see dcomp_tree.cpp attach_target).
                // Raised desktop: topmost=TRUE (the only composing slot).
                tree_.attach_target(host_.topology() == NV_TOPOLOGY_LAYERED);
                last_clock_minute = (ULONGLONG)-1;
                core_.lyric_fade_bucket = -1;
                for (auto& slot : core_.text_slot) slot.dirty = true;
                core_.boxes_dirty = true;
            }
            RECT crc2{};
            GetClientRect(window_, &crc2);
            int nw = crc2.right;
            int nh = crc2.bottom;
            if (nw > 0 && nh > 0 && (nw != vw || nh != vh)) {
                NV_LOG_INFO(L"display geometry changed %dx%d -> %dx%d", vw, vh, nw, nh);
                vw = nw;
                vh = nh;
                tree_.resize(vw, vh);
                // resize() recreates the media surface and drops the text
                // layers; restore visibility + repaint what is on screen now.
                int rmode = core_.mode.load();
                tree_.show_media_surface(rmode == MEDIA_DEMO || rmode == MEDIA_IMAGE);
                if (rmode == MEDIA_IMAGE && image_.valid()) paint_media_frame();
                refresh_monitors();                 // display topology may have changed
                last_clock_minute = (ULONGLONG)-1;  // force clock repaint
                core_.lyric_fade_bucket = -1;       // force lyric repaint
                for (auto& slot : core_.text_slot) slot.dirty = true;  // text widgets
                core_.boxes_dirty = true;           // force organizer boxes repaint
            }

            int mode = core_.mode.load();

            uint32_t pause = power_.evaluate();
            if (core_.manual_pause.load()) pause |= NV_PAUSE_MANUAL;
            if (hidden_) pause |= NV_PAUSE_HIDDEN;
            if (mode == MEDIA_NONE) pause |= NV_PAUSE_NOMEDIA;
            core_.pause_mask.store(pause);

            // "no media" is a state, not a pause: in overlay mode the engine
            // owns no wallpaper but still paints its widget layers over the
            // shell's own wallpaper. Only a hard pause (power / hidden /
            // manual) stops the loop.
            uint32_t hard_pause = pause & ~static_cast<uint32_t>(NV_PAUSE_NOMEDIA);
            if (hard_pause) {
                if (mode == MEDIA_VIDEO && media_.playing()) media_.pause();
                if (pause_started_ == 0) pause_started_ = GetTickCount64();
                // Report R3: free the presentation resources once the pause is
                // not transient (fullscreen games / lock screen last a while).
                if (GetTickCount64() - pause_started_ > 30000 && tree_has_swapchain()) {
                    tree_.release_video_swapchain();
                }
                Sleep(250);
                continue;
            }
            if (pause_started_ != 0) {
                pause_started_ = 0;
                if (mode == MEDIA_VIDEO && media_.ready()) {
                    tree_.ensure_video_swapchain();
                    media_.play();  // MF resumes from the paused position
                    if (!video_got_frame_) video_open_tick_ = GetTickCount64();
                }
            }

            if (mode == MEDIA_NONE) {
                // Overlay: the widget layers are the only content, and they
                // stay transparent so the shell wallpaper and the desktop
                // icons show through the band.
                if (!overlay_ready_) {
                    tree_.show_media_surface(false);
                    tree_.release_video_swapchain();
                    overlay_ready_ = true;
                    NV_LOG_INFO(L"overlay mode active (widget layers only)");
                }
                Sleep(50);
            } else if (mode == MEDIA_VIDEO && media_.ready()) {
                if (notify_->error.load()) {
                    fall_back_to_demo(L"media engine reported an error");
                    Sleep(15);
                } else if (!video_got_frame_ && GetTickCount64() - video_open_tick_ > 8000) {
                    // Opened but never decoded a frame (unsupported codec,
                    // broken container): black band → demo gradient.
                    fall_back_to_demo(L"video produced no frame within 8s");
                    Sleep(15);
                } else {
                    if (notify_->can_play.load() && !media_.playing()) {
                        media_.play();
                        notify_->can_play.store(false);
                    }
                    if (notify_->ended.load()) {
                        notify_->ended.store(false);
                        // SetLoop(TRUE) is the primary loop mechanism; this is the backup.
                        if (media_.ready()) {
                            media_.play();
                        }
                    }
                    if (media_.on_stream_tick()) {
                        RECT rc{0, 0, tree_.width(), tree_.height()};
                        if (media_.transfer_frame(tree_.back_buffer(), rc)) {
                            tree_.present_video(1);
                            core_.present_frames.fetch_add(1);
                            video_got_frame_ = true;
                        } else {
                            core_.dropped.fetch_add(1);
                        }
                    }
                    Sleep(6);
                }
            } else if (mode == MEDIA_IMAGE && image_.valid()) {
                const void* frame = image_.current_frame();
                if (frame != last_image_frame) {
                    last_image_frame = frame;
                    paint_media_frame();
                    tree_.commit();
                }
                Sleep(15);
            } else if (mode == MEDIA_DEMO) {
                ULONGLONG now = GetTickCount64();
                if (now - last_demo_paint >= 66) {  // 15 fps — full-desktop DComp
                    // recomposition is expensive; the demo blob does not need
                    // more and halving the rate halves the DWM input lag.
                    last_demo_paint = now;
                    paint_media_surface();
                    tree_.commit();
                }
                Sleep(15);
            } else {
                Sleep(250);
            }

            // --- widgets (redrawn only when their content changed) --------
            SYSTEMTIME st;
            GetLocalTime(&st);
            ULONGLONG minute = st.wHour * 60 + st.wMinute;
            if (core_.clock_enabled && (core_.clock_dirty || minute != last_clock_minute)) {
                last_clock_minute = minute;
                core_.clock_dirty = false;
                wchar_t buf[32];
                swprintf_s(buf, L"%02d:%02d", st.wHour, st.wMinute);
                RECT anchor = anchor_for(core_.clock_monitor);
                tree_.draw_clock(buf, core_.clock_align, core_.clock_scale / 1000.0, &anchor);
                tree_.commit();
            }
            if (core_.lyrics_enabled && !core_.lyric_current.empty()) {
                ULONGLONG dt = GetTickCount64() - core_.lyric_feed_time;
                float alpha = core_.lyric_fade_ms <= 0
                                  ? 1.f
                                  : std::min(1.f, float(dt) / float(core_.lyric_fade_ms));
                int bucket = int(alpha * 15.999f);
                if (bucket != core_.lyric_fade_bucket) {
                    core_.lyric_fade_bucket = bucket;
                    RECT anchor = anchor_for(core_.lyrics_monitor);
                    tree_.draw_lyric_current(core_.lyric_current.c_str(), alpha,
                                             core_.lyrics_align, core_.lyrics_scale / 1000.0,
                                             &anchor);
                    if (!core_.lyric_next.empty()) {
                        tree_.draw_lyric_next(core_.lyric_next.c_str(), core_.lyrics_align,
                                              core_.lyrics_scale / 1000.0, &anchor);
                    }
                    tree_.commit();
                }
            }
            for (int i = 0; i < EngineCore::TEXT_SLOT_COUNT; ++i) {
                auto& slot = core_.text_slot[i];
                if (slot.enabled && slot.dirty) {
                    slot.dirty = false;
                    if (slot.content.empty()) {
                        tree_.clear_text_widget(i);
                    } else {
                        RECT anchor = anchor_for(slot.monitor);
                        tree_.draw_text_widget(i, slot.content.c_str(), slot.align,
                                               slot.scale / 1000.0, &anchor);
                    }
                    tree_.commit();
                }
            }
            if (core_.boxes_dirty) {
                core_.boxes_dirty = false;
                // monitor-local rects → window-local (boxes anchor to one
                // display; engine window origin ≠ virtual-screen origin)
                RECT wr{};
                GetWindowRect(window_, &wr);
                std::vector<DCompTree::BoxRender> render;
                render.reserve(core_.boxes_live.size());
                for (const auto& box : core_.boxes_live) {
                    DCompTree::BoxRender rb;
                    rb.title = box.title;
                    rb.accent = D2D1_COLOR_F{
                        float((box.accent >> 24) & 0xFF) / 255.f,
                        float((box.accent >> 16) & 0xFF) / 255.f,
                        float((box.accent >> 8) & 0xFF) / 255.f,
                        float(box.accent & 0xFF) / 255.f};
                    int ox = 0, oy = 0;
                    if (box.monitor > 0 && box.monitor <= (int)monitor_rects.size()) {
                        const RECT& mr = monitor_rects[box.monitor - 1];
                        ox = mr.left - wr.left;
                        oy = mr.top - wr.top;
                    }
                    rb.x = float(ox + box.x);
                    rb.y = float(oy + box.y);
                    rb.w = float(box.w);
                    rb.h = float(box.h);
                    rb.paths = box.items;
                    render.push_back(std::move(rb));
                }
                tree_.set_boxes(render, core_.hover_box, core_.hover_item);
            }
        }

        media_.shutdown();
        tree_.shutdown();
        if (notify_) {
            notify_->Release();
            notify_ = nullptr;
        }
    }

    bool tree_has_swapchain() {
        // cheap proxy: the video visual content is nulled when released
        return tree_.video_swapchain_alive();
    }

    void publish_stats() {
        NvStats s{};
        s.ver = NVDESK_ABI_VERSION;
        s.hooked = (!hidden_ && host_.is_attached(window_)) ? 1 : 0;
        s.topology = hidden_ ? NV_TOPOLOGY_NONE : host_.topology();
        ULONGLONG now = GetTickCount64();
        if (last_fps_time_ != 0) {
            ULONGLONG dt = now - last_fps_time_;
            if (dt > 0) {
                fps_ = uint32_t((core_.present_frames.load() - last_present_count_) * 1000 / dt);
            }
        }
        last_present_count_ = core_.present_frames.load();
        last_fps_time_ = now;
        s.fps = fps_;
        s.frames = core_.present_frames.load();
        s.dropped = core_.dropped.load();
        s.paused = core_.pause_mask.load();

        FILETIME ftime{};
        ULARGE_INTEGER kernel{}, user{}, sys{};
        GetSystemTimeAsFileTime(&ftime);
        sys.LowPart = ftime.dwLowDateTime;
        sys.HighPart = ftime.dwHighDateTime;
        FILETIME fk{}, fu{}, fcs{}, fex{}, fct{};
        if (GetProcessTimes(GetCurrentProcess(), &fcs, &fex, &fk, &fu)) {
            kernel.LowPart = fk.dwLowDateTime;
            kernel.HighPart = fk.dwHighDateTime;
            user.LowPart = fu.dwLowDateTime;
            user.HighPart = fu.dwHighDateTime;
            if (last_cpu_time_ != 0) {
                ULONGLONG dt = sys.QuadPart - last_cpu_time_;
                ULONGLONG cpu = (kernel.QuadPart - last_kernel_) + (user.QuadPart - last_user_);
                if (dt > 0) {
                    s.cpu_permille = uint32_t(cpu * 1000 / dt);
                }
            }
            last_cpu_time_ = sys.QuadPart;
            last_kernel_ = kernel.QuadPart;
            last_user_ = user.QuadPart;
        }

        PROCESS_MEMORY_COUNTERS_EX pmc{sizeof(pmc)};
        if (GetProcessMemoryInfo(GetCurrentProcess(),
                                 reinterpret_cast<PROCESS_MEMORY_COUNTERS*>(&pmc), sizeof(pmc))) {
            s.priv_mb = uint32_t(pmc.PrivateUsage / (1024 * 1024));
        }

        int mode = core_.mode.load();
        switch (mode) {
            case MEDIA_VIDEO: s.media_kind = NV_MEDIA_VIDEO; wcscpy_s(s.decoder, L"mf"); break;
            case MEDIA_IMAGE:
                s.media_kind = image_.is_gif() ? NV_MEDIA_GIF : NV_MEDIA_IMAGE;
                wcscpy_s(s.decoder, L"wic");
                break;
            case MEDIA_DEMO: s.media_kind = NV_MEDIA_DEMO; wcscpy_s(s.decoder, L"demo"); break;
            default: s.media_kind = NV_MEDIA_NONE; s.decoder[0] = 0; break;
        }
        pipe_.publish_stats(s);
    }

    static LRESULT CALLBACK wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        Engine& e = instance();
        if (msg == g_msgTaskbarCreated) {
            // explorer restarted: the WorkerW tree is gone
            e.host_.mount(e.window_);
            return 0;
        }
        switch (msg) {
            case WM_TIMER:
                if (wp == 1) e.on_timer_tick();
                return 0;
            case kMsgCmd:
                if (auto* cmd = reinterpret_cast<NvCmd*>(lp)) {
                    e.handle_command(*cmd);
                    delete cmd;
                }
                return 0;
            case WM_WTSSESSION_CHANGE:
                if (wp == WTS_SESSION_LOCK) e.power().on_session_lock();
                if (wp == WTS_SESSION_UNLOCK) e.power().on_session_unlock();
                return 0;
            case WM_POWERBROADCAST:
                if (wp == PBT_POWERSETTINGCHANGE) {
                    auto* s = reinterpret_cast<POWERBROADCAST_SETTING*>(lp);
                    if (s && s->PowerSetting == power_guid_monitor_on()) {
                        e.power().on_monitor_power(s->Data[0] != 0);
                    }
                }
                return TRUE;
            case WM_DISPLAYCHANGE:
                e.host_.mount(e.window_);
                return 0;
            case WM_CLOSE:
                DestroyWindow(hwnd);
                return 0;
            case WM_DESTROY:
                PostQuitMessage(0);
                return 0;
            default:
                return DefWindowProcW(hwnd, msg, wp, lp);
        }
    }

    static const GUID& power_guid_monitor_on() {
        static const GUID guid = {0x02731015, 0x4510, 0x4526,
                                  {0x9e, 0x18, 0x33, 0x96, 0xab, 0x39, 0x7f, 0x76}};
        return guid;
    }

    HWND window_ = nullptr;
    HINSTANCE hinstance_ = GetModuleHandleW(nullptr);
    HANDLE mutex_ = nullptr;
    HANDLE render_thread_ = nullptr;
    HANDLE wait_thread_ = nullptr;
    HANDLE exit_watch_ = nullptr;
    bool demo_ = false;
    bool hidden_ = false;
    ULONGLONG pause_started_ = 0;
    // Video black-screen guard: the raised band covers the whole desktop, so a
    // decoder that errors or never delivers a first frame would leave pure
    // black behind ("explorer all black, nothing visible"). Fall back to the
    // demo gradient instead of presenting black.
    ULONGLONG video_open_tick_ = 0;
    bool video_got_frame_ = false;
    // Overlay mode (no media, widget layers only) has already released the
    // media surface and the video swapchain.
    bool overlay_ready_ = false;
    ULONGLONG last_present_count_ = 0;
    ULONGLONG last_fps_time_ = 0;
    uint32_t fps_ = 0;
    ULONGLONG last_cpu_time_ = 0;
    ULONGLONG last_kernel_ = 0;
    ULONGLONG last_user_ = 0;
    std::atomic<bool> tree_ready_{false};

    EngineCore core_;
    EngineConfig config_{};
    DesktopHost host_;
    PowerPolicy power_;
    PipeServer pipe_;
    DCompTree tree_;      // render thread only
    MediaPlayer media_;   // render thread only
    ImagePlayer image_;   // render thread only
    EngineNotify* notify_ = nullptr;  // render thread only
};

// ---------------------------------------------------------------------------

int WINAPI wWinMain(HINSTANCE hinst, HINSTANCE, PWSTR cmdline, int) {
    int argc = 0;
    LPWSTR* argv = CommandLineToArgvW(cmdline, &argc);
    bool demo = false;
    bool hidden = false;
    if (argv) {
        for (int i = 0; i < argc; ++i) {
            if (!wcscmp(argv[i], L"--demo")) demo = true;
            if (!wcscmp(argv[i], L"--hidden")) hidden = true;
            if (!wcscmp(argv[i], L"--exit")) {
                HANDLE ev = OpenEventW(EVENT_MODIFY_STATE, FALSE, kExitEvent);
                if (ev) {
                    SetEvent(ev);
                    CloseHandle(ev);
                    LocalFree(argv);
                    return 0;
                }
            }
        }
        LocalFree(argv);
    }

    if (!Engine::instance().boot(demo, hidden)) {
        return 1;
    }

    MSG msg;
    while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    Engine::instance().shutdown();
    return 0;
}
