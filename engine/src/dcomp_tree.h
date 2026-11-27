#pragma once
#include <windows.h>
#include <wrl/client.h>
#include <d3d11.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <dcomp.h>
#include <d2d1_1.h>
#include <d2d1_1helper.h>
#include <dwrite.h>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>
#include "nvdesk_abi.h"

namespace wrl = Microsoft::WRL;

// One device, one DComp tree, one vblank cadence (architecture rule from the
// research report): the wallpaper visual, the image/GIF visual and the text
// layers (clock, lyrics) are all visuals of a single IDCompositionDevice
// targeting the desktop window's HWND.
class DCompTree {
public:
    bool init(HWND window, int width, int height);
    // Create the DComp target AFTER the window is positioned and shown by the
    // mount. topmost=FALSE always — a child target with topmost=TRUE never
    // composes and poisons GDI captures (measured on 25H2; desktop_host.h).
    bool attach_target(bool topmost);
    bool target_attached() const { return target_attached_; }
    void shutdown();

    bool valid() const { return device_ != nullptr; }
    int width() const { return width_; }
    int height() const { return height_; }

    // --- video path -------------------------------------------------------
    ID3D11Texture2D* back_buffer();          // current back buffer for TransferVideoFrame
    void present_video(int sync_interval);   // Present the video swapchain
    void release_video_swapchain();          // free presentation resources while paused
    bool ensure_video_swapchain();           // recreate after release (pause/resume)
    bool video_swapchain_alive() const { return swapchain_ != nullptr; }

    // Per-display video layers (`NV_SET_MEDIA_SLOT` with a video path). Each is
    // its own composition swapchain sized and offset to one monitor's rect, so
    // the still-image path above stays untouched. Index 0 is the first slot.
    bool ensure_slot_layer(size_t index, UINT width, UINT height);
    ID3D11Texture2D* slot_layer_back_buffer(size_t index);
    void present_slot_layer(size_t index, int sync_interval);
    void release_slot_layer(size_t index);
    void release_all_slot_layers();
    size_t slot_layer_count() const { return slot_layers_.size(); }
    void set_slot_layer_offset(size_t index, float x, float y);

    // --- image / gif / demo path ------------------------------------------
    // Draw callback receives a D2D context targeted at the media surface sized
    // (width, height).
    using PaintFn = void (*)(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user);
    void begin_media_surface_paint(PaintFn fn, void* user);
    void show_media_surface(bool show);      // false hides the image visual (video mode)

    // --- text layers -------------------------------------------------------
    // Redraw only when content changed; callers own change detection.
    // `anchor` (client-area rect, nullptr = whole window) confines the align
    // math to one monitor's region for multi-display anchor (NvCmd.monitor).
    void draw_clock(const wchar_t* text, int align, double scale, const RECT* anchor);
    void clear_clock();   // blank the layer (widget hidden) + drop the hit rect
    void draw_lyric_current(const wchar_t* text, float alpha, int align, double scale,
                            const RECT* anchor);
    void draw_lyric_next(const wchar_t* text, int align, double scale, const RECT* anchor);
    void clear_lyric_next();
    void clear_lyrics();
    // `slot` 0..NVDESK_TEXT_SLOT_COUNT-1 maps to the generic widget kinds
    // (NV_WIDGET_TEXT..NV_WIDGET_LAST_GENERIC) fed via NV_TEXT_FEED. Text: \n = line break.
    void draw_text_widget(int slot, const wchar_t* text, int align, double scale,
                          const RECT* anchor);
    void clear_text_widget(int slot);

    // --- widget interaction (drag offsets + hit rects) ---------------------
    // Per-widget drag offset in physical pixels relative to the anchor corner.
    // The invisible input overlay writes it from the main thread while the
    // user drags; the render thread reads it when the widget repaints. The
    // offset is persisted by the overlay in engine.ini [widgets] and restored
    // at boot. `kind` is an NvWidgetKind (0..NV_WIDGET_LAST_GENERIC).
    void set_widget_offset(int kind, int dx, int dy);
    void widget_offset(int kind, int* dx, int* dy) const;
    // Last-painted interactive rect of a widget, window-local, sized to the
    // measured text instead of the whole surface so the invisible padding of
    // the (much larger) text layer never intercepts desktop clicks. The
    // proctop kind reports its whole glass card. Returns false while the
    // widget has never painted or was cleared — callers hide the overlay then.
    bool widget_hit_rect(int kind, RECT* out) const;
    // Proctop history series (0 = CPU, 1 = memory, 2 = GPU, 3 = disk I/O,
    // 4 = GPU dedicated memory).
    // Values are 0..1 fractions of the chart height, oldest first; `level` is
    // the daemon's severity (0 normal, 1 warn, 2 critical) and only recolours
    // the chart, so thresholds stay in one place. `value` is the current
    // absolute number in series units (series 4: dedicated MB) shown next to
    // the label. The card painter draws them
    // as vector area charts under the table.
    void set_proctop_graph(int series, const float* points, int count, int level,
                           float value = 0.f);
    int proctop_graph_rows() const;

    // Live-tweakable display options, reloaded from engine.ini [proctop] once
    // per second by main.cpp. Every section and column can be switched off
    // without restarting the engine, so the portrait panel can be tuned in
    // place while watching the result.
    struct ProcTopView {
        bool fill = true;      // stretch the glass card over the whole monitor
        bool stats = true;     // header strip (counts / rings / I/O chips)
        bool counts = true;    // process, thread and handle counters
        bool rings = true;     // CPU / memory / GPU ring gauges
        bool io_chips = true;  // disk rate chip + network in/out rates
        bool table = true;     // process ranking table
        bool graphs = true;    // CPU / MEM / GPU / disk / VRAM history charts
        bool verdict = true;   // "整体判断" footer line
        bool hotspots = true;  // top CPU / memory / disk accent cards
        bool cores = true;     // per-core CPU load strip
        int table_rows = 18;   // table row cap (0 = fill all leftover space)
        bool category = true;  // table columns
        bool score = true;
        bool cpu = true;
        bool mem = true;
        bool disk = true;
        bool gpu = true;       // per-process GPU utilisation + dedicated memory column
        bool threads = true;
        bool handles = true;
        int row_h = 30;        // table row height in px (22..48)
        // Click-to-sort state: 1 score, 2 CPU, 3 memory, 4 disk, 5 threads,
        // 6 handles, 7 GPU; sort_dir 0 = descending, 1 = ascending. Persisted by
        // the input overlay into engine.ini [proctop] sort / sort_dir.
        int sort_col = 1;
        int sort_dir = 0;
        bool operator==(const ProcTopView& o) const {
            return fill == o.fill && stats == o.stats && counts == o.counts &&
                   rings == o.rings && io_chips == o.io_chips && table == o.table &&
                   graphs == o.graphs && verdict == o.verdict && category == o.category &&
                   score == o.score && cpu == o.cpu && mem == o.mem && disk == o.disk &&
                   gpu == o.gpu && threads == o.threads && handles == o.handles && row_h == o.row_h &&
                   hotspots == o.hotspots && table_rows == o.table_rows &&
                   cores == o.cores && sort_col == o.sort_col && sort_dir == o.sort_dir;
        }
        bool operator!=(const ProcTopView& o) const { return !(*this == o); }
    };
    void set_proctop_view(const ProcTopView& view) { proctop_view_ = view; }
    const ProcTopView& proctop_view() const { return proctop_view_; }

    // Taskinformer-style ranking rows painted by the card itself: category,
    // per-metric mini bars and a tinted hot row. One call per row; `count` is
    // the number of rows in this refresh (0 clears the table).
    struct ProcTopRow {
        std::wstring name;
        // Full image path (may be empty when the daemon could not resolve it).
        // The card shows it in the detail footer and the input overlay uses it
        // for "打开文件位置".
        std::wstring image_path;
        int pid = 0;       // OS process id (0 = unknown)
        int category = 0;   // 0 user, 1 service, 2 desktop, 3 kernel, 4 compressed
        bool hot = false;
        float cpu = 0.f;    // percent
        float mem_mb = 0.f;
        float disk_kbps = 0.f;
        float gpu_pct = -1.f;          // percent, -1 = unavailable on this process
        float gpu_dedicated_mb = -1.f; // dedicated GPU memory MB, -1 = unavailable
        float score = 0.f;
        int threads = 0;    // OS thread count of that image
        int handles = 0;    // handle count of that image
    };
    void set_proctop_row(int index, int count, const wchar_t* name, int category, bool hot,
                         float cpu, float mem_mb, float disk_kbps, float score, int threads,
                         int handles);
    void set_proctop_row_full(int index, int count, const wchar_t* name, int pid,
                              const wchar_t* image_path, int category, bool hot, float cpu,
                              float mem_mb, float disk_kbps, float score, int threads,
                              int handles, float gpu_pct = -1.f,
                              float gpu_dedicated_mb = -1.f);
    int proctop_row_count() const { return int(proctop_rows_.size()); }

    // Pointer interaction state (driven by the invisible input overlay).
    // The selection is remembered by PID, not by row index: the daemon
    // re-sorts the rows on every refresh, so an index would silently jump to
    // another process. `row` is the DISPLAY index (0-based, in the current
    // sort order) the hit rects carry.
    void set_proctop_hover(int row);
    void set_proctop_selected(int row);
    void set_proctop_hover_pid(int pid) { proctop_hover_pid_ = pid; }
    void set_proctop_selected_pid(int pid) { proctop_selected_pid_ = pid; }
    int proctop_hover_pid() const { return proctop_hover_pid_; }
    int proctop_selected_pid() const { return proctop_selected_pid_; }
    int proctop_hover_row() const { return proctop_hover_row_; }
    int proctop_selected_row() const { return proctop_selected_row_; }
    void set_proctop_scroll(int rows) { proctop_scroll_ = std::max(0, rows); }
    int proctop_scroll() const { return proctop_scroll_; }
    /// PID behind a display index (after sorting), 0 when unknown.
    int proctop_pid_at(int display_index) const;
    /// Row behind a display index (after sorting), nullptr when out of range.
    /// Published after each paint so the overlay can act on the row the user
    /// actually sees.
    const ProcTopRow* proctop_display_row(int display_index) const;

    // Header strip numbers; when valid the card paints icons + ring gauges
    // instead of the old text summary lines.
    struct ProcTopStat {
        bool valid = false;
        int procs = 0;
        int threads = 0;
        int handles = 0;
        float cpu = 0.f;         // percent
        float mem_used_mb = 0.f;
        float mem_total_mb = 0.f;
        float gpu = -1.f;        // percent, negative = unavailable
        float disk_kbps = 0.f;
        float net_in_kbps = 0.f;
        float net_out_kbps = 0.f;
        int levels[3] = {0, 0, 0};
        // Extra system metrics (system drive capacity, commit charge, uptime).
        // Zero when the daemon predates them.
        unsigned disk_total_mb = 0;
        unsigned disk_free_mb = 0;
        unsigned commit_used_mb = 0;
        unsigned commit_total_mb = 0;
        unsigned uptime_sec = 0;
    };
    void set_proctop_stat(const ProcTopStat& stat) { proctop_stat_ = stat; }
    const ProcTopStat& proctop_stat() const { return proctop_stat_; }
    /// Per-core CPU load in percent (0..100), painted as a compact bar strip.
    void set_proctop_cores(int start, int count, const unsigned* percent);
    int proctop_core_count() const { return int(proctop_cores_.size()); }

    /// Pointer interaction state of the proctop table (hover / selection /
    /// scroll). PIDs identify the row across refreshes; the row indices are
    /// the display indices used when the state was set.
    struct ProcTopPointer {
        int hover_row = -1;
        int selected_row = -1;
        int hover_pid = 0;
        int selected_pid = 0;
        int scroll = 0;
    };

    /// Clickable table cells (card-local rect + what they mean), published
    /// after every paint for the invisible input overlay.
    struct ProcTopHit {
        RECT rect;
        int col;   // header column id (1 score, 2 CPU, 3 memory, 4 disk, 5 threads, 6 handles)
        int kind;  // 0 = header cell, 1 = table row
        int row;   // display row index (kind == 1)
    };
    std::vector<ProcTopHit> proctop_header_hits() const;
    RECT proctop_card_rect() const;
    bool proctop_card_visible() const;

    // --- organizer boxes ----------------------------------------------------
    // One translucent titled panel per desktop category (Fences-like). The
    // shell scans the desktop folder and streams boxes over the pipe; the
    // engine only renders. Call on change only (callers own change detection).
    struct BoxRender {
        float x, y, w, h;      // window-local physical px
        D2D1_COLOR_F accent;   // alpha < 0.01 → engine default style
        std::wstring title;    // left-aligned header (may include " · 12/23")
        std::vector<std::wstring> paths;  // item file paths, arrival order
    };
    void set_boxes(const std::vector<BoxRender>& boxes, int hover_box, int hover_item);
    void clear_boxes();

    // Shell icon cache keyed by file path (render-thread only). Also caches
    // directory-ness and the display name so painters never touch the
    // filesystem on repaint. Public because the box painter runs as a free
    // painter-callback (the paint_text_layer pattern).
    struct IconEntry {
        wrl::ComPtr<ID2D1Bitmap1> bitmap;
        bool is_dir = false;
        std::wstring name;
    };
    IconEntry* icon_for(const std::wstring& path);  // nullptr ok; inserts on miss

    void commit();

    ID2D1DeviceContext* d2d() const { return d2d_ctx_.Get(); }
    ID2D1Device* d2d_device() const { return d2d_device_.Get(); }
    IDWriteFactory* dwrite() const { return dwrite_.Get(); }
    ID3D11Device* d3d() const { return device_.Get(); }
    IDXGIDevice* dxgi_device() const { return dxgi_device_.Get(); }

    void resize(int width, int height);

private:
    bool create_surfaces();
    void layout_visuals();
    // The DXGI device DComp actually allocates surface textures on (may differ
    // from ours on Win11 25H2 — see init()).

    struct TextLayer {
        wrl::ComPtr<IDCompositionSurface> surface;
        wrl::ComPtr<IDCompositionVisual> visual;
        int width = 0;
        int height = 0;
        bool valid() const { return surface != nullptr; }
        void reset() { surface.Reset(); visual.Reset(); width = height = 0; }
    };

    bool ensure_text_layer(TextLayer& layer, int w, int h);
    // Returns true if a paint actually happened and was committed-worthy.
    bool paint_text_layer(TextLayer& layer, void (*painter)(ID2D1DeviceContext*,
                              D2D1_SIZE_F, void*), void* user);

    HWND window_ = nullptr;
    int width_ = 0;
    int height_ = 0;
    bool topmost_target_ = false;
    bool target_attached_ = false;

    wrl::ComPtr<ID3D11Device> device_;
    wrl::ComPtr<ID3D11DeviceContext> context_;
    wrl::ComPtr<IDXGIDevice> dxgi_device_;
    wrl::ComPtr<IDXGIFactory2> dxgi_factory_;
    wrl::ComPtr<IDCompositionDevice> dcomp_;
    
    wrl::ComPtr<IDCompositionTarget> target_;
    wrl::ComPtr<IDCompositionVisual> root_;

    // video swapchain (composition, premultiplied)
    wrl::ComPtr<IDXGISwapChain1> swapchain_;
    wrl::ComPtr<ID3D11Texture2D> back_buffer_;
    wrl::ComPtr<IDCompositionVisual> video_visual_;
    /// Size the swapchain was created at — ensure_video_swapchain rebuilds it
    /// when the tree size moved (boot-time 100x100 → full-desktop race).
    int swapchain_width_ = 0;
    int swapchain_height_ = 0;

    // One composition swapchain per display that plays a video. `visual` is
    // positioned at the monitor's window-local origin and sits directly above
    // the whole-desktop video visual, below the media surface.
    struct SlotVideoLayer {
        wrl::ComPtr<IDXGISwapChain1> swapchain;
        wrl::ComPtr<IDCompositionVisual> visual;
        int width = 0;
        int height = 0;
    };
    std::vector<SlotVideoLayer> slot_layers_;

    // image/gif/demo surface (D2D painted)
    wrl::ComPtr<IDCompositionSurface> media_surface_;
    wrl::ComPtr<IDCompositionVisual> media_visual_;

    // text layers
    wrl::ComPtr<ID2D1Device> d2d_device_;
    wrl::ComPtr<ID2D1DeviceContext> d2d_ctx_;
    wrl::ComPtr<IDWriteFactory> dwrite_;
    TextLayer clock_;
    TextLayer lyric_;
    TextLayer lyric_next_;
    TextLayer text_slots_[NVDESK_TEXT_SLOT_COUNT];  // kind 2..N → slot index

    // Widget interaction state (see the drag-offset API above). Offsets are
    // written by the input overlay (main thread) and read by the draw paths
    // (render thread); hit rects are written by the draw paths and read by
    // the overlay sync (main thread). One small mutex keeps both directions
    // consistent — the same discipline as the proctop pointer state.
    static const int kWidCount = NV_WIDGET_LAST_GENERIC + 1;
    struct WidgetXy { int x = 0; int y = 0; };
    WidgetXy widget_off_[kWidCount];
    RECT widget_rect_pub_[kWidCount] = {};
    mutable std::mutex widget_ui_mutex_;
    void publish_widget_rect(int kind, const RECT& r);
    void invalidate_widget_rect(int kind);
    // Measure the painted extent of a widget text (the layout the painter
    // will draw, centred in its layer) so the hit rect hugs the visible text.
    bool measure_text(const wchar_t* text, float px, DWRITE_FONT_WEIGHT weight,
                      const wchar_t* family, float max_w, float max_h,
                      float* out_w, float* out_h) const;
    // proctop chart history (0..1 fractions), filled by NV_GRAPH_FEED
    std::vector<float> proctop_graph_[5];
    int proctop_level_[5] = {0, 0, 0, 0, 0};
    float proctop_value_[5] = {0.f, 0.f, 0.f, 0.f, 0.f};
    std::vector<ProcTopRow> proctop_rows_;
    ProcTopStat proctop_stat_;
    std::vector<unsigned> proctop_cores_;
    std::vector<ProcTopHit> proctop_hits_;
    std::vector<ProcTopHit> proctop_hits_pub_;
    // Display order of the ranking rows (indices into proctop_rows_), published
    // with the hit rects so the overlay can map a click back to its row.
    std::vector<int> proctop_display_;
    std::vector<int> proctop_display_pub_;
    RECT proctop_card_rect_{};
    RECT proctop_card_pub_{};
    bool proctop_card_shown_ = false;
    int proctop_hover_row_ = -1;
    int proctop_selected_row_ = -1;
    int proctop_hover_pid_ = 0;
    int proctop_selected_pid_ = 0;
    int proctop_scroll_ = 0;
    // Snapshot handed to the card painter (pointer state + scroll).
    ProcTopPointer proctop_pointer_;
    mutable std::mutex proctop_ui_mutex_;
    ProcTopView proctop_view_;

    // organizer boxes: one TextLayer per panel (generic surface + visual),
    // kept as a vector sized to the live box count
    std::vector<TextLayer> box_layers_;
    int hover_box_ = -1;
    int hover_item_ = -1;

    std::unordered_map<std::wstring, IconEntry> icon_cache_;
};
