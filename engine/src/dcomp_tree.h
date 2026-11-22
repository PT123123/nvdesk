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

    // organizer boxes: one TextLayer per panel (generic surface + visual),
    // kept as a vector sized to the live box count
    std::vector<TextLayer> box_layers_;
    int hover_box_ = -1;
    int hover_item_ = -1;

    std::unordered_map<std::wstring, IconEntry> icon_cache_;
};
