// wallpaper-engine.exe — the nvdesk C++ engine.
//
// Owns the desktop window and the single D3D11/DComp tree while *video mode*
// is active. The Rust shell (nvdesk daemon) drives it over the named pipe; when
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
#include <dwmapi.h>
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
#include <map>
#include <memory>
#include <string>

namespace wrl = Microsoft::WRL;

#include "nvdesk_abi.h"
#include "log.h"
#include "config.h"
#include "desktop_host.h"
#include "dcomp_tree.h"
#include "media_player.h"
#include "image_player.h"
#include "cloud_layer.h"
#include "particle_layer.h"
#include "power_policy.h"
#include "pipe_server.h"

// --- proctop input overlay menu ids --------------------------------------------
enum {
    kMenuKill = 3101,
    kMenuReveal = 3102,
    kMenuCopyName = 3103,
    kMenuCopyPid = 3104,
};

// --- proctop live view options ------------------------------------------------
// engine.ini [proctop] is polled every second while the engine runs, so the
// panel can be retuned (fill / sections / columns / row height) by editing the
// file and saving — no restart and no daemon round-trip needed.
static DCompTree::ProcTopView load_proctop_view() {
    DCompTree::ProcTopView v;
    EngineConfig cfg;
    const std::wstring ini = cfg.ini_path();
    auto flag = [&](const wchar_t* key, int def) {
        return GetPrivateProfileIntW(L"proctop", key, def, ini.c_str()) != 0;
    };
    v.fill = flag(L"fill", 1);
    v.stats = flag(L"stats", 1);
    v.counts = flag(L"counts", 1);
    v.rings = flag(L"rings", 1);
    v.io_chips = flag(L"io_chips", 1);
    v.table = flag(L"table", 1);
    v.graphs = flag(L"graphs", 1);
    v.verdict = flag(L"verdict", 1);
    v.category = flag(L"category", 1);
    v.score = flag(L"score", 1);
    v.cpu = flag(L"cpu", 1);
    v.mem = flag(L"mem", 1);
    v.disk = flag(L"disk", 1);
    v.threads = flag(L"threads", 1);
    v.handles = flag(L"handles", 1);
    v.hotspots = flag(L"hotspots", 1);
    v.cores = flag(L"cores", 1);
    int row_h = GetPrivateProfileIntW(L"proctop", L"row_h", 30, ini.c_str());
    v.row_h = std::max(22, std::min(row_h, 48));
    int table_rows = GetPrivateProfileIntW(L"proctop", L"table_rows", 18, ini.c_str());
    v.table_rows = std::max(0, std::min(table_rows, 80));
    int sort_col = GetPrivateProfileIntW(L"proctop", L"sort", 1, ini.c_str());
    v.sort_col = sort_col >= 1 && sort_col <= 7 ? sort_col : 1;
    v.sort_dir = GetPrivateProfileIntW(L"proctop", L"sort_dir", 0, ini.c_str()) ? 1 : 0;
    return v;
}

// engine.ini [widgets] key stem per widget kind — mirrors the upsert mirror
// writer (NV_WIDGET_UPSERT case in handle_command) so drag offsets land in
// the same section the daemon-driven keys use.
static const wchar_t* widget_ini_key(int kind) {
    switch (kind) {
        case NV_WIDGET_CLOCK: return L"clock";
        case NV_WIDGET_LYRICS: return L"lyrics";
        case NV_WIDGET_TEXT: return L"text";
        case NV_WIDGET_SYSMON: return L"sysmon";
        case NV_WIDGET_NOTE: return L"note";
        case NV_WIDGET_CALENDAR: return L"calendar";
        case NV_WIDGET_NETWORK: return L"network";
        case NV_WIDGET_DISK: return L"disk";
        case NV_WIDGET_UPTIME: return L"uptime";
        case NV_WIDGET_COUNTDOWN: return L"countdown";
        case NV_WIDGET_BATTERY: return L"battery";
        case NV_WIDGET_STOCKS: return L"stocks";
        case NV_WIDGET_PROCTOP: return L"proctop";
        case NV_WIDGET_WEATHER: return L"weather";
        default: return nullptr;  // legacy generic text slot has no section
    }
}

// Menu label per widget kind — mirrors DesktopWidget::label() in the tray so
// the widget menu reads exactly like the desktop right-click menu.
static const wchar_t* widget_label(int kind) {
    switch (kind) {
        case NV_WIDGET_CLOCK: return L"时钟";
        case NV_WIDGET_LYRICS: return L"歌词";
        case NV_WIDGET_SYSMON: return L"系统监控";
        case NV_WIDGET_NOTE: return L"便签";
        case NV_WIDGET_CALENDAR: return L"日历";
        case NV_WIDGET_NETWORK: return L"网速";
        case NV_WIDGET_DISK: return L"磁盘";
        case NV_WIDGET_UPTIME: return L"运行时长";
        case NV_WIDGET_COUNTDOWN: return L"倒计时";
        case NV_WIDGET_BATTERY: return L"电量";
        case NV_WIDGET_STOCKS: return L"股票行情";
        case NV_WIDGET_PROCTOP: return L"资源热点";
        case NV_WIDGET_WEATHER: return L"天气";
        default: return nullptr;
    }
}

static const wchar_t* kEngineMutex = L"Local\\nvdesk-engine";
static const wchar_t* kExitEvent = L"Local\\nvdesk-engine-exit";
// How long the engine may live with nobody attached to its pipe. The daemon
// is the only legitimate client; when it dies without saying goodbye (crash,
// taskkill, forced exit) the engine used to keep the desktop band mounted and
// keep painting the widget layers forever — an orphan whose「资源热点」card
// outlived the tray icon. Ten seconds is far longer than the daemon needs to
// reconnect (it polls every 150ms).
static const ULONGLONG kOrphanGraceMs = 10000;
static const wchar_t* kWindowClass = L"nvdesk_engine_window";
// Invisible input overlay positioned over the proctop card: the wallpaper band
// itself is WS_EX_TRANSPARENT, so it can never receive a click.
static const wchar_t* kInputClass = L"nvdesk_proctop_input";
// Per-widget input overlays (clock / lyrics / text slots): one invisible
// window parked on each widget's hit rect so the widget can be hovered,
// dragged, double-clicked and right-clicked.
static const wchar_t* kWidgetInputClass = L"nvdesk_widget_input";
static const UINT kMsgCmd = WM_APP + 3;  // pipe cmd marshalled to the main thread
static const UINT kMsgLayerDirty = WM_APP + 4;  // shell foreground/minimize changed
static const UINT kMsgOverlaysDirty = WM_APP + 5;  // render thread: widget hit rects changed
// Engine → tray (aura_tray_window): the user picked「隐藏」in a widget's own
// right-click menu; wParam = NvWidgetKind. Mirrors WM_NVDESK_WIDGET_HIDE in
// crates/nvdesk-core/src/tray/windows.rs.
static const UINT kTrayWidgetHideMsg = WM_APP + 4;
// Widget context menu ids (engine-local; the proctop card menu uses 31xx).
enum {
    kMenuWidgetHide = 3201,
    kMenuWidgetReset = 3202,
    kMenuWidgetSettings = 3203,
};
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

    // Widget interaction: the render thread flips overlays_dirty after any
    // widget repaint (the main thread then re-parks the input overlays), and
    // drag_active lets the idle loop spin at 10ms while a drag is in flight.
    std::atomic<bool> overlays_dirty{false};
    std::atomic<int> drag_active{0};

    // Hover-glass alpha animation state (indexed by widget kind).
    int widget_alpha_now_[32] = {};
    int widget_alpha_target_[32] = {};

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
// Show-desktop (Win+D) layer band.
//
// On the raised desktop (24H2+) the shell composes its desktop layer *above*
// normal-band HWNDs, so a bottom-placed wallpaper window vanishes the moment
// the desktop is shown — while the taskbar, which lives in the topmost band,
// stays visible. Keep the engine window in the topmost band (directly below the
// taskbars) whenever no normal application window is up, and drop it back to
// the bottom band as soon as one returns. Then Win+D shows wallpaper + widgets,
// and there is no cost while applications are open.
struct LayerScan {
    DWORD self_pid = 0;
    int apps = 0;                 // visible, non-iconic app windows
    HWND lowest_taskbar = nullptr;  // EnumWindows runs top→bottom: keep the last
};

BOOL CALLBACK layer_scan_cb(HWND hwnd, LPARAM lp) {
    auto* scan = reinterpret_cast<LayerScan*>(lp);
    wchar_t cls[64] = {};
    GetClassNameW(hwnd, cls, 64);
    if (!wcscmp(cls, L"Shell_TrayWnd") || !wcscmp(cls, L"Shell_SecondaryTrayWnd")) {
        scan->lowest_taskbar = hwnd;
        return TRUE;
    }
    if (!IsWindowVisible(hwnd) || IsIconic(hwnd)) return TRUE;
    LONG_PTR ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    // Tool windows are desktop furniture: our cards, tray flyouts, IMEs.
    if (ex & WS_EX_TOOLWINDOW) return TRUE;
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    if (pid == scan->self_pid) return TRUE;
    int cloaked = 0;
    if (SUCCEEDED(DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &cloaked, sizeof(cloaked))) &&
        cloaked) {
        return TRUE;
    }
    RECT r{};
    if (!GetWindowRect(hwnd, &r)) return TRUE;
    if (r.right - r.left < 160 || r.bottom - r.top < 120) return TRUE;
    ++scan->apps;
    return TRUE;
}

// ---------------------------------------------------------------------------
// the engine application

/// True when the foreground window is a real app covering a whole monitor
/// (borderless/fullscreen game). A wallpaper layer above such a window makes
/// Windows draw the system cursor over the game again.
static bool foreground_app_is_fullscreen() {
    HWND fg = GetForegroundWindow();
    if (!fg || fg == GetDesktopWindow()) return false;
    wchar_t cls[64] = {};
    GetClassNameW(fg, cls, 64);
    static const wchar_t* kSkip[] = {L"Progman", L"WorkerW", L"SHELLDLL_DefView",
                                     L"nvdesk_engine_window"};
    for (const wchar_t* skip : kSkip) {
        if (!wcscmp(cls, skip)) return false;
    }
    RECT r{};
    if (!GetWindowRect(fg, &r)) return false;
    HMONITOR mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
    MONITORINFO mi{};
    mi.cbSize = sizeof(mi);
    if (!GetMonitorInfoW(mon, &mi)) return false;
    return r.left <= mi.rcMonitor.left + 2 && r.top <= mi.rcMonitor.top + 2 &&
           r.right >= mi.rcMonitor.right - 2 && r.bottom >= mi.rcMonitor.bottom - 2;
}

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
        {
            wchar_t flag[8] = {};
            force_layer_top_ = GetEnvironmentVariableW(L"NVDESK_FORCE_DESKTOP_LAYER", flag, 8) > 0 &&
                               wcscmp(flag, L"0") != 0;
            if (force_layer_top_) NV_LOG_WARN(L"NVDESK_FORCE_DESKTOP_LAYER set — band pinned (debug)");
        }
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
        // Without a class cursor Windows shows the "app starting" (arrow +
        // spinner) cursor whenever the pointer is over the desktop band.
        wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
        RegisterClassExW(&wc);

        // WS_EX_TRANSPARENT makes the window invisible to hit-testing across
        // processes, so clicks/right-clicks fall through to the real desktop
        // (icon view + shell context menu) and the cursor shape comes from the
        // window underneath instead of being pinned by this band.
        window_ = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            kWindowClass, L"nvdesk-engine", WS_POPUP, 0, 0, 100, 100, nullptr, nullptr,
            hinstance_, nullptr);
        if (!window_) {
            NV_LOG_ERR(L"CreateWindowEx failed win32=%lu", GetLastError());
            return false;
        }
        // Input overlay for the dashboard card: alpha 1/255 so it is invisible
        // but still hit-testable. It is moved onto the card rect every tick.
        WNDCLASSEXW ic{sizeof(ic)};
        ic.lpfnWndProc = proctop_input_proc;
        ic.hInstance = hinstance_;
        ic.lpszClassName = kInputClass;
        ic.hCursor = LoadCursorW(nullptr, IDC_ARROW);
        ic.hbrBackground = (HBRUSH)GetStockObject(BLACK_BRUSH);
        RegisterClassExW(&ic);
        input_ = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                                 kInputClass, L"", WS_POPUP, 0, 0, 10, 10, nullptr,
                                 nullptr, hinstance_, nullptr);
        if (input_) {
            SetLayeredWindowAttributes(input_, 0, 1, LWA_ALPHA);
            SetWindowLongPtrW(input_, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(this));
            ShowWindow(input_, SW_HIDE);
        }
        // Class for the per-widget input overlays; the windows themselves are
        // created on demand by sync_widget_overlays().
        WNDCLASSEXW wic{sizeof(wic)};
        wic.lpfnWndProc = widget_input_proc;
        wic.hInstance = hinstance_;
        wic.lpszClassName = kWidgetInputClass;
        wic.hCursor = LoadCursorW(nullptr, IDC_ARROW);
        wic.hbrBackground = (HBRUSH)GetStockObject(BLACK_BRUSH);
        RegisterClassExW(&wic);
        // Restore the drag offsets a previous session persisted.
        for (int kind = 0; kind <= NV_WIDGET_LAST_GENERIC; ++kind) {
            const wchar_t* k = widget_ini_key(kind);
            if (!k) continue;
            wchar_t key[64];
            swprintf_s(key, L"%s_offset_x", k);
            const int x = GetPrivateProfileIntW(L"widgets", key, 0, config_.ini_path().c_str());
            swprintf_s(key, L"%s_offset_y", k);
            const int y = GetPrivateProfileIntW(L"widgets", key, 0, config_.ini_path().c_str());
            if (x || y) {
                tree_.set_widget_offset(kind, x, y);
                NV_LOG_INFO(L"widget %s drag offset %d,%d", k, x, y);
            }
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
        SetTimer(window_, 2, 250, nullptr);  // show-desktop layer band
        hook_thread_ = CreateThread(nullptr, 0, winevent_entry, nullptr, 0, &hook_thread_id_);
        NV_LOG_INFO(L"engine booted (demo=%d hidden=%d)", demo_ ? 1 : 0, hidden_ ? 1 : 0);
        return true;
    }

    void shutdown() {
        core_.running.store(false);
        if (window_) KillTimer(window_, 1);
        if (hook_thread_id_) PostThreadMessageW(hook_thread_id_, WM_QUIT, 0, 0);
        if (hook_thread_) {
            WaitForSingleObject(hook_thread_, 1000);
            CloseHandle(hook_thread_);
            hook_thread_ = nullptr;
        }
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
                mount_now();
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
            case NV_SET_MEDIA_SLOT: {
                // Per-display wallpaper. monitor == 0 with an empty path is the
                // "back to one wallpaper for the whole desktop" handshake.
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
                        L"proctop", L"weather"};
                    static_assert(sizeof(keys) / sizeof(keys[0]) == NVDESK_TEXT_SLOT_COUNT,
                                  "widget INI keys must cover every text slot");
                    const int slot = EngineCore::text_slot_index(cmd.a[0]);
                    const wchar_t* k = keys[slot];
                    // EngineConfig::save() below rewrites the text/sysmon/note
                    // keys from its in-memory fields. Mirror the just-written
                    // values there so save() cannot restore stale startup state
                    // over them. Slots 3+ have no in-memory fields (written
                    // straight to the INI), so nothing to mirror for those.
                    int* mem_enabled = nullptr;
                    int* mem_align = nullptr;
                    int* mem_scale = nullptr;
                    int* mem_monitor = nullptr;
                    switch (slot) {
                        case 0:
                            mem_enabled = &config_.text_enabled;
                            mem_align = &config_.text_align;
                            mem_scale = &config_.text_scale_ppm;
                            mem_monitor = &config_.text_monitor;
                            break;
                        case 1:
                            mem_enabled = &config_.sysmon_enabled;
                            mem_align = &config_.sysmon_align;
                            mem_scale = &config_.sysmon_scale_ppm;
                            mem_monitor = &config_.sysmon_monitor;
                            break;
                        case 2:
                            mem_enabled = &config_.note_enabled;
                            mem_align = &config_.note_align;
                            mem_scale = &config_.note_scale_ppm;
                            mem_monitor = &config_.note_monitor;
                            break;
                        default:
                            break;
                    }
                    if (mem_enabled) {
                        *mem_enabled = enabled ? 1 : 0;
                        *mem_align = cmd.a[2];
                        *mem_scale = cmd.rgba ? cmd.rgba : 1000;
                        *mem_monitor = (int)cmd.monitor;
                    }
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
            case NV_GRAPH_FEED:
            case NV_PROCTOP_ROW:
            case NV_PROCTOP_STAT:
            case NV_PROCTOP_CORES:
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
            layer_anchor_ = nullptr;
            host_.unmount(window_);
            NV_LOG_INFO(L"desktop unhooked (another mode owns it)");
        } else {
            mount_now();
        }
        sync_widget_overlays();
    }

    void mount_now() {
        host_.mount(window_);
        // mount() parks the window at HWND_BOTTOM; the band tick re-raises it
        // if the desktop is currently shown. Force that re-evaluation: setting
        // Force the anchor to be recomputed on the next tick: a freshly
        // remounted window parked at HWND_BOTTOM would otherwise stay below
        // Progman for up to one tick.
        layer_anchor_ = nullptr;
        layer_needs_refresh_ = true;
    }

    void on_timer_tick() {
        // Orphan watchdog: no client on the pipe for longer than the grace
        // window means the daemon is gone. Exit instead of keeping the desktop
        // band and the widget overlays alive without an owner.
        // `--demo` is exempt: it is the explicit "run the engine on its own"
        // smoke test, which never has a client by design.
        if (!demo_ && !pipe_.client_attached() && pipe_.idle_ms() > kOrphanGraceMs) {
            NV_LOG_WARN(L"no client for %llums; shutting down (orphan engine)",
                        pipe_.idle_ms());
            PostMessageW(window_, WM_CLOSE, 0, 0);
            return;
        }
        // 2s-equivalent watchdog (folded into the 1s tick)
        if (!hidden_ && core_.mode.load() != MEDIA_NONE && !host_.is_attached(window_)) {
            NV_LOG_WARN(L"desktop attach lost; remounting");
            mount_now();
        }
        publish_stats();
    }

    // --- proctop input overlay ---------------------------------------------
    // The card itself is painted by the engine (DComp); an invisible layered
    // window sits exactly on top of it and turns the card into a control:
    // hover a row, click to select, right-click for the process menu, wheel
    // to scroll, click a header to sort.
    static LRESULT CALLBACK proctop_input_proc(HWND h, UINT msg, WPARAM wp, LPARAM lp) {
        switch (msg) {
            case WM_LBUTTONDOWN: {
                POINT pt{int(short(LOWORD(lp))), int(short(HIWORD(lp)))};
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                if (e) e->on_proctop_click(pt);
                return 0;
            }
            case WM_MOUSEMOVE: {
                POINT pt{int(short(LOWORD(lp))), int(short(HIWORD(lp)))};
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                if (e) e->on_proctop_hover(pt);
                return 0;
            }
            case WM_MOUSELEAVE: {
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                if (e) e->on_proctop_hover_leave();
                return 0;
            }
            case WM_RBUTTONUP: {
                POINT pt{int(short(LOWORD(lp))), int(short(HIWORD(lp)))};
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                if (!e) return 0;
                if (e->proctop_hit_row(pt) >= 0) {
                    e->on_proctop_menu(pt);
                } else {
                    // Card padding: the widget menu (hide / open settings),
                    // same as every other desktop widget.
                    e->on_widget_menu(NV_WIDGET_PROCTOP, h, pt);
                }
                return 0;
            }
            case WM_LBUTTONDBLCLK: {
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                if (e) e->launch_settings_ui(NV_WIDGET_PROCTOP);
                return 0;
            }
            case WM_MOUSEWHEEL: {
                POINT pt{GET_X_LPARAM(wp), GET_Y_LPARAM(wp)};
                ScreenToClient(h, &pt);
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                if (e) e->on_proctop_wheel(pt, GET_WHEEL_DELTA_WPARAM(wp));
                return 0;
            }
            case WM_SETCURSOR: {
                POINT pt;
                GetCursorPos(&pt);
                ScreenToClient(h, &pt);
                auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
                const bool clickable = e && (e->proctop_hit_col(pt) != 0 || e->proctop_hit_row(pt) >= 0);
                SetCursor(LoadCursorW(nullptr, clickable ? IDC_HAND : IDC_ARROW));
                return TRUE;
            }
            case WM_MOUSEACTIVATE:
                return MA_NOACTIVATE;
            case WM_NCHITTEST:
                return HTCLIENT;
        }
        return DefWindowProcW(h, msg, wp, lp);
    }

    /// Sort column under a client point of the input overlay, 0 = no header.
    ///
    /// The overlay window is parked exactly on the card, so its client origin
    /// IS the card origin — and the hit rects the card publishes are card
    /// local. They must be compared 1:1. (Adding the card rect again — as an
    /// earlier version did — shifted every hit test by the card's offset, so
    /// no click ever landed on a header cell.)
    int proctop_hit_col(POINT client) {
        for (const auto& hit : tree_.proctop_header_hits()) {
            if (hit.kind != 0) continue;
            if (client.x >= hit.rect.left && client.x < hit.rect.right &&
                client.y >= hit.rect.top && client.y < hit.rect.bottom) {
                return hit.col;
            }
        }
        return 0;
    }

    /// Display row under a client point of the input overlay, -1 = none.
    int proctop_hit_row(POINT client) {
        for (const auto& hit : tree_.proctop_header_hits()) {
            if (hit.kind != 1) continue;
            if (client.x >= hit.rect.left && client.x < hit.rect.right &&
                client.y >= hit.rect.top && client.y < hit.rect.bottom) {
                return hit.row;
            }
        }
        return -1;
    }

    /// Force a repaint of the proctop card (the pointer state lives in the
    /// tree; the widget layer only redraws when it is marked dirty).
    void proctop_invalidate() {
        core_.text_slot[EngineCore::text_slot_index(NV_WIDGET_PROCTOP)].dirty = true;
    }

    /// Pointer moved over the card: highlight the row under the cursor.
    void on_proctop_hover(POINT client) {
        const int row = proctop_hit_row(client);
        const int pid = row >= 0 ? tree_.proctop_pid_at(row) : 0;
        if (pid == tree_.proctop_hover_pid() && row == tree_.proctop_hover_row()) return;
        tree_.set_proctop_hover(row);
        proctop_invalidate();
        // Ask for WM_MOUSELEAVE so the highlight clears when the pointer
        // leaves the card.
        TRACKMOUSEEVENT tme{sizeof(TRACKMOUSEEVENT), TME_LEAVE, input_, 0};
        TrackMouseEvent(&tme);
    }

    void on_proctop_hover_leave() {
        if (tree_.proctop_hover_pid() == 0 && tree_.proctop_hover_row() < 0) return;
        tree_.set_proctop_hover(-1);
        proctop_invalidate();
    }

    /// Left click: a row selects (or deselects) the process, a header cell
    /// cycles the sort column.
    void on_proctop_click(POINT client) {
        const int row = proctop_hit_row(client);
        if (row >= 0) {
            const int pid = tree_.proctop_pid_at(row);
            if (pid > 0) {
                // Clicking the selected row again clears the selection.
                const bool same = pid == tree_.proctop_selected_pid();
                tree_.set_proctop_selected(same ? -1 : row);
                tree_.set_proctop_selected_pid(same ? 0 : pid);
                proctop_invalidate();
            }
            return;
        }
        const int col = proctop_hit_col(client);
        if (!col) return;
        auto view = load_proctop_view();
        if (view.sort_col == col) {
            view.sort_dir = view.sort_dir ? 0 : 1;
        } else {
            view.sort_col = col;
            view.sort_dir = 0;
        }
        EngineConfig cfg;
        const std::wstring ini = cfg.ini_path();
        wchar_t buf[8];
        swprintf_s(buf, L"%d", view.sort_col);
        WritePrivateProfileStringW(L"proctop", L"sort", buf, ini.c_str());
        swprintf_s(buf, L"%d", view.sort_dir);
        WritePrivateProfileStringW(L"proctop", L"sort_dir", buf, ini.c_str());
        tree_.set_proctop_view(view);
        proctop_invalidate();
    }

    /// Wheel over the table scrolls the ranking (the daemon ships far more
    /// rows than the card can show).
    void on_proctop_wheel(POINT client, int delta) {
        const RECT card = tree_.proctop_card_rect();
        const int w = card.right - card.left;
        const int h = card.bottom - card.top;
        if (client.x < 0 || client.y < 0 || client.x >= w || client.y >= h) return;
        const int step = delta > 0 ? -3 : 3;
        const int total = tree_.proctop_row_count();
        int scroll = tree_.proctop_scroll() + step;
        scroll = std::max(0, std::min(scroll, std::max(0, total - 1)));
        if (scroll == tree_.proctop_scroll()) return;
        tree_.set_proctop_scroll(scroll);
        proctop_invalidate();
    }

    /// Right click on a row: the process menu (end task / open location /
    /// copy name / copy PID).
    void on_proctop_menu(POINT client) {
        const int row = proctop_hit_row(client);
        if (row < 0) return;
        const DCompTree::ProcTopRow* r = tree_.proctop_display_row(row);
        if (!r) return;
        const std::wstring name = r->name;
        const std::wstring path = r->image_path;
        const int pid = r->pid;

        HMENU menu = CreatePopupMenu();
        if (!menu) return;
        const bool can_kill = pid > 0;
        const bool can_reveal = !path.empty();
        AppendMenuW(menu, MF_STRING | (can_kill ? 0 : MF_GRAYED), kMenuKill,
                    L"结束任务\tEnd task");
        AppendMenuW(menu, MF_STRING | (can_reveal ? 0 : MF_GRAYED), kMenuReveal,
                    L"打开文件位置\tOpen file location");
        AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(menu, MF_STRING, kMenuCopyName, L"复制进程名\tCopy name");
        AppendMenuW(menu, MF_STRING, kMenuCopyPid, L"复制 PID\tCopy PID");
        POINT screen{client.x, client.y};
        ClientToScreen(input_, &screen);
        // TrackPopupMenu silently closes unless the owner is the foreground
        // window; the proctop overlay is WS_EX_NOACTIVATE, so force it.
        SetForegroundWindow(input_);
        const UINT cmd = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
                                        screen.x, screen.y, 0, input_, nullptr);
        DestroyMenu(menu);
        PostMessageW(input_, WM_NULL, 0, 0);
        switch (cmd) {
            case kMenuKill:
                if (can_kill) terminate_process(pid);
                break;
            case kMenuReveal:
                if (can_reveal) reveal_in_explorer(path);
                break;
            case kMenuCopyName:
                copy_to_clipboard(name);
                break;
            case kMenuCopyPid: {
                wchar_t buf[32];
                swprintf_s(buf, L"%d", pid);
                copy_to_clipboard(buf);
                break;
            }
            default:
                break;
        }
    }

    /// End a process the user picked in the card. The engine runs as the same
    /// user, so PROCESS_TERMINATE on the target is enough.
    static void terminate_process(int pid) {
        HANDLE h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE,
                                DWORD(pid));
        if (!h) {
            NV_LOG_WARN(L"proctop: cannot open pid %d (win32=%lu)", pid, GetLastError());
            return;
        }
        const BOOL ok = TerminateProcess(h, 0);
        NV_LOG_INFO(L"proctop: terminate pid %d -> %d", pid, ok ? 1 : 0);
        CloseHandle(h);
    }

    /// Open Explorer with the image file selected.
    static void reveal_in_explorer(const std::wstring& path) {
        std::wstring args = L"/select,\"" + path + L"\"";
        ShellExecuteW(nullptr, L"open", L"explorer.exe", args.c_str(), nullptr, SW_SHOWNORMAL);
    }

    void copy_to_clipboard(const std::wstring& text) {
        if (!OpenClipboard(input_)) return;
        EmptyClipboard();
        const size_t bytes = (text.size() + 1) * sizeof(wchar_t);
        HGLOBAL mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if (mem) {
            void* dst = GlobalLock(mem);
            if (dst) {
                memcpy(dst, text.c_str(), bytes);
                GlobalUnlock(mem);
                if (!SetClipboardData(CF_UNICODETEXT, mem)) GlobalFree(mem);
            } else {
                GlobalFree(mem);
            }
        }
        CloseClipboard();
    }

    // --- widget input overlays ----------------------------------------------
    // The clock / lyrics / text-slot widgets are painted by the engine band,
    // which is WS_EX_TRANSPARENT and can never receive a click. Each visible
    // widget gets an invisible overlay window parked exactly on its hit rect
    // (same trick as the proctop card): hover gives a soft glass tint and a
    // hand cursor, drag moves the widget (offset persisted in engine.ini),
    // double-click opens the settings window, right-click opens the widget
    // menu. One overlay per widget, created and parked on demand.
    static LRESULT CALLBACK widget_input_proc(HWND h, UINT msg, WPARAM wp, LPARAM lp) {
        auto* e = reinterpret_cast<Engine*>(GetWindowLongPtrW(h, GWLP_USERDATA));
        switch (msg) {
            case WM_MOUSEMOVE:
                if (e) {
                    e->on_widget_drag_move(h);
                    e->on_widget_hover(h);
                }
                return 0;
            case WM_MOUSELEAVE:
                if (e) e->on_widget_hover_leave(h);
                return 0;
            case WM_LBUTTONDOWN:
                if (e) e->on_widget_drag_begin(h);
                return 0;
            case WM_LBUTTONUP:
                if (e) e->on_widget_drag_end(h);
                return 0;
            case WM_CAPTURECHANGED:
                // Something stole the capture mid-drag: end it cleanly so
                // the idle-loop speed and the tint do not stick.
                if (e && e->widget_dragging_) {
                    e->widget_dragging_ = false;
                    e->core_.drag_active.store(0, std::memory_order_relaxed);
                    e->persist_widget_offset(e->widget_drag_kind_);
                    e->widget_drag_kind_ = -1;
                    SetLayeredWindowAttributes(h, 0, 1, LWA_ALPHA);
                }
                return 0;
            case WM_LBUTTONDBLCLK:
                if (e) e->launch_settings_ui(e->widget_kind_of(h));
                return 0;
            case WM_RBUTTONUP: {
                POINT pt{int(short(LOWORD(lp))), int(short(HIWORD(lp)))};
                if (e) e->on_widget_menu(e->widget_kind_of(h), h, pt);
                return 0;
            }
            case WM_SETCURSOR:
                SetCursor(LoadCursorW(nullptr, IDC_HAND));
                return TRUE;
            case WM_MOUSEACTIVATE:
                return MA_NOACTIVATE;
            case WM_NCHITTEST:
                return HTCLIENT;
            case WM_TIMER:
                if (wp == 1 && e) e->animate_widget_alpha(h);
                return 0;
            case WM_NCDESTROY:
                RemovePropW(h, L"nv_kind");
                break;
        }
        return DefWindowProcW(h, msg, wp, lp);
    }

    static int widget_kind_of(HWND h) {
        return int(intptr_t(GetPropW(h, L"nv_kind")));
    }

    /// Uniform tint: the overlay is a black layered window at alpha 1/255
    /// (invisible but hit-testable everywhere, like the proctop overlay);
    /// hover/drag raise the alpha for a glass highlight over the widget.
    /// The transition itself is animated by a per-overlay WM_TIMER so the
    /// glass fades in instead of popping between the three levels.
    void set_widget_alpha(HWND h, bool hover) {
        const int kind = widget_kind_of(h);
        const bool dragging = widget_dragging_ && widget_drag_kind_ == kind;
        core_.widget_alpha_target_[kind] = dragging ? 40 : (hover ? 26 : 1);
    }

    /// Step the overlay's alpha toward its target (called from WM_TIMER).
    void animate_widget_alpha(HWND h) {
        const int kind = widget_kind_of(h);
        if (kind < 0 || kind >= 32) return;
        int& now = core_.widget_alpha_now_[kind];
        const int target = core_.widget_alpha_target_[kind];
        if (now == target) return;
        const int step = 6;
        now += (target > now) ? std::min(step, target - now)
                              : -std::min(step, now - target);
        SetLayeredWindowAttributes(h, 0, now, LWA_ALPHA);
    }

    void on_widget_hover(HWND h) {
        const int kind = widget_kind_of(h);
        if (widget_hover_kind_ != kind) {
            if (widget_hover_kind_ >= 0 && widget_input_[widget_hover_kind_]) {
                set_widget_alpha(widget_input_[widget_hover_kind_], false);
            }
            widget_hover_kind_ = kind;
        }
        set_widget_alpha(h, true);
        TRACKMOUSEEVENT tme{sizeof(TRACKMOUSEEVENT), TME_LEAVE, h, 0};
        TrackMouseEvent(&tme);
    }

    void on_widget_hover_leave(HWND h) {
        set_widget_alpha(h, false);
        if (widget_kind_of(h) == widget_hover_kind_) widget_hover_kind_ = -1;
    }

    void on_widget_drag_begin(HWND h) {
        if (widget_dragging_) return;
        widget_dragging_ = true;
        widget_drag_kind_ = widget_kind_of(h);
        GetCursorPos(&widget_drag_origin_);
        tree_.widget_offset(widget_drag_kind_, &widget_drag_start_x_, &widget_drag_start_y_);
        core_.drag_active.store(1, std::memory_order_relaxed);
        SetCapture(h);
        set_widget_alpha(h, true);
    }

    void on_widget_drag_move(HWND h) {
        if (!widget_dragging_ || widget_kind_of(h) != widget_drag_kind_) return;
        POINT now{};
        if (!GetCursorPos(&now)) return;
        int dx = widget_drag_start_x_ + (now.x - widget_drag_origin_.x);
        int dy = widget_drag_start_y_ + (now.y - widget_drag_origin_.y);
        clamp_widget_offset(widget_drag_kind_, dx, dy);
        tree_.set_widget_offset(widget_drag_kind_, dx, dy);
        mark_widget_dirty(widget_drag_kind_);
        set_widget_alpha(h, true);
    }

    /// Keep the dragged widget at least partially on the virtual screen: an
    /// offset that pushes the whole hit rect off-screen makes the widget (and
    /// its input overlay) unrecoverable without hand-editing the INI.
    void clamp_widget_offset(int kind, int& dx, int& dy) {
        RECT r{};
        if (!window_ || !tree_.widget_hit_rect(kind, &r)) return;
        POINT org{};  // window-local (0,0) → physical screen
        ClientToScreen(window_, &org);
        const int left = r.left + org.x, top = r.top + org.y;
        const int width = r.right - r.left, height = r.bottom - r.top;
        const int vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        const int vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        const int vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        const int vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        const int margin = 40;  // keep this much of the widget visible
        dx = std::clamp(dx, vx + margin - (left + width), vx + vw - margin - left);
        dy = std::clamp(dy, vy + margin - (top + height), vy + vh - margin - top);
    }

    void on_widget_drag_end(HWND h) {
        if (!widget_dragging_) return;
        widget_dragging_ = false;
        core_.drag_active.store(0, std::memory_order_relaxed);
        if (GetCapture() == h) ReleaseCapture();
        persist_widget_offset(widget_drag_kind_);
        widget_drag_kind_ = -1;
        set_widget_alpha(h, true);
    }

    /// Force the dragged widget to repaint at its new offset.
    void mark_widget_dirty(int kind) {
        if (kind == NV_WIDGET_CLOCK) {
            core_.clock_dirty = true;
        } else if (kind == NV_WIDGET_LYRICS) {
            core_.lyric_fade_bucket = -1;  // repaint on the next loop pass
        } else if (kind >= NV_WIDGET_TEXT && kind <= NV_WIDGET_LAST_GENERIC) {
            core_.text_slot[EngineCore::text_slot_index(kind)].dirty = true;
        }
    }

    /// Persist the drag offset in engine.ini [widgets] (<kind>_offset_x/y),
    /// the same keys the NV_WIDGET_UPSERT mirror writer uses.
    void persist_widget_offset(int kind) {
        const wchar_t* k = widget_ini_key(kind);
        if (!k) return;
        int dx = 0, dy = 0;
        tree_.widget_offset(kind, &dx, &dy);
        wchar_t key[64], buf[32];
        swprintf_s(key, L"%s_offset_x", k);
        swprintf_s(buf, L"%d", dx);
        WritePrivateProfileStringW(L"widgets", key, buf, config_.ini_path().c_str());
        swprintf_s(key, L"%s_offset_y", k);
        swprintf_s(buf, L"%d", dy);
        WritePrivateProfileStringW(L"widgets", key, buf, config_.ini_path().c_str());
        NV_LOG_INFO(L"widget %s drag offset persisted %d,%d", k, dx, dy);
    }

    /// The widget's own right-click menu: hide / reset position / open
    /// settings. `owner` is the overlay window the click landed on.
    void on_widget_menu(int kind, HWND owner, POINT client) {
        HMENU menu = CreatePopupMenu();
        if (!menu) return;
        const wchar_t* label = widget_label(kind);
        wchar_t item[64];
        if (label) {
            swprintf_s(item, L"隐藏「%s」", label);
            AppendMenuW(menu, MF_STRING, kMenuWidgetHide, item);
        }
        int dx = 0, dy = 0;
        tree_.widget_offset(kind, &dx, &dy);
        AppendMenuW(menu, MF_STRING | ((dx || dy) ? 0 : MF_GRAYED), kMenuWidgetReset,
                    L"重置位置");
        AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(menu, MF_STRING, kMenuWidgetSettings, L"打开设置");
        POINT screen{client.x, client.y};
        ClientToScreen(owner, &screen);
        // Same foreground rule as the proctop menu above: without it the
        // popup closes the moment it opens, since overlays never activate.
        SetForegroundWindow(owner);
        const UINT cmd = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
                                        screen.x, screen.y, 0, owner, nullptr);
        DestroyMenu(menu);
        PostMessageW(owner, WM_NULL, 0, 0);
        switch (cmd) {
            case kMenuWidgetHide:
                hide_widget(kind);
                break;
            case kMenuWidgetReset:
                tree_.set_widget_offset(kind, 0, 0);
                mark_widget_dirty(kind);
                persist_widget_offset(kind);
                break;
            case kMenuWidgetSettings:
                launch_settings_ui(kind);
                break;
            default:
                break;
        }
    }

    /// Hide one widget from its own menu. The queue clears it on the render
    /// thread (the same path a daemon upsert takes); the tray message makes
    /// the daemon rewrite the widget's config section so the hide survives
    /// restarts — a local clear alone would be undone by the daemon's next
    /// periodic upsert (every 30 ticks).
    void hide_widget(int kind) {
        if (kind < NV_WIDGET_CLOCK || kind > NV_WIDGET_LAST_GENERIC) return;
        NvCmd up{};
        up.ver = NVDESK_ABI_VERSION;
        up.type = NV_WIDGET_UPSERT;
        up.a[0] = kind;
        up.a[1] = 0;  // disable
        push(up);
        HWND tray = FindWindowW(L"aura_tray_window", nullptr);
        if (tray) {
            PostMessageW(tray, kTrayWidgetHideMsg, (WPARAM)kind, 0);
        } else {
            NV_LOG_WARN(L"tray window not found; widget %d hide not persisted", kind);
        }
    }

    /// Open the settings window: nvdesk-ui.exe sits next to the engine in
    /// every layout (dev build dir and deployed workshop dir alike). When the
    /// open came from a widget (double-click / context menu), pass its key so
    /// the UI opens straight onto the desktop-widget page.
    void launch_settings_ui(int widget_kind = -1) {
        wchar_t exe[MAX_PATH]{};
        GetModuleFileNameW(nullptr, exe, MAX_PATH);
        std::wstring dir(exe);
        const size_t slash = dir.find_last_of(L"\\/");
        if (slash == std::wstring::npos) return;
        std::wstring ui = dir.substr(0, slash + 1) + L"nvdesk-ui.exe";
        if (GetFileAttributesW(ui.c_str()) == INVALID_FILE_ATTRIBUTES) {
            NV_LOG_WARN(L"settings UI not found next to the engine: %s", ui.c_str());
            return;
        }
        std::wstring params;
        if (widget_kind >= 0) {
            if (const wchar_t* key = widget_ini_key(widget_kind)) {
                params = std::wstring(L"--widget ") + key;
            }
        }
        // The UI shows itself to the user; the engine must not wait on it.
        ShellExecuteW(nullptr, L"open", ui.c_str(), params.c_str(), nullptr, SW_SHOWNORMAL);
    }

    /// Create / destroy / park the per-widget input overlays. Main thread:
    /// from the render thread's kMsgOverlaysDirty (after any widget repaint
    /// changed a hit rect), from set_hidden, and from the 250ms layer tick as
    /// a safety net. The proctop card keeps its dedicated overlay.
    void sync_widget_overlays() {
        if (!window_) return;
        const bool visible = !hidden_ && IsWindowVisible(window_) &&
                             !foreground_app_is_fullscreen();
        for (int kind = 0; kind <= NV_WIDGET_LAST_GENERIC; ++kind) {
            if (kind == NV_WIDGET_PROCTOP) continue;
            sync_one_widget_overlay(kind, visible);
        }
    }

    void sync_one_widget_overlay(int kind, bool visible) {
        RECT r{};
        const bool show = visible && tree_.widget_hit_rect(kind, &r);
        HWND& h = widget_input_[kind];
        if (!show) {
            if (h) {
                DestroyWindow(h);
                h = nullptr;
                if (widget_hover_kind_ == kind) widget_hover_kind_ = -1;
            }
            return;
        }
        if (!h) {
            h = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                                kWidgetInputClass, L"", WS_POPUP, 0, 0, 10, 10, nullptr,
                                nullptr, hinstance_, nullptr);
            if (!h) return;
            SetLayeredWindowAttributes(h, 0, 1, LWA_ALPHA);
            SetWindowLongPtrW(h, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(this));
            SetPropW(h, L"nv_kind", reinterpret_cast<HANDLE>(static_cast<intptr_t>(kind)));
            core_.widget_alpha_now_[kind] = 1;
            core_.widget_alpha_target_[kind] = 1;
            SetTimer(h, 1, 30, nullptr);  // hover-glass fade animation tick
        }
        POINT tl{r.left, r.top};
        ClientToScreen(window_, &tl);
        SetWindowPos(h, window_, tl.x, tl.y, r.right - r.left, r.bottom - r.top,
                     SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }

    /// Park the invisible input overlay exactly on the card, or hide it while
    /// the wallpaper is invisible / a fullscreen game owns the foreground.
    void sync_input_window() {
        if (!input_) return;
        const int slot = EngineCore::text_slot_index(NV_WIDGET_PROCTOP);
        const RECT r = tree_.proctop_card_rect();
        const bool show = !hidden_ && window_ && IsWindowVisible(window_) &&
                          !foreground_app_is_fullscreen() &&
                          core_.text_slot[slot].enabled && tree_.proctop_card_visible() &&
                          r.right > r.left && r.bottom > r.top;
        if (!show) {
            ShowWindow(input_, SW_HIDE);
            return;
        }
        POINT tl{r.left, r.top};
        ClientToScreen(window_, &tl);
        SetWindowPos(input_, window_, tl.x, tl.y, r.right - r.left, r.bottom - r.top,
                     SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }

    /// Show-desktop band tick (250ms): see the LayerScan comment above.
    void on_layer_tick() {
        sync_input_window();
        sync_widget_overlays();
        if (!window_ || hidden_ || host_.topology() != NV_TOPOLOGY_LAYERED) return;
        // A fullscreen game (borderless) must never have our window above it:
        // a topmost wallpaper layer makes Windows show the system cursor over
        // the game again and steals clicks. Drop out of the topmost band and
        // stay at the bottom for as long as the game owns the foreground.
        if (foreground_app_is_fullscreen()) {
            if (layer_anchor_ != nullptr || layer_needs_refresh_) {
                layer_anchor_ = nullptr;
                SetWindowPos(window_, HWND_NOTOPMOST, 0, 0, 0, 0,
                             SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                SetWindowPos(window_, HWND_BOTTOM, 0, 0, 0, 0,
                             SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                NV_LOG_INFO(L"fullscreen app in foreground; band parked at the bottom");
            }
            return;
        }
        // 条带始终锚定在 Progman 正上方，不做 HWND_TOPMOST。
        //
        // Win+D 时 Progman 会升到普通窗口之上；旧实现此时把条带设成置顶，
        // 而桌面卡片（boxbg 三层）不是置顶窗口，会被条带整块盖住——这正是
        // "Win+D 之后卡片不见了"的根因。改为按 GW_HWNDPREV 锚定插入：
        // 普通窗口在位时条带就贴在 Progman 上（DWM 壁纸层之上）；Win+D 后
        // Progman 升到顶部，条带跟着插到它上面，仍然是非置顶，卡片继续可见。
        // 任务栏本身是置顶窗口，非置顶的条带自然留在它们之下。
        HWND progman = FindWindowW(L"Progman", nullptr);
        if (!progman) {
            layer_needs_refresh_ = true;
            return;
        }
        HWND anchor = GetWindow(progman, GW_HWNDPREV);
        HWND want = anchor ? anchor : HWND_TOP;
        if (want == layer_anchor_ && !layer_needs_refresh_) return;
        layer_needs_refresh_ = false;
        layer_anchor_ = want;
        SetWindowPos(window_, want, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        NV_LOG_INFO(L"band anchored above Progman (anchor=%p)", want);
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

    // Out-of-context shell events: a foreground / restore change flips the
    // layer band immediately, so restoring an app never waits for the 250ms
    // poll — a topmost wallpaper window would otherwise flash over it while
    // the restore animation runs. (Not a LL hook: see v0.3.1 in the ADR.)
    static void CALLBACK winevent_proc(HWINEVENTHOOK, DWORD event, HWND, LONG object,
                                       LONG child, DWORD, DWORD) {
        if (object != OBJID_WINDOW || child != 0) return;
        if (event != EVENT_SYSTEM_FOREGROUND && event != EVENT_SYSTEM_MINIMIZEEND) return;
        HWND w = instance().window_;
        if (w) PostMessageW(w, kMsgLayerDirty, 0, 0);
    }

    static DWORD WINAPI winevent_entry(LPVOID) {
        HWINEVENTHOOK hook =
            SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, nullptr,
                            winevent_proc, 0, 0, WINEVENT_OUTOFCONTEXT);
        MSG msg;
        while (GetMessageW(&msg, nullptr, 0, 0)) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if (hook) UnhookWinEvent(hook);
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
            case NV_SET_MEDIA_SLOT:
                apply_media_slot(cmd);
                return;
            case NV_SET_VOLUME:
                core_.volume_permille = cmd.a[0];
                media_.set_volume(float(cmd.a[0]));
                return;
            case NV_WIDGET_UPSERT:
                NV_LOG_INFO(L"widget upsert kind=%u enabled=%d monitor=%d",
                            cmd.a[0], cmd.a[1], (int)cmd.monitor);
                if (cmd.a[0] == NV_WIDGET_CLOCK) {
                    core_.clock_enabled = cmd.a[1] != 0;
                    core_.clock_align = cmd.a[2];
                    core_.clock_scale = cmd.rgba ? (int)cmd.rgba : 1000;
                    core_.clock_monitor = (int)cmd.monitor;
                    core_.clock_dirty = true;  // re-anchor now
                    if (!core_.clock_enabled) {
                        // Blank the layer now: the loop only repaints enabled
                        // widgets, so skipping this left the last HH:MM on
                        // screen forever after a disable.
                        tree_.clear_clock();
                        tree_.commit();
                        core_.overlays_dirty = true;
                    }
                } else if (cmd.a[0] == NV_WIDGET_LYRICS) {
                    core_.lyrics_enabled = cmd.a[1] != 0;
                    core_.lyrics_align = cmd.a[2];
                    core_.lyrics_scale = cmd.rgba ? (int)cmd.rgba : 1000;
                    core_.lyrics_monitor = (int)cmd.monitor;
                    core_.lyric_fade_bucket = -1;
                    if (!core_.lyrics_enabled) {
                        tree_.clear_lyrics();
                        tree_.commit();
                        core_.overlays_dirty = true;
                    }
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
                        core_.overlays_dirty = true;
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
            case NV_GRAPH_FEED: {
                // a[0] = series (0 CPU, 1 MEM, 2 GPU, 3 DSK, 4 VRAM), a[1] =
                // point count, a[2] = severity, a[3] = current absolute value
                // (series 4: dedicated MB); path[] = 0..1000 heights.
                int count = cmd.a[1];
                if (count < 0) count = 0;
                if (count > 256) count = 256;
                float pts[256];
                for (int i = 0; i < count; ++i) {
                    uint32_t v = cmd.path[i] > 1000 ? 1000u : cmd.path[i];
                    pts[i] = float(v) / 1000.f;
                }
                tree_.set_proctop_graph(cmd.a[0], pts, count, cmd.a[2], float(cmd.a[3]));
                // The chart history grows every tick even when the rounded
                // table text is unchanged, so repaint the card explicitly.
                core_.text_slot[EngineCore::text_slot_index(NV_WIDGET_PROCTOP)].dirty = true;
                return;
            }
            case NV_PROCTOP_ROW: {
                // Taskinformer-style ranking row: see nvdesk_abi.h.
                int index = cmd.a[0] & 0xff;
                int count = (cmd.a[0] >> 8) & 0xff;
                int category = cmd.a[1] & 0xff;
                bool hot = ((cmd.a[1] >> 8) & 1) != 0;
                std::wstring payload;
                for (int i = 0; i < 2048 && cmd.path[i]; ++i) {
                    payload.push_back(wchar_t(cmd.path[i]));
                }
                // path = "name\tpid\timage_path\tgpu_permille\tgpu_dedicated_kb"
                // (ABI v11). Older daemons sent fewer tabs, so every missing
                // field is not an error; gpu fields use 0xFFFF = unavailable.
                std::wstring name = payload;
                std::wstring image_path;
                int pid = 0;
                float gpu_pct = -1.f;
                float gpu_dedicated_mb = -1.f;
                const size_t tab1 = payload.find(L'\t');
                if (tab1 != std::wstring::npos) {
                    name = payload.substr(0, tab1);
                    const size_t tab2 = payload.find(L'\t', tab1 + 1);
                    if (tab2 != std::wstring::npos) {
                        pid = _wtoi(payload.substr(tab1 + 1, tab2 - tab1 - 1).c_str());
                        const size_t tab3 = payload.find(L'\t', tab2 + 1);
                        if (tab3 != std::wstring::npos) {
                            image_path = payload.substr(tab2 + 1, tab3 - tab2 - 1);
                            const size_t tab4 = payload.find(L'\t', tab3 + 1);
                            if (tab4 != std::wstring::npos) {
                                const int gpu_permille =
                                    _wtoi(payload.substr(tab3 + 1, tab4 - tab3 - 1).c_str());
                                const int gpu_kb =
                                    _wtoi(payload.c_str() + tab4 + 1);
                                if (gpu_permille >= 0 && gpu_permille != 0xffff) {
                                    gpu_pct = float(gpu_permille) / 10.f;
                                }
                                if (gpu_kb >= 0 && gpu_kb != 0xffff) {
                                    gpu_dedicated_mb = float(gpu_kb) / 1024.f;
                                }
                            } else {
                                image_path = payload.substr(tab3 + 1);
                            }
                        } else {
                            image_path = payload.substr(tab2 + 1);
                        }
                    } else {
                        pid = _wtoi(payload.c_str() + tab1 + 1);
                    }
                }
                tree_.set_proctop_row_full(index, count, name.c_str(), pid, image_path.c_str(),
                                          category, hot, float(cmd.a[2]) / 10.f, float(cmd.a[3]),
                                          float(cmd.rgba), float(cmd.reserved) / 10.f,
                                          (int)cmd.monitor, (int)cmd.flags,
                                          gpu_pct, gpu_dedicated_mb);
                core_.text_slot[EngineCore::text_slot_index(NV_WIDGET_PROCTOP)].dirty = true;
                return;
            }
            case NV_PROCTOP_CORES: {
                int start = cmd.a[0];
                int count = cmd.a[1];
                if (count > 0 && count <= 200 && start >= 0) {
                    unsigned values[200];
                    for (int i = 0; i < count; ++i) {
                        unsigned lo = unsigned(cmd.path[2 * i]);
                        unsigned hi = unsigned(cmd.path[2 * i + 1]);
                        values[i] = std::min(lo | (hi << 16), 100u);
                    }
                    tree_.set_proctop_cores(start, count, values);
                } else {
                    tree_.set_proctop_cores(0, 0, nullptr);
                }
                core_.text_slot[EngineCore::text_slot_index(NV_WIDGET_PROCTOP)].dirty = true;
                return;
            }
            case NV_PROCTOP_STAT: {
                uint32_t w[16] = {};
                for (int i = 0; i < 16; ++i) {
                    w[i] = uint32_t(cmd.path[2 * i]) | (uint32_t(cmd.path[2 * i + 1]) << 16);
                }
                DCompTree::ProcTopStat st;
                st.valid = w[0] > 0;
                st.procs = int(w[0]);
                st.threads = int(w[1]);
                st.handles = int(w[2]);
                st.cpu = float(w[3]) / 10.f;
                st.mem_used_mb = float(w[4]);
                st.mem_total_mb = float(w[5]);
                st.gpu = w[6] == 0xffff ? -1.f : float(w[6]) / 10.f;
                st.disk_kbps = float(w[7]);
                st.net_in_kbps = float(w[8]);
                st.net_out_kbps = float(w[9]);
                st.levels[0] = int(w[10] & 0xf);
                st.levels[1] = int((w[10] >> 4) & 0xf);
                st.levels[2] = int((w[10] >> 8) & 0xf);
                st.disk_total_mb = w[11];
                st.disk_free_mb = w[12];
                st.commit_used_mb = w[13];
                st.commit_total_mb = w[14];
                st.uptime_sec = w[15];
                tree_.set_proctop_stat(st);
                core_.text_slot[EngineCore::text_slot_index(NV_WIDGET_PROCTOP)].dirty = true;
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

    // One physical display's own wallpaper (`NV_SET_MEDIA_SLOT`).
    //
    // The picture lives here rather than in a shared player so each monitor can
    // hold a different one at the same time; the DComp surface is still one
    // shared surface, and the painter clips each slot into its monitor rect.
    // A video slot instead gets its own swapchain layer sized to that monitor.
    struct MediaSlot {
        int monitor = 0;             // 1-based display index
        MediaMode mode = MEDIA_NONE;
        int effect = NV_EFFECT_NONE; // overlay id (NV_EFFECT_*), per slot
        int effect_speed = 1000;     // permille (1000 = 1.0x)
        ImagePlayer image;
        const void* last_frame = nullptr;
        ULONGLONG last_paint = 0;

        // Video half of the slot: its own Media Foundation engine presenting
        // into this monitor's swapchain layer.
        std::unique_ptr<MediaPlayer> video;
        std::unique_ptr<EngineNotify> video_notify;
        ULONGLONG video_open_tick = 0;
        bool video_got_frame = false;
        size_t layer = 0;            // slot layer index in DCompTree
        int media_w = 0;             // layer size (monitor rect)
        int media_h = 0;
    };

    // Per-display wallpapers live beside the legacy whole-desktop one; a
    // command for either mode retires the other so both can never draw.
    void clear_media_slots() {
        if (media_slots_.empty()) return;
        for (auto& entry : media_slots_) retire_slot_video(entry.second);
        media_slots_.clear();
        tree_.release_all_slot_layers();
        NV_LOG_INFO(L"per-display slots cleared (whole-desktop media requested)");
    }

    void apply_media(const NvCmd& cmd) {
        clear_media_slots();
        std::wstring path = cmd.path;
        bool demo_requested = (cmd.flags & NV_SET_MEDIA_FLAGS_DEMO) != 0;
        // Overlay effect for the still wallpaper: the picture stays put, the
        // clouds drift over it. a[3] carries the drift speed in permille.
        bool clouds_requested = (cmd.flags & NV_SET_MEDIA_FLAGS_CLOUDS) != 0;
        if (cmd.a[3] > 0) {
            image_effect_speed_ = cmd.a[3] > 4000 ? 4000 : cmd.a[3];
        }
        MediaMode mode = (demo_ || demo_requested) ? MEDIA_DEMO : mode_for_path(path);
        core_.mode.store(mode);
        image_clouds_ = clouds_requested && mode == MEDIA_IMAGE;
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

    // Stop a slot's player and give its swapchain layer back. Safe to call on a
    // slot that never had video.
    void retire_slot_video(MediaSlot& slot) {
        if (slot.video) slot.video->close();
        if (slot.video_notify) slot.video_notify->Release();
        slot.video.reset();
        slot.video_notify.reset();
        if (slot.mode == MEDIA_VIDEO) {
            tree_.release_slot_layer(slot.layer);
            slot.mode = MEDIA_NONE;
        }
    }

    // Apply one per-display wallpaper. Slots are keyed by the 1-based monitor
    // index in EnumDisplayMonitors order, which is exactly how the widget
    // anchors (`anchor_for`) address a display.
    void apply_media_slot(const NvCmd& cmd) {
        const int index = static_cast<int>(cmd.monitor);
        if (index <= 0) {
            if (cmd.path[0] == 0) {
                NV_LOG_INFO(L"NV_SET_MEDIA_SLOT: clearing every display slot");
                media_slots_.clear();
                tree_.show_media_surface(false);
                tree_.commit();
            }
            return;
        }

        auto it = media_slots_.find(index);
        if (it == media_slots_.end()) {
            it = media_slots_.emplace(index, MediaSlot{}).first;
        }
        MediaSlot& slot = it->second;
        slot.monitor = index;
        std::wstring path = cmd.path;
        if (cmd.a[3] > 0) slot.effect_speed = std::min(cmd.a[3], 4000);
        // The effect id travels in `rgba`; the legacy CLOUDS flag still means
        // "clouds" for callers that predate the id.
        int effect = static_cast<int>(cmd.rgba);
        if (effect == NV_EFFECT_NONE && (cmd.flags & NV_SET_MEDIA_FLAGS_CLOUDS)) {
            effect = NV_EFFECT_CLOUDS;
        }
        slot.effect = effect;

        if (path.empty()) {
            NV_LOG_INFO(L"slot %d cleared", index);
            // Erase rather than mark empty: a fully cleared desktop must fall
            // back to "no slots", otherwise the painter would keep covering
            // every monitor with opaque black.
            retire_slot_video(slot);
            media_slots_.erase(it);
            paint_media_slots();
            if (media_slots_.empty()) tree_.show_media_surface(false);
            tree_.commit();
            return;
        }

        MediaMode mode = mode_for_path(path);

        if (mode == MEDIA_VIDEO) {
            slot.image.close();
            RECT sr{};
            bool have_rect = index >= 1 && size_t(index) <= image_screen_rects_.size();
            if (have_rect) sr = image_screen_rects_[index - 1];
            int rect_w = have_rect ? int(sr.right - sr.left) : tree_.width();
            int rect_h = have_rect ? int(sr.bottom - sr.top) : tree_.height();
            int mw = std::max(1, rect_w);
            int mh = std::max(1, rect_h);
            slot.media_w = mw;
            slot.media_h = mh;
            slot.layer = size_t(index - 1);

            if (!slot.video) {
                slot.video = std::make_unique<MediaPlayer>();
                slot.video_notify = std::make_unique<EngineNotify>();
                slot.video->init(dxgi_manager_.Get(), slot.video_notify.get());
            }
            if (!tree_.ensure_slot_layer(slot.layer, UINT(mw), UINT(mh))) {
                NV_LOG_ERR(L"slot %d: could not create its swapchain layer", index);
                slot.mode = MEDIA_NONE;
                return;
            }
            float ox = have_rect ? float(std::max(0L, sr.left)) : 0.f;
            float oy = have_rect ? float(std::max(0L, sr.top)) : 0.f;
            tree_.set_slot_layer_offset(slot.layer, ox, oy);

            if (slot.video->open(path)) {
                NV_LOG_INFO(L"slot %d opened video: %s (%dx%d)", index, path.c_str(), mw, mh);
                slot.mode = MEDIA_VIDEO;
                slot.video_open_tick = GetTickCount64();
                slot.video_got_frame = false;
                tree_.show_media_surface(true);  // other slots may hold images
            } else {
                NV_LOG_ERR(L"slot %d: video open failed: %s", index, path.c_str());
                slot.mode = MEDIA_NONE;
                slot.video->close();
                tree_.release_slot_layer(slot.layer);
            }
            return;
        }

        if (mode != MEDIA_IMAGE) {
            NV_LOG_WARN(L"slot %d: unsupported media type (%s)", index, path.c_str());
            slot.mode = MEDIA_NONE;
            retire_slot_video(slot);
            slot.image.close();
            return;
        }

        retire_slot_video(slot);
        if (slot.image.open(tree_.d2d(), path)) {
            NV_LOG_INFO(L"slot %d opened image: %s", index, path.c_str());
            slot.mode = MEDIA_IMAGE;
            slot.last_frame = nullptr;  // force a repaint
            tree_.show_media_surface(true);
            paint_media_slots();
            tree_.commit();
        } else {
            NV_LOG_ERR(L"slot %d: image open failed: %s", index, path.c_str());
            slot.mode = MEDIA_NONE;
            slot.image.close();
        }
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
        const std::vector<RECT>* screens;  // window-local client rects, one per monitor
        ULONGLONG now_ms;
        CloudLayer* clouds;      // nullptr = no overlay effect
        float effect_speed;      // 1.0 = reference drift speed
    };

    // Per-screen wallpaper painter. The old code drew ONE image stretched over
    // the whole virtual-screen bounding box (6960x2169 here) and let each
    // display show an arbitrary crop of that stretched frame — on mixed-DPI
    // setups with a portrait panel this reads as "the wallpaper is misaligned".
    // Instead we draw the full frame independently into every monitor's rect,
    // preserving aspect ratio (cover), so each screen shows a complete,
    // correctly-proportioned picture.
    //
    // The picture is COMPLETELY STATIC - no zoom, no pan, nothing that moves
    // the artwork. The only motion on screen is the cloud layer painted on
    // top: a procedurally generated, seamlessly tileable texture that drifts
    // across the frame (see cloud_layer.h). No decoder, no runtime, no new
    // DLLs - pure D2D.
    static void image_painter(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
        auto* p = static_cast<ImagePaintCtx*>(user);
        ID2D1Bitmap* bmp = p->player->current_frame();
        if (!bmp) return;

        ctx->BeginDraw();
        ctx->Clear(D2D1_COLOR_F{0, 0, 0, 1});

        // Draw into each physical monitor's region of the shared surface.
        // Screens are window-local client rects; clip each to the surface so a
        // stale/torn monitor list can never wrap a picture into the void.
        if (p->screens && !p->screens->empty()) {
            for (const RECT& sr : *p->screens) {
                float left = float(std::max(0L, sr.left));
                float top = float(std::max(0L, sr.top));
                float right = float(std::min<LONG>(sr.right, LONG(size.width)));
                float bottom = float(std::min<LONG>(sr.bottom, LONG(size.height)));
                if (right <= left || bottom <= top) continue;
                float mw = right - left;
                float mh = bottom - top;
                // zoom = 1, pan = 0: the artwork is placed, never moved.
                D2D1_RECT_F cov = p->player->cover_rect(mw, mh);
                D2D1_RECT_F dst{cov.left + left, cov.top + top,
                                cov.right + left, cov.bottom + top};
                ctx->PushAxisAlignedClip(D2D1_RECT_F{left, top, right, bottom},
                                         D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                ctx->DrawBitmap(bmp, dst, 1.f, D2D1_INTERPOLATION_MODE_LINEAR);
                ctx->PopAxisAlignedClip();
            }
        } else {
            // No monitor list (fallback): single full-surface cover.
            D2D1_RECT_F cov = p->player->cover_rect(size.width, size.height);
            ctx->DrawBitmap(bmp, cov, 1.f, D2D1_INTERPOLATION_MODE_LINEAR);
        }

        // Drifting clouds over the static picture - the only motion.
        if (p->clouds) p->clouds->paint(ctx, size, p->now_ms, p->effect_speed);

        ctx->EndDraw();
    }

    void paint_media_frame() {
        // The cloud tile is built lazily on the first repaint: the D2D device
        // only exists once the tree is up.
        CloudLayer* clouds = nullptr;
        if (image_clouds_ && clouds_.ensure(tree_.d2d())) {
            clouds = &clouds_;
        }
        ImagePaintCtx p{&image_, &image_screen_rects_, GetTickCount64(), clouds,
                        float(image_effect_speed_) / 1000.f};
        tree_.begin_media_surface_paint(image_painter, &p);
    }

    struct SlotPaintCtx {
        // Non-const: ImagePlayer::current_frame() advances the GIF clock.
        std::map<int, MediaSlot>* slots;
        const std::vector<RECT>* screens;  // window-local client rects, one per monitor
        ULONGLONG now_ms;
        CloudLayer* clouds;                // shared tile/brush, nullptr = unavailable
        ParticleLayer* particles;          // rain/snow/dust, nullptr = unavailable
    };

    // Paint one slot's overlay effect inside its clip. Effects paint over the
    // picture only — the artwork is never zoomed, panned or otherwise moved.
    static void paint_slot_effect(ID2D1DeviceContext* ctx, const MediaSlot& slot,
                                  float width, float height, ULONGLONG now_ms,
                                  CloudLayer* clouds, ParticleLayer* particles) {
        switch (slot.effect) {
            case NV_EFFECT_CLOUDS:
                if (clouds) {
                    clouds->paint(ctx, D2D1_SIZE_F{width, height}, now_ms,
                                  float(slot.effect_speed) / 1000.f);
                }
                break;
            case NV_EFFECT_RAIN:
            case NV_EFFECT_SNOW:
            case NV_EFFECT_DUST:
                if (particles) {
                    particles->paint(ctx, D2D1_SIZE_F{width, height}, now_ms,
                                     float(slot.effect_speed) / 1000.f,
                                     static_cast<ParticleLayer::Kind>(slot.effect));
                }
                break;
            default:
                break;  // NV_EFFECT_NONE: a deliberately still frame
        }
    }

    // Draw every monitor's own wallpaper into that monitor's rect. Slots with
    // no content (or no matching monitor rect) are skipped, so a screen can be
    // left to the shell wallpaper while the others show theirs.
    static void slot_image_painter(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
        auto* p = static_cast<SlotPaintCtx*>(user);
        ctx->BeginDraw();
        // Transparent, not black: a monitor with no slot (or one playing a
        // video, whose swapchain sits below this surface) keeps showing the
        // shell wallpaper and its icons instead of an opaque rectangle.
        ctx->Clear(D2D1_COLOR_F{0, 0, 0, 0});

        if (p->screens) {
            for (size_t i = 0; i < p->screens->size(); ++i) {
                auto it = p->slots->find(static_cast<int>(i) + 1);
                if (it == p->slots->end()) continue;
                MediaSlot& slot = it->second;
                if (slot.mode != MEDIA_IMAGE) continue;
                ID2D1Bitmap* bmp = slot.image.current_frame();
                if (!bmp) continue;

                RECT sr = (*p->screens)[i];
                float left = float(std::max(0L, sr.left));
                float top = float(std::max(0L, sr.top));
                float right = float(std::min<LONG>(sr.right, LONG(size.width)));
                float bottom = float(std::min<LONG>(sr.bottom, LONG(size.height)));
                if (right <= left || bottom <= top) continue;
                float mw = right - left;
                float mh = bottom - top;

                D2D1_RECT_F cov = slot.image.cover_rect(mw, mh);
                D2D1_RECT_F dst{cov.left + left, cov.top + top,
                                cov.right + left, cov.bottom + top};
                ctx->PushAxisAlignedClip(D2D1_RECT_F{left, top, right, bottom},
                                         D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                ctx->DrawBitmap(bmp, dst, 1.f, D2D1_INTERPOLATION_MODE_LINEAR);
                // Each monitor gets its own weather: the effect restarts per
                // screen, which reads as an independent atmosphere rather than
                // one giant field spanning the whole desktop.
                paint_slot_effect(ctx, slot, mw, mh, p->now_ms, p->clouds, p->particles);
                ctx->PopAxisAlignedClip();
            }
        }

        ctx->EndDraw();
    }

    void paint_media_slots() {
        CloudLayer* clouds = nullptr;
        if (clouds_.ensure(tree_.d2d())) clouds = &clouds_;
        // The particle brushes are shared too; `ensure` picks the kind on first
        // use and is cheap to repeat while the kind has not changed.
        ParticleLayer* particles = nullptr;
        for (const auto& entry : media_slots_) {
            int effect = entry.second.effect;
            if (effect == NV_EFFECT_RAIN || effect == NV_EFFECT_SNOW ||
                effect == NV_EFFECT_DUST) {
                if (particles_.ensure(tree_.d2d(),
                                      static_cast<ParticleLayer::Kind>(effect))) {
                    particles = &particles_;
                }
                break;
            }
        }
        SlotPaintCtx p{&media_slots_, &image_screen_rects_, GetTickCount64(), clouds,
                       particles};
        tree_.begin_media_surface_paint(slot_image_painter, &p);
    }

    // Pump one slot's Media Foundation engine into its own swapchain layer.
    // Mirrors the whole-desktop video path; a slot that never produces a frame
    // retires itself rather than leaving a black rectangle on that screen.
    // Keep a video slot's swapchain layer in step with its monitor.
    //
    // A resolution or DPI change resizes the window without anyone re-applying
    // the wallpaper; a layer left at the old size would show a stretched frame
    // forever. `ensure_slot_layer` is a no-op while the size matches, so this
    // costs two comparisons per slot per tick.
    void fit_slot_layer(MediaSlot& slot) {
        if (slot.monitor < 1) return;
        size_t index = size_t(slot.monitor) - 1;
        if (index >= image_screen_rects_.size()) return;
        const RECT& sr = image_screen_rects_[index];
        int width = std::max(1, int(sr.right - sr.left));
        int height = std::max(1, int(sr.bottom - sr.top));
        tree_.ensure_slot_layer(
            slot.layer, UINT(width), UINT(height));
        tree_.set_slot_layer_offset(
            slot.layer, float(std::max(0L, sr.left)), float(std::max(0L, sr.top)));
        slot.media_w = width;
        slot.media_h = height;
    }

    void pump_slot_video(MediaSlot& slot, ULONGLONG now) {
        EngineNotify* notify = slot.video_notify.get();
        if (!slot.video || !notify) return;
        fit_slot_layer(slot);

        if (notify->error.load()) {
            NV_LOG_WARN(L"slot %d: media engine error", slot.monitor);
            retire_slot_video(slot);
            return;
        }
        if (!slot.video_got_frame && now - slot.video_open_tick > 8000) {
            NV_LOG_WARN(L"slot %d: video produced no frame within 8s", slot.monitor);
            retire_slot_video(slot);
            return;
        }
        if (notify->can_play.load() && !slot.video->playing()) {
            slot.video->play();
            notify->can_play.store(false);
        }
        if (notify->ended.load()) {
            notify->ended.store(false);
            if (slot.video->ready()) slot.video->play();  // SetLoop is primary; this is backup
        }
        if (slot.video->on_stream_tick()) {
            ID3D11Texture2D* dst = tree_.slot_layer_back_buffer(slot.layer);
            RECT rc{0, 0, slot.media_w, slot.media_h};
            if (dst && slot.video->transfer_frame(dst, rc)) {
                tree_.present_slot_layer(slot.layer, 1);
                core_.present_frames.fetch_add(1);
                slot.video_got_frame = true;
            } else {
                core_.dropped.fetch_add(1);
            }
        }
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
        // Kept alive for the whole session: every video player, including one
        // per display slot, shares this single manager.
        UINT token = 0;
        if (SUCCEEDED(MFCreateDXGIDeviceManager(&token, dxgi_manager_.GetAddressOf()))) {
            dxgi_manager_->ResetDevice(tree_.d3d(), token);
            media_.init(dxgi_manager_.Get(), notify_);
        } else {
            NV_LOG_ERR(L"MFCreateDXGIDeviceManager failed");
        }
        tree_ready_.store(true);
        tree_.set_proctop_view(load_proctop_view());

        ULONGLONG last_demo_paint = 0;
        ULONGLONG last_clock_minute = (ULONGLONG)-1;
        ULONGLONG last_proctop_view_check = 0;
        const void* last_image_frame = nullptr;
        ULONGLONG last_image_paint = 0;

        // Monitor rects in SCREEN coordinates, translated to window-local
        // coordinates on use (the window covers the Progman parent's client
        // area, whose screen origin is the window's own origin — not the
        // virtual screen's). Used for per-widget display anchoring.
        std::vector<RECT> monitor_rects;
        std::vector<RECT> work_rects;
        struct MonCollect {
            std::vector<RECT>* full;
            std::vector<RECT>* work;
        };
        auto refresh_monitors = [&]() {
            monitor_rects.clear();
            work_rects.clear();
            MonCollect mc{&monitor_rects, &work_rects};
            EnumDisplayMonitors(
                nullptr, nullptr,
                [](HMONITOR mon, HDC, LPRECT rc, LPARAM lp) -> BOOL {
                    auto* m = reinterpret_cast<MonCollect*>(lp);
                    m->full->push_back(RECT{rc->left, rc->top, rc->right, rc->bottom});
                    MONITORINFO mi{};
                    mi.cbSize = sizeof(mi);
                    // rcWork excludes the taskbar (and any appbar), so widgets
                    // can stay inside the usable desktop like taskinformer.
                    m->work->push_back(GetMonitorInfoW(mon, &mi) ? RECT{mi.rcWork.left,
                                                                        mi.rcWork.top,
                                                                        mi.rcWork.right,
                                                                        mi.rcWork.bottom}
                                                                  : m->full->back());
                    return TRUE;
                },
                reinterpret_cast<LPARAM>(&mc));
            // Snapshot the monitors in window-local client coords for the image
            // wallpaper painter. The window rect is the whole virtual screen,
            // so subtracting its origin converts screen -> client pixels.
            RECT wr{};
            GetWindowRect(window_, &wr);
            image_screen_rects_.clear();
            image_screen_rects_.reserve(monitor_rects.size());
            for (const RECT& mr : monitor_rects) {
                image_screen_rects_.push_back(RECT{mr.left - wr.left, mr.top - wr.top,
                                                    mr.right - wr.left, mr.bottom - wr.top});
            }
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
        auto anchor_work_for = [&](int monitor_id) -> RECT {
            RECT wr{};
            GetWindowRect(window_, &wr);
            if (monitor_id <= 0 || monitor_id > (int)work_rects.size()) {
                return anchor_for(monitor_id);
            }
            const RECT& mr = work_rects[monitor_id - 1];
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
            // Band-geometry watchdog (raised desktop): the top-level band must
            // cover EXACTLY the virtual screen. It used to check only the
            // origin, so a window that something had resized to Progman's
            // client area (measured here: 3480x1085 across two of three
            // monitors) kept getting its origin repaired while staying short —
            // the primary monitor then showed the shell wallpaper and none of
            // the per-display slots, which reads as "nothing changed".
            if (host_.topology() == NV_TOPOLOGY_LAYERED && host_.is_attached(window_)) {
                RECT wr{};
                if (GetWindowRect(window_, &wr)) {
                    int vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                    int vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                    int vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
                    int vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
                    bool bad = wr.left != vx || wr.top != vy ||
                               (wr.right - wr.left) != vw ||
                               (wr.bottom - wr.top) != vh;
                    if (bad) {
                        NV_LOG_WARN(L"band geometry %d,%d %dx%d -> virtual %d,%d %dx%d",
                                    wr.left, wr.top, wr.right - wr.left, wr.bottom - wr.top,
                                    vx, vy, vw, vh);
                        SetWindowPos(window_, HWND_BOTTOM, vx, vy, vw, vh,
                                     SWP_NOACTIVATE);
                        refresh_monitors();
                    }
                }
            }
            // Client-area tracking for the media surface; a resize also
            // rebuilds the tree and re-reads the display topology below.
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
                if (rmode == MEDIA_VIDEO) {
                    // The video swapchain may predate this resize (boot-time
                    // 100x100 race: media opens before the geometry lands).
                    // Rebuild it at the new size or the video never shows.
                    tree_.ensure_video_swapchain();
                }
                if (rmode == MEDIA_IMAGE && image_.valid()) paint_media_frame();
                refresh_monitors();                 // display topology may have changed
                last_clock_minute = (ULONGLONG)-1;  // force clock repaint
                core_.lyric_fade_bucket = -1;       // force lyric repaint
                for (auto& slot : core_.text_slot) slot.dirty = true;  // text widgets
                core_.boxes_dirty = true;           // force organizer boxes repaint
            }

            // --- live proctop display switches (engine.ini [proctop]) ------
            ULONGLONG view_now = GetTickCount64();
            if (view_now - last_proctop_view_check >= 1000) {
                last_proctop_view_check = view_now;
                auto view = load_proctop_view();
                if (view != tree_.proctop_view()) {
                    tree_.set_proctop_view(view);
                    core_.text_slot[EngineCore::text_slot_index(NV_WIDGET_PROCTOP)].dirty = true;
                }
            }

            int mode = core_.mode.load();

            uint32_t pause = power_.evaluate();
            if (core_.manual_pause.load()) pause |= NV_PAUSE_MANUAL;
            if (hidden_) pause |= NV_PAUSE_HIDDEN;
            // Per-display wallpapers own the surface too, so an idle global
            // slot must not be reported as "no media".
            if (mode == MEDIA_NONE && media_slots_.empty()) pause |= NV_PAUSE_NOMEDIA;
            core_.pause_mask.store(pause);

            // "no media" is a state, not a pause: in overlay mode the engine
            // owns no wallpaper but still paints its widget layers over the
            // shell's own wallpaper. Only a hard pause (power / hidden /
            // manual) stops the loop.
            uint32_t hard_pause = pause & ~static_cast<uint32_t>(NV_PAUSE_NOMEDIA);
            if (mode == MEDIA_NONE) {
                // Widget-only overlay: a fullscreen game on the primary must
                // not blank the widget panel on another monitor. Keep hard
                // stops (hidden/manual/lock/power) but ignore fullscreen.
                hard_pause &= ~static_cast<uint32_t>(NV_PAUSE_FULLSCREEN);
            }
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

            if (!media_slots_.empty()) {
                // Per-display wallpapers: images share one surface (painted
                // here), videos run on their own swapchain layer. Repaint the
                // surface when any slot changed its frame (a GIF step or a new
                // picture) or when an overlay effect is due (~15 fps).
                ULONGLONG now = GetTickCount64();
                bool dirty = false;
                bool busy = false;
                for (auto& entry : media_slots_) {
                    MediaSlot& slot = entry.second;
                    if (slot.mode == MEDIA_VIDEO) {
                        busy = true;
                        pump_slot_video(slot, now);
                    } else if (slot.mode == MEDIA_IMAGE) {
                        const void* frame = slot.image.current_frame();
                        if (frame != slot.last_frame) {
                            slot.last_frame = frame;
                            slot.last_paint = now;
                            dirty = true;
                        } else if (slot.effect != NV_EFFECT_NONE &&
                                   now - slot.last_paint >= 66) {
                            slot.last_paint = now;
                            dirty = true;
                        }
                        if (slot.effect != NV_EFFECT_NONE) busy = true;
                    }
                }
                if (dirty) {
                    paint_media_slots();
                    tree_.commit();
                    // A still/slot frame is a presented frame too: `frames` is
                    // what the daemon's first-frame wait looks at, and without
                    // counting these it stayed 0 forever in still-wallpaper
                    // mode, so the raised-desktop icon hide never engaged.
                    core_.present_frames.fetch_add(1);
                }
                Sleep(busy ? 6 : 15);
            } else if (mode == MEDIA_NONE) {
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
                ULONGLONG now = GetTickCount64();
                // A GIF frame change must repaint immediately regardless of the
                // effect clock; a static image only repaints at the animation
                // cadence (the drifting cloud layer). With the effect off, paint once per frame
                // change and idle — zero recomposition for a still picture.
                bool frame_changed = frame != last_image_frame;
                bool effect_due = image_clouds_ && now - last_image_paint >= 66;
                if (frame_changed || effect_due) {
                    last_image_frame = frame;
                    last_image_paint = now;
                    paint_media_frame();
                    tree_.commit();
                    core_.present_frames.fetch_add(1);  // see the slot branch note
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
                    core_.present_frames.fetch_add(1);
                }
                Sleep(15);
            } else {
                // Idle: no media surface to drive. While a widget drag is in
                // flight, spin at 10ms so the widget follows the cursor.
                Sleep(core_.drag_active.load(std::memory_order_relaxed) ? 10 : 250);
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
                core_.overlays_dirty = true;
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
                    core_.overlays_dirty = true;
                }
            }
            for (int i = 0; i < EngineCore::TEXT_SLOT_COUNT; ++i) {
                auto& slot = core_.text_slot[i];
                if (slot.enabled && slot.dirty) {
                    slot.dirty = false;
                    if (slot.content.empty()) {
                        tree_.clear_text_widget(i);
                    } else {
                        // The dashboard must stay inside the work area: the
                        // taskbar and Start menu live below it.
                        bool is_proctop = i == int(NV_WIDGET_PROCTOP) - int(NV_WIDGET_TEXT);
                        RECT anchor = is_proctop ? anchor_work_for(slot.monitor)
                                                 : anchor_for(slot.monitor);
                        tree_.draw_text_widget(i, slot.content.c_str(), slot.align,
                                               slot.scale / 1000.0, &anchor);
                    }
                    tree_.commit();
                    core_.overlays_dirty = true;
                }
            }
            // The input overlays follow the hit rects: re-park them once per
            // loop iteration when any widget repainted (draw or clear).
            if (core_.overlays_dirty.exchange(false)) {
                PostMessageW(window_, kMsgOverlaysDirty, 0, 0);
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

        for (auto& entry : media_slots_) retire_slot_video(entry.second);
        media_slots_.clear();
        tree_.release_all_slot_layers();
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
        if (!media_slots_.empty()) {
            // Report the whole-desktop fields for the global slot only; the
            // per-display count tells the shell how many screens have one.
            bool any_image = false;
            uint32_t active = 0;
            for (const auto& entry : media_slots_) {
                if (entry.second.mode == MEDIA_IMAGE) {
                    any_image = true;
                    active += 1;
                }
            }
            s.slots_active = active;
            s.media_kind = any_image ? NV_MEDIA_IMAGE : NV_MEDIA_NONE;
            wcscpy_s(s.decoder, any_image ? L"wic" : L"");
        } else {
            s.slots_active = 0;
            switch (mode) {
                case MEDIA_VIDEO: s.media_kind = NV_MEDIA_VIDEO; wcscpy_s(s.decoder, L"mf"); break;
                case MEDIA_IMAGE:
                    s.media_kind = image_.is_gif() ? NV_MEDIA_GIF : NV_MEDIA_IMAGE;
                    wcscpy_s(s.decoder, L"wic");
                    break;
                case MEDIA_DEMO: s.media_kind = NV_MEDIA_DEMO; wcscpy_s(s.decoder, L"demo"); break;
                default: s.media_kind = NV_MEDIA_NONE; s.decoder[0] = 0; break;
            }
        }
        pipe_.publish_stats(s);
    }

    static LRESULT CALLBACK wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        Engine& e = instance();
        if (msg == g_msgTaskbarCreated) {
            // explorer restarted: the WorkerW tree is gone
            e.mount_now();
            return 0;
        }
        switch (msg) {
            case WM_NCHITTEST:
                // The engine window is the desktop wallpaper band: it must
                // never take mouse input. Returning HTTRANSPARENT lets the
                // window below (the real desktop, or the app under the
                // pointer) provide both the messages and its own cursor, so
                // I-beam / hand / resize cursors keep working everywhere.
                return HTTRANSPARENT;
            case WM_SETCURSOR:
                // Never pin a cursor here: returning TRUE would force the
                // arrow for the whole desktop band. Default processing is
                // correct once hit-testing is transparent.
                return DefWindowProcW(hwnd, msg, wp, lp);
            case WM_TIMER:
                if (wp == 1) e.on_timer_tick();
                else if (wp == 2) e.on_layer_tick();
                return 0;
            case kMsgLayerDirty:
                e.on_layer_tick();
                return 0;
            case kMsgOverlaysDirty:
                e.sync_widget_overlays();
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
                e.mount_now();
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
    HWND input_ = nullptr;   // invisible click target over the proctop card
    HWND widget_input_[NV_WIDGET_LAST_GENERIC + 1] = {};  // per-widget overlays
    bool widget_dragging_ = false;      // main thread only
    int widget_drag_kind_ = -1;         // kind being dragged
    int widget_hover_kind_ = -1;        // kind under the pointer
    POINT widget_drag_origin_{};        // cursor position when the drag started
    int widget_drag_start_x_ = 0;       // widget offset when the drag started
    int widget_drag_start_y_ = 0;
    HINSTANCE hinstance_ = GetModuleHandleW(nullptr);
    HANDLE mutex_ = nullptr;
    HANDLE render_thread_ = nullptr;
    HANDLE wait_thread_ = nullptr;
    HANDLE exit_watch_ = nullptr;
    HANDLE hook_thread_ = nullptr;
    DWORD hook_thread_id_ = 0;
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
    // Per-monitor client rects (snapshot for the image painter, written on the
    // main thread by refresh_monitors, read on the render thread). Used to draw
    // a complete, aspect-correct image on every screen instead of stretching
    // one frame over the whole virtual-screen bounding box.
    std::vector<RECT> image_screen_rects_;
    // Cloud overlay for the still wallpaper: the picture itself never moves,
    // the clouds drift over it. Driven by NV_SET_MEDIA (flags bit2 + a[3]).
    bool image_clouds_ = false;
    // Cloud drift speed in permille (1000 = 1.0x reference speed).
    int image_effect_speed_ = 1000;
    // Window currently parked in the topmost band (desktop shown, no apps up).
    HWND layer_anchor_ = nullptr;
    // Set on remount so on_layer_tick() reapplies the band even when the
    // computed state equals the cached one (see mount_now).
    bool layer_needs_refresh_ = false;
    // Debug: NVDESK_FORCE_DESKTOP_LAYER=1 pins the topmost band so the
    // show-desktop layer can be inspected without emptying the desktop.
    bool force_layer_top_ = false;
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
    // Per-display wallpapers (NV_SET_MEDIA_SLOT), keyed by 1-based monitor
    // index. Empty while the whole-desktop media path owns the surface.
    std::map<int, MediaSlot> media_slots_;
    /// MF DXGI manager shared by the whole-desktop player and every slot
    /// player; wraps our D3D11 device so TransferVideoFrame is zero-copy.
    wrl::ComPtr<IMFDXGIDeviceManager> dxgi_manager_;
    CloudLayer clouds_;   // render thread only (procedural cloud texture)
    ParticleLayer particles_;  // rain / snow / dust brushes + shared gradient
    EngineNotify* notify_ = nullptr;  // render thread only
};

// ---------------------------------------------------------------------------

int WINAPI wWinMain(HINSTANCE hinst, HINSTANCE, PWSTR cmdline, int) {
    // The engine covers a multi-monitor desktop whose monitors can have
    // different DPI scales. Without awareness, Windows hands us virtualized
    // coordinates: hit-testing then uses the raw USER32 rect while DWM
    // renders the surfaces scaled elsewhere, so widget overlays, popups and
    // the wallpaper itself all drift apart on mixed-DPI machines. v2 context
    // keeps every coordinate physical and per-monitor correct.
    if (HMODULE user32 = GetModuleHandleW(L"user32.dll")) {
        using SetCtxFn = BOOL(WINAPI*)(DPI_AWARENESS_CONTEXT);
        if (auto set_ctx = reinterpret_cast<SetCtxFn>(
                GetProcAddress(user32, "SetProcessDpiAwarenessContext"))) {
            if (!set_ctx(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)) {
                // Fails only when the embedded manifest already set the
                // context — which is the expected path. Anything else means
                // we still run DPI-virtualized; say so loudly.
                NV_LOG_WARN(L"SetProcessDpiAwarenessContext(PMv2) failed win32=%lu",
                            GetLastError());
            }
        }
    }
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
