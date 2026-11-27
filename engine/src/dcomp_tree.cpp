#include "dcomp_tree.h"
#include "log.h"
#include <algorithm>
#include <shellapi.h>
#include <wincodec.h>

using Microsoft::WRL::ComPtr;

namespace {

// Organizer-box layout constants — MUST stay in sync with
// crates/nvdesk-bridge/src/organizer.rs (the shell computes the same grid for
// hit-testing and item capacity).
constexpr float BOX_PAD_X = 12.f;     // horizontal padding inside the panel
constexpr float BOX_PAD_Y = 8.f;      // vertical padding
constexpr float BOX_HEADER_H = 44.f;  // title strip height
constexpr float CELL_W = 76.f;        // one item cell (icon + name)
constexpr float CELL_H = 92.f;
constexpr float CELL_GAP_X = 4.f;
constexpr float CELL_GAP_Y = 6.f;
constexpr float ICON_PX = 32.f;       // SHGetFileInfo large-icon size
constexpr float NAME_PX = 15.f;       // item label font

void align_rect(int align, int surface_w, int surface_h, int win_w, int win_h,
                int margin, float* ox, float* oy) {
    switch (align) {
        case NV_ALIGN_TOP_LEFT:      *ox = float(margin);              *oy = float(margin); break;
        case NV_ALIGN_TOP_CENTER:    *ox = (win_w - surface_w) / 2.f;  *oy = float(margin); break;
        case NV_ALIGN_TOP_RIGHT:     *ox = win_w - surface_w - margin; *oy = float(margin); break;
        case NV_ALIGN_BOTTOM_LEFT:   *ox = float(margin);              *oy = win_h - surface_h - margin; break;
        case NV_ALIGN_BOTTOM_CENTER: *ox = (win_w - surface_w) / 2.f;  *oy = win_h - surface_h - margin; break;
        case NV_ALIGN_BOTTOM_RIGHT:  *ox = win_w - surface_w - margin; *oy = win_h - surface_h - margin; break;
        default:                     *ox = (win_w - surface_w) / 2.f;  *oy = win_h - surface_h - margin; break;
    }
}

/// Hit rect for a centred widget text: the measured box, centred in the
/// layer like the painter draws it, padded a little for the halo, plus the
/// visual offset (anchor + align margin + drag offset).
static RECT centred_hit_rect(int ax, float ox, int ay, float oy, int offx, int offy,
                             int w, int h, float tw, float th) {
    const int px = int(ax + ox + offx);
    const int py = int(ay + oy + offy);
    return RECT{LONG(px + (w - tw) / 2 - 14), LONG(py + (h - th) / 2 - 10),
                LONG(px + (w + tw) / 2 + 14), LONG(py + (h + th) / 2 + 10)};
}

ComPtr<IDWriteTextFormat> make_format(IDWriteFactory* dw, float px, DWRITE_FONT_WEIGHT weight,
                                      DWRITE_TEXT_ALIGNMENT halign = DWRITE_TEXT_ALIGNMENT_CENTER,
                                      bool ellipsis = false, const wchar_t* family = L"Segoe UI") {
    ComPtr<IDWriteTextFormat> fmt;
    if (!dw) return fmt;
    dw->CreateTextFormat(family, nullptr, weight, DWRITE_FONT_STYLE_NORMAL,
                         DWRITE_FONT_STRETCH_NORMAL, px, L"", fmt.GetAddressOf());
    if (fmt) {
        fmt->SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        fmt->SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        fmt->SetTextAlignment(halign);
        if (ellipsis) {
            DWRITE_TRIMMING trimming{DWRITE_TRIMMING_GRANULARITY_CHARACTER, 0, 0};
            fmt->SetTrimming(&trimming, nullptr);
        }
    }
    return fmt;
}

// The proctop table aligns its columns with spaces, which only lines up in a
// monospaced face. Cascadia Mono ships with Win11; Consolas is the fallback.
const wchar_t* mono_family(IDWriteFactory* dw) {
    static const wchar_t* cached = L"Consolas";
    static bool probed = false;
    if (probed) return cached;
    probed = true;
    ComPtr<IDWriteFontCollection> coll;
    if (dw && SUCCEEDED(dw->GetSystemFontCollection(coll.GetAddressOf(), FALSE))) {
        for (const wchar_t* name : {L"Cascadia Mono", L"Cascadia Code", L"Consolas"}) {
            UINT32 idx = 0;
            BOOL exists = FALSE;
            if (SUCCEEDED(coll->FindFamilyName(name, &idx, &exists)) && exists) {
                cached = name;
                break;
            }
        }
    }
    return cached;
}

// Draws centered text with a soft dark halo for readability over any wallpaper.
void draw_halo_text(ID2D1DeviceContext* ctx, IDWriteTextFormat* fmt,
                    const D2D1_RECT_F& rect, const wchar_t* text, float alpha,
                    const D2D1_COLOR_F& color) {
    ComPtr<ID2D1SolidColorBrush> brush;
    ctx->CreateSolidColorBrush(color, brush.GetAddressOf());
    ComPtr<ID2D1SolidColorBrush> halo;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.f, 0.f, 0.f, 0.55f * alpha}, halo.GetAddressOf());
    if (!brush || !halo) return;
    brush->SetOpacity(alpha);

    // halo pass: 8 offsets, cheap fake shadow (no ID2D1Effect graph needed)
    const float r = 2.5f;
    for (int i = 0; i < 8; ++i) {
        static const float dirs[8][2] = {{1,0},{-1,0},{0,1},{0,-1},{.7f,.7f},{-.7f,.7f},{.7f,-.7f},{-.7f,-.7f}};
        D2D1_RECT_F rc{rect.left + dirs[i][0] * r, rect.top + dirs[i][1] * r,
                       rect.right + dirs[i][0] * r, rect.bottom + dirs[i][1] * r};
        ctx->DrawText(text, static_cast<UINT32>(wcslen(text)), fmt, rc, halo.Get(),
                      D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, DWRITE_MEASURING_MODE_NATURAL);
    }
    ctx->DrawText(text, static_cast<UINT32>(wcslen(text)), fmt, rect, brush.Get(),
                  D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, DWRITE_MEASURING_MODE_NATURAL);
}

} // namespace

bool DCompTree::init(HWND window, int width, int height) {
    window_ = window;
    width_ = width;
    height_ = height;

    UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    D3D_FEATURE_LEVEL wanted[] = {
        D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1,
    };
    HRESULT hr = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, flags,
                                   wanted, ARRAYSIZE(wanted), D3D11_SDK_VERSION,
                                   device_.GetAddressOf(), nullptr, context_.GetAddressOf());
    if (FAILED(hr)) {
        hr = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_WARP, nullptr, flags,
                               wanted, ARRAYSIZE(wanted), D3D11_SDK_VERSION,
                               device_.GetAddressOf(), nullptr, context_.GetAddressOf());
        if (FAILED(hr)) {
            NV_LOG_ERR(L"D3D11CreateDevice failed hr=0x%08lx", hr);
            return false;
        }
        NV_LOG_WARN(L"hardware D3D11 unavailable; using WARP software renderer");
    }

    // Media Foundation's decoder and our render thread share this context.
    ComPtr<ID3D11Multithread> mt;
    if (SUCCEEDED(context_.As(&mt))) mt->SetMultithreadProtected(TRUE);

    if (FAILED(device_.As(&dxgi_device_))) {
        NV_LOG_ERR(L"IDXGIDevice QI failed");
        return false;
    }
    ComPtr<IDXGIAdapter> adapter;
    dxgi_device_->GetAdapter(&adapter);
    if (!adapter) {
        NV_LOG_ERR(L"dxgi adapter missing");
        return false;
    }
    HRESULT hrf = adapter->GetParent(IID_PPV_ARGS(dxgi_factory_.GetAddressOf()));
    if (FAILED(hrf)) {
        NV_LOG_ERR(L"IDXGIFactory2 QI failed hr=0x%08lx", hrf);
        return false;
    }

    // DCompositionCreateDevice2 returned E_NOINTERFACE on Win11 25H2 with our
    // D3D11 device, so the v1 desktop device is the primary path (its API
    // surface covers everything this engine uses; see ADR 0001).
    HRESULT hrd = DCompositionCreateDevice(dxgi_device_.Get(), IID_PPV_ARGS(dcomp_.GetAddressOf()));
    if (FAILED(hrd) || !dcomp_) {
        NV_LOG_ERR(L"DCompositionCreateDevice failed hr=0x%08lx", hrd);
        return false;
    }
    // The DComp target itself is created later by attach_target(), AFTER the
    // window has been positioned/shown by the mount — creating it while the
    // window is still a hidden 100x100 stub leaves the topmost placement
    // inert (measured on 25H2: content painted, committed, never composed).

    ComPtr<ID2D1Factory1> d2d_factory;
    D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED,
                      IID_PPV_ARGS(d2d_factory.GetAddressOf()));
    if (!d2d_factory) {
        NV_LOG_ERR(L"D2D1CreateFactory failed");
        return false;
    }
    d2d_factory->CreateDevice(dxgi_device_.Get(), d2d_device_.GetAddressOf());
    if (!d2d_device_) {
        NV_LOG_ERR(L"D2D device creation failed");
        return false;
    }
    d2d_device_->CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE, d2d_ctx_.GetAddressOf());
    if (!d2d_ctx_) {
        NV_LOG_ERR(L"D2D device context failed");
        return false;
    }

    DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED, __uuidof(IDWriteFactory),
                        reinterpret_cast<IUnknown**>(dwrite_.GetAddressOf()));

    NV_LOG_INFO(L"D2D/DWrite ready");
    if (!create_surfaces()) return false;
    commit();
    NV_LOG_INFO(L"DCompTree ready %dx%d", width_, height_);
    return true;
}

bool DCompTree::attach_target(bool topmost) {
    if (target_attached_ || !dcomp_ || !window_) return target_attached_;
    topmost_target_ = topmost;
    HRESULT hr = dcomp_->CreateTargetForHwnd(window_, topmost ? TRUE : FALSE,
                                             target_.GetAddressOf());
    if (FAILED(hr)) {
        NV_LOG_ERR(L"CreateTargetForHwnd failed hr=0x%08lx", hr);
        return false;
    }
    dcomp_->CreateVisual(root_.GetAddressOf());
    target_->SetRoot(root_.Get());
    layout_visuals();
    commit();
    target_attached_ = true;
    NV_LOG_INFO(L"target attached (topmost=%d)", topmost ? 1 : 0);
    return true;
}

bool DCompTree::create_surfaces() {
    DXGI_SWAP_CHAIN_DESC1 scd{};
    scd.Width = width_;
    scd.Height = height_;
    scd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    scd.SampleDesc.Count = 1;
    scd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    scd.BufferCount = 2;
    scd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    scd.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
    HRESULT hr = dxgi_factory_->CreateSwapChainForComposition(
        device_.Get(), &scd, nullptr, swapchain_.GetAddressOf());
    if (FAILED(hr)) {
        NV_LOG_ERR(L"CreateSwapChainForComposition failed hr=0x%08lx", hr);
        return false;
    }
    ComPtr<IDXGISwapChain2> sc2;
    if (SUCCEEDED(swapchain_.As(&sc2))) sc2->SetMaximumFrameLatency(1);

    back_buffer_.Reset();
    video_visual_.Reset();
    dcomp_->CreateVisual(video_visual_.GetAddressOf());
    video_visual_->SetContent(swapchain_.Get());

    media_surface_.Reset();
    dcomp_->CreateSurface(width_, height_, DXGI_FORMAT_B8G8R8A8_UNORM,
                          DXGI_ALPHA_MODE_PREMULTIPLIED, media_surface_.GetAddressOf());
    media_visual_.Reset();
    dcomp_->CreateVisual(media_visual_.GetAddressOf());
    media_visual_->SetContent(media_surface_.Get());

    clock_.reset();
    lyric_.reset();
    lyric_next_.reset();
    for (auto& slot : text_slots_) slot.reset();
    layout_visuals();
    return true;
}

void DCompTree::layout_visuals() {
    if (!root_) return;  // target not attached yet
    // Root children bottom -> top: video, media surface, organizer boxes,
    // next lyric line, current lyric line, generic text slots, clock.
    root_->RemoveAllVisuals();
    if (video_visual_) root_->AddVisual(video_visual_.Get(), FALSE, nullptr);
    // Per-display video slots sit above the whole-desktop video and below the
    // media surface, so a still image on another monitor can never be covered
    // by a slot that no longer exists.
    for (auto& layer : slot_layers_) {
        if (layer.visual) root_->AddVisual(layer.visual.Get(), FALSE, nullptr);
    }
    if (media_visual_) root_->AddVisual(media_visual_.Get(), FALSE, nullptr);
    for (auto& box : box_layers_) {
        if (box.valid()) root_->AddVisual(box.visual.Get(), FALSE, nullptr);
    }
    if (lyric_next_.valid()) root_->AddVisual(lyric_next_.visual.Get(), FALSE, nullptr);
    if (lyric_.valid()) root_->AddVisual(lyric_.visual.Get(), FALSE, nullptr);
    for (auto& slot : text_slots_) {
        if (slot.valid()) root_->AddVisual(slot.visual.Get(), FALSE, nullptr);
    }
    if (clock_.valid()) root_->AddVisual(clock_.visual.Get(), FALSE, nullptr);
}

bool DCompTree::ensure_text_layer(TextLayer& layer, int w, int h) {
    if (layer.valid() && layer.width == w && layer.height == h) return true;
    layer.reset();
    if (FAILED(dcomp_->CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM,
                                     DXGI_ALPHA_MODE_PREMULTIPLIED,
                                     layer.surface.GetAddressOf())))
        return false;
    dcomp_->CreateVisual(layer.visual.GetAddressOf());
    layer.visual->SetContent(layer.surface.Get());
    layer.width = w;
    layer.height = h;
    layout_visuals();
    return true;
}

ID3D11Texture2D* DCompTree::back_buffer() {
    if (!swapchain_) return nullptr;
    if (!back_buffer_) {
        swapchain_->GetBuffer(0, IID_PPV_ARGS(back_buffer_.GetAddressOf()));
    }
    return back_buffer_.Get();
}

void DCompTree::present_video(int sync_interval) {
    if (!swapchain_) return;
    back_buffer_.Reset();  // the buffer index rotates on present
    swapchain_->Present(sync_interval, 0);
}

void DCompTree::release_video_swapchain() {
    if (!swapchain_) return;
    if (video_visual_) video_visual_->SetContent(nullptr);
    back_buffer_.Reset();
    swapchain_.Reset();
    commit();
}

bool DCompTree::ensure_video_swapchain() {
    if (swapchain_) {
        // Stale-size guard: a boot-time race can create the swapchain at the
        // 100x100 pre-geometry size (media opens before the display geometry
        // lands, 3ms later). Rebuild at the current size or the video renders
        // into a swapchain nothing ever displays.
        if (swapchain_width_ == width_ && swapchain_height_ == height_) return true;
        release_video_swapchain();
    }
    if (!dxgi_factory_ || !device_ || !dcomp_ || !video_visual_) return false;
    DXGI_SWAP_CHAIN_DESC1 scd{};
    scd.Width = width_;
    scd.Height = height_;
    scd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    scd.SampleDesc.Count = 1;
    scd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    scd.BufferCount = 2;
    scd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    scd.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
    HRESULT hr = dxgi_factory_->CreateSwapChainForComposition(
        device_.Get(), &scd, nullptr, swapchain_.GetAddressOf());
    if (FAILED(hr)) {
        NV_LOG_ERR(L"swapchain recreate failed hr=0x%08lx", hr);
        return false;
    }
    ComPtr<IDXGISwapChain2> sc2;
    if (SUCCEEDED(swapchain_.As(&sc2))) sc2->SetMaximumFrameLatency(1);
    video_visual_->SetContent(swapchain_.Get());
    swapchain_width_ = width_;
    swapchain_height_ = height_;
    commit();
    return true;
}

// --- per-display video slots -----------------------------------------------
// One composition swapchain per display that plays a video. Kept separate from
// the whole-desktop video path so that path stays exactly as measured.

bool DCompTree::ensure_slot_layer(size_t index, UINT width, UINT height) {
    if (width == 0 || height == 0) return false;
    if (!dxgi_factory_ || !device_ || !dcomp_) return false;
    while (slot_layers_.size() <= index) {
        SlotVideoLayer layer;
        dcomp_->CreateVisual(layer.visual.GetAddressOf());
        slot_layers_.push_back(std::move(layer));
    }
    SlotVideoLayer& layer = slot_layers_[index];
    if (layer.swapchain && layer.width == int(width) && layer.height == int(height)) return true;
    if (layer.swapchain) {
        layer.visual->SetContent(nullptr);
        layer.swapchain.Reset();
    }

    DXGI_SWAP_CHAIN_DESC1 scd{};
    scd.Width = width;
    scd.Height = height;
    scd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    scd.SampleDesc.Count = 1;
    scd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    scd.BufferCount = 2;
    scd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    scd.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
    if (FAILED(dxgi_factory_->CreateSwapChainForComposition(
            device_.Get(), &scd, nullptr, layer.swapchain.GetAddressOf()))) {
        NV_LOG_ERR(L"slot layer %zu swapchain failed", index);
        return false;
    }
    ComPtr<IDXGISwapChain2> sc2;
    if (SUCCEEDED(layer.swapchain.As(&sc2))) sc2->SetMaximumFrameLatency(1);
    layer.visual->SetContent(layer.swapchain.Get());
    layer.width = int(width);
    layer.height = int(height);
    layout_visuals();
    commit();
    return true;
}

ID3D11Texture2D* DCompTree::slot_layer_back_buffer(size_t index) {
    if (index >= slot_layers_.size()) return nullptr;
    SlotVideoLayer& layer = slot_layers_[index];
    if (!layer.swapchain) return nullptr;
    // The swapchain owns its buffers, so releasing this reference is safe.
    ComPtr<ID3D11Texture2D> buffer;
    if (FAILED(layer.swapchain->GetBuffer(0, IID_PPV_ARGS(buffer.GetAddressOf())))) {
        return nullptr;
    }
    return buffer.Detach();
}

void DCompTree::present_slot_layer(size_t index, int sync_interval) {
    if (index >= slot_layers_.size()) return;
    SlotVideoLayer& layer = slot_layers_[index];
    if (!layer.swapchain) return;
    layer.swapchain->Present(sync_interval, 0);
}

void DCompTree::release_slot_layer(size_t index) {
    if (index >= slot_layers_.size()) return;
    SlotVideoLayer& layer = slot_layers_[index];
    if (layer.visual) layer.visual->SetContent(nullptr);
    layer.swapchain.Reset();
    layer.width = 0;
    layer.height = 0;
    commit();
}

void DCompTree::release_all_slot_layers() {
    for (size_t index = 0; index < slot_layers_.size(); ++index) release_slot_layer(index);
}

void DCompTree::set_slot_layer_offset(size_t index, float x, float y) {
    if (index >= slot_layers_.size()) return;
    SlotVideoLayer& layer = slot_layers_[index];
    if (!layer.visual) return;
    layer.visual->SetOffsetX(x);
    layer.visual->SetOffsetY(y);
}

void DCompTree::show_media_surface(bool show) {
    if (media_visual_) media_visual_->SetContent(show ? media_surface_.Get() : nullptr);
}

void DCompTree::begin_media_surface_paint(PaintFn fn, void* user) {
    if (!media_surface_ || !d2d_ctx_) return;
    RECT update{0, 0, width_, height_};
    POINT offset{0, 0};
    ComPtr<ID3D11Texture2D> tex;
    HRESULT hr = media_surface_->BeginDraw(&update, IID_PPV_ARGS(tex.GetAddressOf()), &offset);
    if (FAILED(hr)) {
        NV_LOG_ERR_THROTTLED(L"media surface BeginDraw failed hr=0x%08lx", hr);
        return;
    }
    ComPtr<IDXGISurface> surf;
    if (FAILED(tex.As(&surf))) { media_surface_->EndDraw(); return; }

    // Pass nullptr properties — D2D infers the pixel format from the surface.
    // An explicit struct with zero-initialized dpiX/dpiY (0/0) is rejected
    // with E_INVALIDARG on Win11 25H2 (measured via isolated probe).
    ComPtr<ID2D1Bitmap1> bmp;
    HRESULT hr2 = d2d_ctx_->CreateBitmapFromDxgiSurface(surf.Get(), nullptr, bmp.GetAddressOf());
    if (SUCCEEDED(hr2)) {
        // No BeginDraw/EndDraw wrapper here: the painters own the draw
        // (D2D rejects a nested BeginDraw with D2DERR_WRONGSTATE and drops
        // the recorded commands — the media surface stayed empty).
        d2d_ctx_->SetTarget(bmp.Get());
        fn(d2d_ctx_.Get(), D2D1_SIZE_F{float(width_), float(height_)}, user);
        d2d_ctx_->SetTarget(nullptr);
    } else {
        NV_LOG_ERR_THROTTLED(L"CreateBitmapFromDxgiSurface failed hr=0x%08lx", hr2);
    }
    media_surface_->EndDraw();
}

bool DCompTree::paint_text_layer(TextLayer& layer,
                                 void (*painter)(ID2D1DeviceContext*, D2D1_SIZE_F, void*),
                                 void* user) {
    RECT update{0, 0, layer.width, layer.height};
    POINT offset{0, 0};
    ComPtr<ID3D11Texture2D> tex;
    HRESULT hrb = layer.surface->BeginDraw(&update, IID_PPV_ARGS(tex.GetAddressOf()), &offset);
    if (FAILED(hrb)) {
        NV_LOG_ERR_THROTTLED(L"text BeginDraw failed hr=0x%08lx", hrb);
        return false;
    }
    ComPtr<IDXGISurface> surf;
    if (FAILED(tex.As(&surf))) { layer.surface->EndDraw(); return false; }

    // nullptr properties: same zero-DPI pitfall as the media surface.
    ComPtr<ID2D1Bitmap1> bmp;
    HRESULT hrc = d2d_ctx_->CreateBitmapFromDxgiSurface(surf.Get(), nullptr, bmp.GetAddressOf());
    if (FAILED(hrc)) {
        NV_LOG_ERR_THROTTLED(L"text CreateBitmapFromDxgiSurface failed hr=0x%08lx", hrc);
        layer.surface->EndDraw();
        return false;
    }
    d2d_ctx_->SetTarget(bmp.Get());
    d2d_ctx_->BeginDraw();
    d2d_ctx_->Clear(D2D1_COLOR_F{0, 0, 0, 0});
    painter(d2d_ctx_.Get(), D2D1_SIZE_F{float(layer.width), float(layer.height)}, user);
    HRESULT hre = d2d_ctx_->EndDraw();
    if (FAILED(hre))
        NV_LOG_ERR_THROTTLED(L"text d2d EndDraw failed hr=0x%08lx (layer %dx%d)", hre,
                             layer.width, layer.height);
    d2d_ctx_->SetTarget(nullptr);
    layer.surface->EndDraw();
    return true;
}

// --- text layers ------------------------------------------------------------

struct TextPaintCtx {
    IDWriteFactory* dwrite;
    const wchar_t* text;
    float alpha;
    double scale;      // ppm / 1000
    float font_px;
    DWRITE_FONT_WEIGHT weight;
    float pad;
    const wchar_t* family = L"Segoe UI";
    // Proctop card only: top-aligned text plus vector charts in a reserved
    // band at the bottom of the card.
    bool top_align = false;
    float bottom_reserve = 0.f;
    const std::vector<float>* graphs[5] = {nullptr, nullptr, nullptr, nullptr, nullptr};
    const int* levels = nullptr;
    const float* values = nullptr;  // per-series current absolute value (series 4: MB)
    // Ranking table (engine-painted), laid out under the header lines:
    // `header_lines` sizes the text block, `rows` is painted by the card.
    int header_lines = 0;
    const std::vector<DCompTree::ProcTopRow>* rows = nullptr;
    const DCompTree::ProcTopStat* stat = nullptr;
    /// Per-core CPU load in percent, painted as a compact bar strip.
    const std::vector<unsigned>* cores = nullptr;
    /// Filled with clickable table-header cells while painting.
    std::vector<DCompTree::ProcTopHit>* hits = nullptr;
    // Pointer state (from the invisible input overlay): hovered / selected
    // row and the first visible row.
    const DCompTree::ProcTopPointer* pointer = nullptr;
    /// Display order (indices into `rows`) published while painting.
    std::vector<int>* display = nullptr;
    // Live display switches (engine.ini [proctop]); null → all sections on.
    const DCompTree::ProcTopView* view = nullptr;
};

static void text_painter(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
    auto* p = static_cast<TextPaintCtx*>(user);
    if (!p->dwrite) return;
    float px = p->font_px * float(p->scale);
    // The ranking table is left-aligned, so its header lines follow it;
    // generic widgets stay centred.
    bool leading = p->rows && !p->rows->empty();
    auto fmt = make_format(p->dwrite, px, p->weight,
                           leading ? DWRITE_TEXT_ALIGNMENT_LEADING : DWRITE_TEXT_ALIGNMENT_CENTER,
                           false, p->family);
    if (!fmt) return;
    if (p->top_align) fmt->SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
    D2D1_RECT_F rect{p->pad, p->pad, size.width - p->pad,
                     size.height - p->pad - p->bottom_reserve};
    // Keep the header lines out of the strip / table the card paints below.
    if (p->stat && p->stat->valid) {
        rect.bottom = p->pad + 34.f * float(p->scale);
    } else if (p->rows && !p->rows->empty() && p->header_lines > 0) {
        rect.bottom = p->pad + p->font_px * float(p->scale) * 1.42f * float(p->header_lines);
    }
    draw_halo_text(ctx, fmt.Get(), rect, p->text, p->alpha,
                   D2D1_COLOR_F{1.f, 1.f, 1.f, 1.f});
}

// Proctop gets a Taskinformer-style glass card behind the text, with a thin
// iOS-blue edge; the other generic text widgets stay transparent.
//
// Chart band: up to four stacked area charts (CPU / memory / GPU / disk I/O)
// drawn with D2D under the table. Block/spark glyphs were tried first, but
// DWrite falls back to another font for U+2581..U+2588 and the wider advance
// broke the monospace column grid.
constexpr float kCardPad = 18.f;
constexpr float kChartLabelW = 76.f;
constexpr float kChartRowH = 62.f;
constexpr float kChartAreaH = 40.f;
constexpr float kChartGap = 4.f;

/// Height of the chart band for `rows` non-empty series (0 when none).
static float chart_band_h(int rows) {
    if (rows <= 0) return 0.f;
    return rows * kChartRowH + (rows - 1) * kChartGap + 14.f;
}

static float chart_band_top(D2D1_SIZE_F size, int rows) {
    return size.height - kCardPad - chart_band_h(rows) + 14.f;
}

/// Base colours per series, overridden by the daemon's severity so a value
/// crossing its threshold turns amber/red in the chart and its label.
static D2D1_COLOR_F series_color(int series, int level) {
    static const D2D1_COLOR_F kBase[5] = {
        {0.20f, 0.56f, 1.00f, 1.f},  // CPU — iOS blue
        {0.18f, 0.78f, 0.66f, 1.f},  // memory — teal
        {0.30f, 0.82f, 0.40f, 1.f},  // GPU — green
        {0.62f, 0.50f, 1.00f, 1.f},  // disk — violet
        {0.98f, 0.72f, 0.25f, 1.f},  // VRAM — amber
    };
    const D2D1_COLOR_F kWarn{1.00f, 0.72f, 0.20f, 1.f};
    const D2D1_COLOR_F kCrit{1.00f, 0.32f, 0.28f, 1.f};
    if (level >= 2) return kCrit;
    if (level == 1) return kWarn;
    return kBase[series < 0 ? 0 : (series > 3 ? 3 : series)];
}

static void paint_series(ID2D1DeviceContext* ctx, IDWriteFactory* dw, D2D1_RECT_F area,
                         const std::vector<float>& pts, const wchar_t* label,
                         const wchar_t* value, D2D1_COLOR_F color, float alpha) {
    // Faint rules at the top (full scale) and bottom (zero) frame the plot.
    ComPtr<ID2D1SolidColorBrush> rule;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.09f * alpha}, rule.GetAddressOf());
    if (rule) {
        ctx->FillRectangle(D2D1_RECT_F{area.left, area.top, area.right, area.top + 1.f}, rule.Get());
        ctx->FillRectangle(D2D1_RECT_F{area.left, area.bottom - 1.f, area.right, area.bottom},
                           rule.Get());
    }
    if (pts.size() >= 2) {
        ComPtr<ID2D1Factory> factory;
        ctx->GetFactory(factory.GetAddressOf());
        ComPtr<ID2D1PathGeometry> geo;
        ComPtr<ID2D1GeometrySink> sink;
        if (factory && SUCCEEDED(factory->CreatePathGeometry(geo.GetAddressOf())) &&
            SUCCEEDED(geo->Open(sink.GetAddressOf()))) {
            float step = (area.right - area.left) / float(pts.size() - 1);
            float h = area.bottom - area.top;
            sink->BeginFigure(D2D1_POINT_2F{area.left, area.bottom},
                              D2D1_FIGURE_BEGIN_FILLED);
            for (size_t i = 0; i < pts.size(); ++i) {
                float v = pts[i] < 0.f ? 0.f : (pts[i] > 1.f ? 1.f : pts[i]);
                sink->AddLine(D2D1_POINT_2F{area.left + step * float(i),
                                            area.bottom - v * h});
            }
            // Close along the baseline so the fill is the area under the curve.
            sink->AddLine(D2D1_POINT_2F{area.right, area.bottom});
            sink->EndFigure(D2D1_FIGURE_END_CLOSED);
            sink->Close();
            ComPtr<ID2D1SolidColorBrush> fill;
            ctx->CreateSolidColorBrush(D2D1_COLOR_F{color.r, color.g, color.b, 0.26f * alpha},
                                       fill.GetAddressOf());
            if (fill) ctx->FillGeometry(geo.Get(), fill.Get());
            ComPtr<ID2D1SolidColorBrush> line;
            ctx->CreateSolidColorBrush(D2D1_COLOR_F{color.r, color.g, color.b, 1.f * alpha},
                                       line.GetAddressOf());
            if (line) ctx->DrawGeometry(geo.Get(), line.Get(), 2.f);
        }
    }
    // "CPU 37%" label above the plot, left-aligned with the card padding.
    auto fmt = make_format(dw, 14.f, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                           DWRITE_TEXT_ALIGNMENT_LEADING);
    if (fmt) {
        ComPtr<ID2D1SolidColorBrush> lb;
        ctx->CreateSolidColorBrush(D2D1_COLOR_F{color.r, color.g, color.b, 0.9f * alpha},
                                   lb.GetAddressOf());
        if (lb) {
            wchar_t buf[64];
            if (value && *value) {
                swprintf_s(buf, L"%s  %s", label, value);
            } else {
                swprintf_s(buf, L"%s", label);
            }
            ctx->DrawText(buf, UINT32(wcslen(buf)), fmt.Get(),
                          D2D1_RECT_F{kCardPad + 2.f, area.top - 18.f, area.left - 6.f,
                                      area.top - 2.f},
                          lb.Get(), D2D1_DRAW_TEXT_OPTIONS_NONE,
                          DWRITE_MEASURING_MODE_NATURAL);
        }
    }
}

static void paint_graphs(ID2D1DeviceContext* ctx, IDWriteFactory* dw, D2D1_SIZE_F size,
                         const std::vector<float>* const graphs[5],
                         const int levels[5], const float values[5], float alpha,
                         float band_h) {
    static const wchar_t* kLabels[5] = {L"CPU", L"MEM", L"GPU", L"DSK", L"GPU MEM"};
    int rows = 0;
    for (int i = 0; i < 5; ++i) {
        if (graphs[i] && !graphs[i]->empty()) ++rows;
    }
    if (rows == 0 || band_h <= 0.f) return;
    // The band is whatever vertical space the table left over, split evenly:
    // a portrait panel gives each series far more height than the old fixed
    // 62px, so the curve shapes stay readable.
    float top = size.height - kCardPad - band_h + 14.f;
    float row_h = (band_h - 14.f - float(rows - 1) * kChartGap) / float(rows);
    float area_h = std::max(18.f, row_h - 22.f);
    float left = kCardPad + kChartLabelW;
    float right = size.width - kCardPad;
    int row = 0;
    for (int i = 0; i < 5; ++i) {
        if (!graphs[i] || graphs[i]->empty()) continue;
        D2D1_RECT_F area{left, top + row * (row_h + kChartGap) + 16.f, right,
                         top + row * (row_h + kChartGap) + 16.f + area_h};
        // CPU/memory/GPU share a fixed 0..100 axis, so the newest sample is a
        // percentage; disk is auto-scaled, so its absolute rate stays in the
        // summary line above. GPU MEM (series 4) is auto-scaled too, but its
        // current dedicated+shared MB value rides in `values[4]`.
        wchar_t value[32] = L"";
        if (i < 3) {
            swprintf_s(value, L"%.0f%%", graphs[i]->back() * 100.f);
        } else if (i == 4) {
            if (values[4] >= 1024.f) {
                swprintf_s(value, L"%.1fG", values[4] / 1024.f);
            } else {
                swprintf_s(value, L"%.0fM", values[4]);
            }
        }
        paint_series(ctx, dw, area, *graphs[i], kLabels[i], value,
                     series_color(i, levels[i]), alpha);
        ++row;
    }
}

// --- proctop header strip (icons + ring gauges) ------------------------------
//
// The old text summary ("CPU 37% · 内存 24.1G/31.6G · …") is gone: numbers now
// live inside rings and icon chips, so the panel reads as a dashboard instead
// of a paragraph. Severity still comes from the daemon, so ring colour matches
// the chart colour for the same metric.
constexpr float kStatsH = 94.f;

static void table_text(ID2D1DeviceContext* ctx, IDWriteFactory* dw, const wchar_t* text,
                       D2D1_RECT_F rect, float px, DWRITE_FONT_WEIGHT weight,
                       DWRITE_TEXT_ALIGNMENT align, D2D1_COLOR_F color, float alpha);

static float proctop_stats_h(const DCompTree::ProcTopView& view) {
    if (!view.stats) return 34.f;  // title line only
    // The rings/chips row is what makes the strip tall; counters alone fit on
    // the title line.
    return (view.rings || view.io_chips) ? kStatsH : 40.f;
}

static D2D1_COLOR_F severity_color(int base_r, int base_g, int base_b, int level) {
    if (level >= 2) return D2D1_COLOR_F{1.0f, 0.32f, 0.28f, 1.f};
    if (level >= 1) return D2D1_COLOR_F{1.0f, 0.72f, 0.20f, 1.f};
    return D2D1_COLOR_F{base_r / 255.f, base_g / 255.f, base_b / 255.f, 1.f};
}

/// 0 normal, 1 warn, 2 critical — mirrors the daemon's severity idea but for
/// one process cell, so a single hot process stands out in the table.
static int level_at(float value, float warn, float crit) {
    if (value >= crit) return 2;
    if (value >= warn) return 1;
    return 0;
}

static const D2D1_COLOR_F kWarnColor{1.00f, 0.72f, 0.20f, 1.f};
static const D2D1_COLOR_F kCritColor{1.00f, 0.32f, 0.28f, 1.f};

/// Per-process emphasis thresholds (CPU %, working set MB, disk KB/s, GPU %).
constexpr float kProcCpuWarn = 25.f;
constexpr float kProcCpuCrit = 50.f;
constexpr float kProcMemWarn = 1200.f;
constexpr float kProcMemCrit = 3000.f;
constexpr float kProcDiskWarn = 5.f * 1024.f;
constexpr float kProcDiskCrit = 20.f * 1024.f;
constexpr float kProcGpuWarn = 25.f;
constexpr float kProcGpuCrit = 60.f;

static void ring_gauge(ID2D1DeviceContext* ctx, IDWriteFactory* dw, float cx, float cy,
                       float r, float stroke, float ratio, D2D1_COLOR_F color,
                       const wchar_t* center, const wchar_t* label, float px, float alpha) {
    ComPtr<ID2D1SolidColorBrush> track;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.13f * alpha},
                               track.GetAddressOf());
    if (track) {
        ctx->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(cx, cy), r, r), track.Get(), stroke);
    }
    float f = ratio < 0.f ? 0.f : (ratio > 1.f ? 1.f : ratio);
    if (f > 0.001f) {
        ComPtr<ID2D1Factory> factory;
        ctx->GetFactory(factory.GetAddressOf());
        ComPtr<ID2D1PathGeometry> path;
        ComPtr<ID2D1GeometrySink> sink;
        if (factory && SUCCEEDED(factory->CreatePathGeometry(path.GetAddressOf())) &&
            SUCCEEDED(path->Open(sink.GetAddressOf()))) {
            const float pad = stroke * 0.5f;
            float rr = r - pad;
            float a0 = -1.5707964f;                 // top
            float a1 = a0 + 6.2831853f * f;         // clockwise
            D2D1_POINT_2F p0 = D2D1::Point2F(cx + rr * cosf(a0), cy + rr * sinf(a0));
            D2D1_POINT_2F p1 = D2D1::Point2F(cx + rr * cosf(a1), cy + rr * sinf(a1));
            sink->BeginFigure(p0, D2D1_FIGURE_BEGIN_HOLLOW);
            D2D1_ARC_SEGMENT arc{};
            arc.point = p1;
            arc.size = D2D1::SizeF(rr, rr);
            arc.rotationAngle = 0.f;
            arc.sweepDirection = D2D1_SWEEP_DIRECTION_CLOCKWISE;
            arc.arcSize = f > 0.5f ? D2D1_ARC_SIZE_LARGE : D2D1_ARC_SIZE_SMALL;
            sink->AddArc(&arc);
            sink->EndFigure(D2D1_FIGURE_END_OPEN);
            sink->Close();
            ComPtr<ID2D1SolidColorBrush> fill;
            ctx->CreateSolidColorBrush(
                D2D1_COLOR_F{color.r, color.g, color.b, 0.95f * alpha},
                fill.GetAddressOf());
            if (fill) ctx->DrawGeometry(path.Get(), fill.Get(), stroke);
        }
    }
    table_text(ctx, dw, center,
               D2D1_RECT_F{cx - r, cy - px * 0.75f, cx + r, cy + px * 0.75f}, px,
               DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER,
               D2D1_COLOR_F{1.f, 1.f, 1.f, 0.94f}, alpha);
    if (label) {
        table_text(ctx, dw, label,
                   D2D1_RECT_F{cx - r, cy + r - px * 0.2f, cx + r, cy + r + px * 1.5f},
                   px * 0.82f, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER,
                   D2D1_COLOR_F{1.f, 1.f, 1.f, 0.58f}, alpha);
    }
}

/// Small icon + number, right-aligned; returns the width used.
static float count_chip(ID2D1DeviceContext* ctx, IDWriteFactory* dw, float right, float y,
                        int kind, const wchar_t* value, float px, float alpha) {
    D2D1_COLOR_F tone{1.f, 1.f, 1.f, 0.62f};
    ComPtr<ID2D1SolidColorBrush> brush;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{tone.r, tone.g, tone.b, tone.a * alpha},
                               brush.GetAddressOf());
    float icon = px * 0.95f;
    float text_w = 58.f * (px / 12.f);
    float x = right - text_w;
    table_text(ctx, dw, value, D2D1_RECT_F{x, y - px * 0.15f, right, y + px * 1.5f}, px,
               DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING,
               D2D1_COLOR_F{1.f, 1.f, 1.f, 0.88f}, alpha);
    float ix = x - icon - px * 0.35f;
    float iy = y + px * 0.28f;
    if (brush) {
        switch (kind) {
            case 0: {  // processes: two stacked windows
                ctx->DrawRoundedRectangle(
                    D2D1::RoundedRect(D2D1::RectF(ix, iy, ix + icon, iy + icon * 0.8f), 2.f,
                                      2.f),
                    brush.Get(), 1.4f);
                ctx->FillRectangle(D2D1::RectF(ix + icon * 0.25f, iy + icon * 0.62f,
                                               ix + icon * 1.25f, iy + icon * 1.35f),
                                   brush.Get());
                break;
            }
            case 1: {  // threads: three strokes
                for (int i = 0; i < 3; ++i) {
                    float sx = ix + i * icon * 0.45f;
                    ctx->DrawLine(D2D1::Point2F(sx, iy + icon * 0.15f),
                                  D2D1::Point2F(sx + icon * 0.2f, iy + icon * 1.1f),
                                  brush.Get(), 1.6f);
                }
                break;
            }
            default: {  // handles: ring with a dot
                ctx->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(ix + icon * 0.5f,
                                                             iy + icon * 0.6f),
                                               icon * 0.45f, icon * 0.45f),
                                 brush.Get(), 1.4f);
                ctx->FillEllipse(D2D1::Ellipse(D2D1::Point2F(ix + icon * 0.5f,
                                                             iy + icon * 0.6f),
                                               icon * 0.15f, icon * 0.15f),
                                 brush.Get());
                break;
            }
        }
    }
    return ix - px * 0.2f;  // left edge of this chip
}

/// Compact "1.2M/s" style rate for chips.
static void rate_text(float kbps, wchar_t* out, size_t n) {
    if (kbps >= 1024.f * 1024.f) {
        swprintf_s(out, n, L"%.1fG/s", kbps / (1024.f * 1024.f));
    } else if (kbps >= 1024.f) {
        swprintf_s(out, n, L"%.1fM/s", kbps / 1024.f);
    } else {
        swprintf_s(out, n, L"%.0fK/s", kbps);
    }
}

static void paint_proctop_stats(ID2D1DeviceContext* ctx, IDWriteFactory* dw, D2D1_SIZE_F size,
                                const DCompTree::ProcTopStat& st, float top, float scale,
                                float alpha, const DCompTree::ProcTopView& view) {
    const float left = kCardPad + 6.f;
    const float right = size.width - kCardPad;
    const float px = 12.5f * scale;

    // Row 1: counts right-aligned on the title line.
    wchar_t buf[48];
    if (view.counts) {
        float x = right;
        swprintf_s(buf, L"%d", st.handles);
        x = count_chip(ctx, dw, x, top, 2, buf, px, alpha) - 16.f * scale;
        if (st.threads >= 100000) {
            swprintf_s(buf, L"%.0fK", st.threads / 1000.f);
        } else if (st.threads >= 1000) {
            swprintf_s(buf, L"%.1fK", st.threads / 1000.f);
        } else {
            swprintf_s(buf, L"%d", st.threads);
        }
        x = count_chip(ctx, dw, x, top, 1, buf, px, alpha) - 16.f * scale;
        swprintf_s(buf, L"%d", st.procs);
        count_chip(ctx, dw, x, top, 0, buf, px, alpha);
    }
    if (!view.rings && !view.io_chips) return;

    // Row 2: rings + disk / network chips.
    const float cy = top + 62.f * scale;
    const float r = 20.f * scale;
    const float stroke = 4.5f * scale;
    const float spacing = 92.f * scale;
    const int rings = st.gpu >= 0.f ? 3 : 2;

    if (view.rings) {
        float mem_ratio = st.mem_total_mb > 0.f ? st.mem_used_mb / st.mem_total_mb : 0.f;
        float cpu_ratio = st.cpu / 100.f;
        swprintf_s(buf, L"%.0f%%", st.cpu);
        ring_gauge(ctx, dw, left + r + 4.f, cy, r, stroke, cpu_ratio,
                   severity_color(51, 143, 255, st.levels[0]), buf, L"CPU", 13.f * scale,
                   alpha);

        float cx2 = left + r + 4.f + spacing;
        swprintf_s(buf, L"%.0f%%", mem_ratio * 100.f);
        ring_gauge(ctx, dw, cx2, cy, r, stroke, mem_ratio,
                   severity_color(46, 199, 168, st.levels[1]), buf, L"内存", 13.f * scale,
                   alpha);

        if (st.gpu >= 0.f) {
            float cx3 = cx2 + spacing;
            swprintf_s(buf, L"%.0f%%", st.gpu);
            ring_gauge(ctx, dw, cx3, cy, r, stroke, st.gpu / 100.f,
                       severity_color(77, 209, 102, st.levels[2]), buf, L"GPU", 13.f * scale,
                       alpha);
        }
    }
    if (!view.io_chips) return;

    // Disk chip: drive icon + rate, right after the rings (or at the left edge
    // when the rings are hidden).
    float chip_x = view.rings ? left + r + 4.f + spacing * float(rings) + 10.f * scale : left;
    float chip_w = 118.f * scale;
    float chip_h = 30.f * scale;
    float chip_y = cy - chip_h * 0.5f;
    ComPtr<ID2D1SolidColorBrush> chip_bg, chip_fg;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.07f * alpha},
                               chip_bg.GetAddressOf());
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.62f, 0.50f, 1.0f, 0.95f * alpha},
                               chip_fg.GetAddressOf());
    if (chip_bg) {
        ctx->FillRoundedRectangle(
            D2D1::RoundedRect(D2D1::RectF(chip_x, chip_y, chip_x + chip_w,
                                          chip_y + chip_h), chip_h * 0.5f, chip_h * 0.5f),
            chip_bg.Get());
    }
    if (chip_fg) {
        float ix = chip_x + 12.f * scale;
        float iy = chip_y + chip_h * 0.5f;
        ctx->FillRoundedRectangle(
            D2D1::RoundedRect(D2D1::RectF(ix, iy - 7.f * scale, ix + 17.f * scale,
                                          iy + 7.f * scale), 3.f, 3.f),
            chip_fg.Get());
        ctx->FillRectangle(
            D2D1::RectF(ix + 7.f * scale, iy + 3.f * scale, ix + 12.f * scale,
                        iy + 8.f * scale),
            chip_fg.Get());
    }
    rate_text(st.disk_kbps, buf, 48);
    table_text(ctx, dw, buf,
               D2D1_RECT_F{chip_x + 34.f * scale, chip_y + 6.f * scale, chip_x + chip_w,
                           chip_y + chip_h},
               12.f * scale, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING,
               D2D1_COLOR_F{1.f, 1.f, 1.f, 0.90f}, alpha);

    // Extra system metrics in the gap before the network rates: system-drive
    // capacity, commit charge and uptime.
    if (st.disk_total_mb > 0) {
        wchar_t info[160];
        unsigned used_gb = (st.disk_total_mb - st.disk_free_mb) / 1024;
        unsigned total_gb = st.disk_total_mb / 1024;
        unsigned days = st.uptime_sec / 86400;
        unsigned hours = (st.uptime_sec % 86400) / 3600;
        if (st.commit_total_mb > 0) {
            swprintf_s(info, L"存储 %u/%uG · 提交 %u/%uG · 运行 %ud %02uh", used_gb, total_gb,
                       st.commit_used_mb / 1024, st.commit_total_mb / 1024, days, hours);
        } else {
            swprintf_s(info, L"存储 %u/%uG · 运行 %ud %02uh", used_gb, total_gb, days, hours);
        }
        table_text(ctx, dw, info,
                   D2D1_RECT_F{chip_x + chip_w + 18.f * scale, chip_y,
                               right - 200.f * scale, chip_y + chip_h},
                   12.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
                   D2D1_COLOR_F{1.f, 1.f, 1.f, 0.62f}, alpha);
    }

    // Network: ↓ in / ↑ out, right-aligned on the gauge row.
    wchar_t inbuf[32], outbuf[32];
    rate_text(st.net_in_kbps, inbuf, 32);
    rate_text(st.net_out_kbps, outbuf, 32);
    table_text(ctx, dw, L"↑", D2D1_RECT_F{right - 190.f * scale, chip_y, right - 168.f * scale,
                                          chip_y + chip_h},
               13.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER,
               D2D1_COLOR_F{1.f, 0.58f, 0.45f, 0.95f}, alpha);
    table_text(ctx, dw, outbuf, D2D1_RECT_F{right - 168.f * scale, chip_y, right - 96.f * scale,
                                            chip_y + chip_h},
               12.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
               D2D1_COLOR_F{1.f, 1.f, 1.f, 0.82f}, alpha);
    table_text(ctx, dw, L"↓", D2D1_RECT_F{right - 92.f * scale, chip_y, right - 70.f * scale,
                                          chip_y + chip_h},
               13.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER,
               D2D1_COLOR_F{0.55f, 0.78f, 1.f, 0.95f}, alpha);
    table_text(ctx, dw, inbuf, D2D1_RECT_F{right - 70.f * scale, chip_y, right,
                                           chip_y + chip_h},
               12.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
               D2D1_COLOR_F{1.f, 1.f, 1.f, 0.82f}, alpha);
}

/// taskinformer-style ranking table follows.
//
// Mirrors taskinformer's page: category label, ranking value, then one impact
// column per resource with a mini bar under the number, and the top row tinted
// orange. The daemon ships numbers only (NV_PROCTOP_ROW); all painting and
// scaling lives here.
constexpr float kTableHeadH = 22.f;
constexpr float kTableRowH = 30.f;
/// Verdict line under the table ("整体判断：热点是 …"), like taskinformer.
constexpr float kTableFootH = 26.f;

static float proctop_table_h(int rows, const DCompTree::ProcTopView& view, bool footer = false) {
    if (rows <= 0 || !view.table) return 0.f;
    // The footer slot is used by the verdict line OR by the selected row's
    // detail line, so it must be reserved in both cases.
    float foot = (view.verdict || footer) ? kTableFootH : 0.f;
    return kTableHeadH + float(rows) * float(view.row_h) + foot + 6.f;
}

static const wchar_t* kCategoryLabel(int id) {
    switch (id) {
        case 1: return L"服务";
        case 2: return L"桌面";
        case 3: return L"内核";
        case 4: return L"压缩";
        default: return L"用户";
    }
}

static void table_text(ID2D1DeviceContext* ctx, IDWriteFactory* dw, const wchar_t* text,
                       D2D1_RECT_F rect, float px, DWRITE_FONT_WEIGHT weight,
                       DWRITE_TEXT_ALIGNMENT align, D2D1_COLOR_F color, float alpha) {
    auto fmt = make_format(dw, px, weight, align, true);
    if (!fmt) return;
    fmt->SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
    ComPtr<ID2D1SolidColorBrush> brush;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{color.r, color.g, color.b, color.a * alpha},
                               brush.GetAddressOf());
    if (brush) {
        ctx->DrawText(text, UINT32(wcslen(text)), fmt.Get(), rect, brush.Get(),
                      D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    }
}

/// 3px track + fill at the bottom of a numeric cell.
static void table_bar(ID2D1DeviceContext* ctx, D2D1_RECT_F cell, float ratio,
                      D2D1_COLOR_F color, float alpha) {
    D2D1_RECT_F track{cell.left, cell.bottom - 4.f, cell.right, cell.bottom - 1.f};
    ComPtr<ID2D1SolidColorBrush> tb;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.26f, 0.30f, 0.37f, 0.85f * alpha},
                               tb.GetAddressOf());
    if (tb) ctx->FillRectangle(track, tb.Get());
    float r = ratio < 0.f ? 0.f : (ratio > 1.f ? 1.f : ratio);
    if (r <= 0.f) return;
    D2D1_RECT_F fill{track.left, track.top, track.left + (track.right - track.left) * r,
                     track.bottom};
    ComPtr<ID2D1SolidColorBrush> fb;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{color.r, color.g, color.b, 0.95f * alpha},
                               fb.GetAddressOf());
    if (fb) ctx->FillRectangle(fill, fb.Get());
}

static void paint_proctop_table(ID2D1DeviceContext* ctx, IDWriteFactory* dw, D2D1_SIZE_F size,
                                const std::vector<DCompTree::ProcTopRow>& rows, float top,
                                float scale, float alpha,
                                const DCompTree::ProcTopView& view, int max_rows,
                                std::vector<DCompTree::ProcTopHit>* hits = nullptr,
                                const DCompTree::ProcTopPointer* pointer = nullptr,
                                std::vector<int>* display = nullptr) {
    if (rows.empty() || !view.table) return;
    const float left = kCardPad + 6.f;
    const float right = size.width - kCardPad;
    const float gap = 10.f * scale;
    const float row_h = float(view.row_h) * scale;
    const float head_h = kTableHeadH * scale;
    const float px_value = 17.f * scale;
    const float px_head = 12.f * scale;

    // Column maxima give every mini bar the same "relative to the table"
    // scale taskinformer uses.
    float max_cpu = 0.f, max_mem = 0.f, max_disk = 0.f, max_score = 0.f, max_gpu = 0.f,
          max_vram = 0.f;
    for (const auto& r : rows) {
        if (r.cpu > max_cpu) max_cpu = r.cpu;
        if (r.mem_mb > max_mem) max_mem = r.mem_mb;
        if (r.disk_kbps > max_disk) max_disk = r.disk_kbps;
        if (r.score > max_score) max_score = r.score;
        if (r.gpu_pct > max_gpu) max_gpu = r.gpu_pct;
        if (r.gpu_dedicated_mb > max_vram) max_vram = r.gpu_dedicated_mb;
    }

    // Right-anchored numeric columns, right to left. A hidden column collapses
    // to zero width, so the process name takes the freed space.
    float col_r = right;
    auto place = [&](bool on, float w, float* l, float* r) {
        if (!on) {
            *l = *r = col_r;
            return;
        }
        *r = col_r;
        *l = col_r - w * float(scale);
        col_r = *l - gap;
    };
    float disk_l = 0, disk_r = 0, mem_l = 0, mem_r = 0, cpu_l = 0, cpu_r = 0;
    float gpu_l = 0, gpu_r = 0;
    float hdl_l = 0, hdl_r = 0, thr_l = 0, thr_r = 0;
    float score_l = 0, score_r = 0, cat_l = 0, cat_r = 0;
    place(view.gpu, 96.f, &gpu_l, &gpu_r);
    place(view.disk, 104.f, &disk_l, &disk_r);
    place(view.mem, 100.f, &mem_l, &mem_r);
    place(view.cpu, 92.f, &cpu_l, &cpu_r);
    place(view.handles, 78.f, &hdl_l, &hdl_r);
    place(view.threads, 66.f, &thr_l, &thr_r);
    place(view.score, 92.f, &score_l, &score_r);
    place(view.category, 56.f, &cat_l, &cat_r);
    float name_l = left;
    float name_r = std::max(left + 40.f, col_r);

    const D2D1_COLOR_F kDim{1.f, 1.f, 1.f, 0.55f};
    const D2D1_COLOR_F kValue{1.f, 1.f, 1.f, 0.88f};
    const D2D1_COLOR_F kHot{0.92f, 0.45f, 0.13f, 1.f};

    float hy = top;
    // Sort affordances + clickable header cells for the input overlay.
    auto sort_arrow = [&](int col, float l) {
        if (view.sort_col != col) return;
        table_text(ctx, dw, view.sort_dir ? L"▲" : L"▼",
                   D2D1_RECT_F{l - 2.f * scale, hy, l + 11.f * scale, hy + head_h},
                   9.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
                   kHot, alpha);
    };
    auto hit_cell = [&](int col, float l, float r) {
        if (!hits) return;
        hits->push_back(DCompTree::ProcTopHit{RECT{LONG(l), LONG(hy), LONG(r), LONG(hy + head_h)},
                                               col, 0, -1});
    };

    // Header row + a hairline under it.
    table_text(ctx, dw, L"进程", D2D1_RECT_F{name_l, hy, name_r, hy + head_h}, px_head,
               DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, kDim, alpha);
    if (view.category) {
        table_text(ctx, dw, L"类别", D2D1_RECT_F{cat_l, hy, cat_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, kDim, alpha);
    }
    if (view.score) {
        table_text(ctx, dw, L"排序值", D2D1_RECT_F{score_l, hy, score_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(1, score_l);
        hit_cell(1, score_l, score_r);
    }
    if (view.threads) {
        table_text(ctx, dw, L"线程", D2D1_RECT_F{thr_l, hy, thr_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(5, thr_l);
        hit_cell(5, thr_l, thr_r);
    }
    if (view.handles) {
        table_text(ctx, dw, L"句柄", D2D1_RECT_F{hdl_l, hy, hdl_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(6, hdl_l);
        hit_cell(6, hdl_l, hdl_r);
    }
    if (view.cpu) {
        table_text(ctx, dw, L"CPU影响", D2D1_RECT_F{cpu_l, hy, cpu_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(2, cpu_l);
        hit_cell(2, cpu_l, cpu_r);
    }
    if (view.mem) {
        table_text(ctx, dw, L"内存影响", D2D1_RECT_F{mem_l, hy, mem_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(3, mem_l);
        hit_cell(3, mem_l, mem_r);
    }
    if (view.disk) {
        table_text(ctx, dw, L"磁盘影响", D2D1_RECT_F{disk_l, hy, disk_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(4, disk_l);
        hit_cell(4, disk_l, disk_r);
    }
    if (view.gpu) {
        table_text(ctx, dw, L"GPU", D2D1_RECT_F{gpu_l, hy, gpu_r, hy + head_h}, px_head,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, kDim, alpha);
        sort_arrow(7, gpu_l);
        hit_cell(7, gpu_l, gpu_r);
    }
    {
        ComPtr<ID2D1SolidColorBrush> rule;
        ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.10f * alpha},
                                   rule.GetAddressOf());
        if (rule) {
            ctx->FillRectangle(D2D1_RECT_F{left, hy + head_h, right, hy + head_h + 1.f},
                               rule.Get());
        }
    }

    const D2D1_COLOR_F kScoreColor{1.00f, 0.84f, 0.54f, 1.f};
    const D2D1_COLOR_F kCpuColor{0.20f, 0.56f, 1.00f, 1.f};
    const D2D1_COLOR_F kMemColor{0.18f, 0.78f, 0.66f, 1.f};
    const D2D1_COLOR_F kDiskColor{0.62f, 0.50f, 1.00f, 1.f};

    // Click-sort: the daemon ships rows ranked by score; re-rank locally so a
    // header click reorders instantly, without a daemon round trip.
    std::vector<const DCompTree::ProcTopRow*> order;
    order.reserve(rows.size());
    for (const auto& r : rows) order.push_back(&r);
    if (view.sort_col >= 2 && view.sort_col <= 7) {
        auto metric = [&](const DCompTree::ProcTopRow* r) -> double {
            switch (view.sort_col) {
                case 2: return r->cpu;
                case 3: return r->mem_mb;
                case 4: return r->disk_kbps;
                case 5: return double(r->threads);
                case 7: return r->gpu_pct < 0.f ? -1.0 : double(r->gpu_pct);
                default: return double(r->handles);
            }
        };
        std::stable_sort(order.begin(), order.end(), [&](const auto* a, const auto* b) {
            const double ka = metric(a), kb = metric(b);
            return view.sort_dir ? ka < kb : ka > kb;
        });
    } else if (view.sort_col == 1 && view.sort_dir == 1) {
        std::stable_sort(order.begin(), order.end(), [](const auto* a, const auto* b) {
            return a->score < b->score;
        });
    }

    float y = hy + head_h + 1.f;
    int shown = 0;
    // Display order is published so the overlay can map a click back to the
    // row the user actually sees (the daemon's order differs once the user
    // sorts by another column).
    if (display) {
        display->clear();
        display->reserve(order.size());
        for (const auto* rp : order) {
            display->push_back(int(rp - rows.data()));
        }
    }
    // Hover / selection are stored as PIDs; resolve them against the CURRENT
    // order so a daemon refresh (which re-sorts) cannot move the highlight
    // onto a different process.
    const int scroll = pointer ? pointer->scroll : 0;
    int hover_row = -1;
    int selected_row = -1;
    if (pointer) {
        if (pointer->hover_pid > 0) {
            for (size_t i = 0; i < order.size(); ++i) {
                if (order[i]->pid == pointer->hover_pid) {
                    hover_row = int(i);
                    break;
                }
            }
        } else if (pointer->hover_row >= 0) {
            hover_row = pointer->hover_row;
        }
        if (pointer->selected_pid > 0) {
            for (size_t i = 0; i < order.size(); ++i) {
                if (order[i]->pid == pointer->selected_pid) {
                    selected_row = int(i);
                    break;
                }
            }
        } else if (pointer->selected_row >= 0) {
            selected_row = pointer->selected_row;
        }
    }
    for (size_t display_index = 0; display_index < order.size(); ++display_index) {
        // Scrolled-away rows keep their slot in the display order but are not
        // painted (the wheel scrolls the table).
        if (int(display_index) < scroll) continue;
        if (max_rows > 0 && shown >= max_rows) break;
        const auto* rp = order[display_index];
        const auto& r = *rp;
        ++shown;
        const int cpu_lv = level_at(r.cpu, kProcCpuWarn, kProcCpuCrit);
        const int mem_lv = level_at(r.mem_mb, kProcMemWarn, kProcMemCrit);
        const int dsk_lv = level_at(r.disk_kbps, kProcDiskWarn, kProcDiskCrit);
        // Pointer feedback: the hovered row gets a faint wash, the selected
        // row a brighter one plus an accent bar on the left.
        if (int(display_index) == hover_row || int(display_index) == selected_row) {
            const bool selected = int(display_index) == selected_row;
            ComPtr<ID2D1SolidColorBrush> hl;
            ctx->CreateSolidColorBrush(
                D2D1_COLOR_F{1.f, 1.f, 1.f, selected ? 0.10f : 0.05f}, hl.GetAddressOf());
            if (hl) {
                ctx->FillRectangle(D2D1_RECT_F{left - 4.f, y - 1.f, right, y + row_h - 2.f},
                                   hl.Get());
            }
            if (selected) {
                ComPtr<ID2D1SolidColorBrush> bar;
                ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.20f, 0.56f, 1.f, 0.95f}, bar.GetAddressOf());
                if (bar) {
                    ctx->FillRectangle(D2D1_RECT_F{left - 4.f, y - 1.f, left - 1.f, y + row_h - 2.f},
                                       bar.Get());
                }
            }
        }
        // Like taskinformer, only the metric cells carry emphasis colour; the
        // process name and the row itself stay neutral so a busy row does not
        // turn into a block of red.
        table_text(ctx, dw, r.name.c_str(),
                   D2D1_RECT_F{name_l, y, name_r, y + px_value * 1.5f}, px_value,
                   DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING,
                   D2D1_COLOR_F{1.f, 0.98f, 0.96f, 0.94f}, alpha);
        if (view.category) {
            table_text(ctx, dw, kCategoryLabel(r.category),
                       D2D1_RECT_F{cat_l, y, cat_r, y + px_value * 1.5f}, px_value,
                       DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER,
                       D2D1_COLOR_F{1.f, 1.f, 1.f, 0.62f}, alpha);
        }

        wchar_t buf[32];
        if (view.score) {
            swprintf_s(buf, L"%.1f", r.score);
            table_text(ctx, dw, buf, D2D1_RECT_F{score_l, y, score_r, y + px_value * 1.5f},
                       px_value, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING,
                       kValue, alpha);
            table_bar(ctx, D2D1_RECT_F{score_l, y, score_r, y + row_h - 2.f},
                      max_score > 0.f ? r.score / max_score : 0.f, kScoreColor, alpha);
        }

        if (view.threads) {
            swprintf_s(buf, L"%d", r.threads);
            table_text(ctx, dw, buf, D2D1_RECT_F{thr_l, y, thr_r, y + px_value * 1.5f},
                       px_value, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING,
                       D2D1_COLOR_F{1.f, 1.f, 1.f, 0.72f}, alpha);
        }

        if (view.handles) {
            swprintf_s(buf, L"%d", r.handles);
            table_text(ctx, dw, buf, D2D1_RECT_F{hdl_l, y, hdl_r, y + px_value * 1.5f},
                       px_value, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING,
                       D2D1_COLOR_F{1.f, 1.f, 1.f, 0.72f}, alpha);
        }

        if (view.cpu) {
            D2D1_COLOR_F accent = severity_color(51, 143, 255, cpu_lv);
            swprintf_s(buf, L"%.0f%%", r.cpu);
            table_text(ctx, dw, buf, D2D1_RECT_F{cpu_l, y, cpu_r, y + px_value * 1.5f},
                       px_value,
                       cpu_lv > 0 ? DWRITE_FONT_WEIGHT_BOLD : DWRITE_FONT_WEIGHT_NORMAL,
                       DWRITE_TEXT_ALIGNMENT_TRAILING,
                       cpu_lv > 0 ? accent : kValue, alpha);
            table_bar(ctx, D2D1_RECT_F{cpu_l, y, cpu_r, y + row_h - 2.f},
                      max_cpu > 0.f ? r.cpu / max_cpu : 0.f, accent, alpha);
        }

        if (view.mem) {
            D2D1_COLOR_F accent = severity_color(46, 199, 168, mem_lv);
            if (r.mem_mb >= 1024.f) {
                swprintf_s(buf, L"%.1fG", r.mem_mb / 1024.f);
            } else {
                swprintf_s(buf, L"%.0fM", r.mem_mb);
            }
            table_text(ctx, dw, buf, D2D1_RECT_F{mem_l, y, mem_r, y + px_value * 1.5f},
                       px_value,
                       mem_lv > 0 ? DWRITE_FONT_WEIGHT_BOLD : DWRITE_FONT_WEIGHT_NORMAL,
                       DWRITE_TEXT_ALIGNMENT_TRAILING,
                       mem_lv > 0 ? accent : kValue, alpha);
            table_bar(ctx, D2D1_RECT_F{mem_l, y, mem_r, y + row_h - 2.f},
                      max_mem > 0.f ? r.mem_mb / max_mem : 0.f, accent, alpha);
        }

        if (view.disk) {
            D2D1_COLOR_F accent = severity_color(159, 128, 255, dsk_lv);
            if (r.disk_kbps >= 1024.f) {
                swprintf_s(buf, L"%.1fM/s", r.disk_kbps / 1024.f);
            } else {
                swprintf_s(buf, L"%.0fK/s", r.disk_kbps);
            }
            table_text(ctx, dw, buf, D2D1_RECT_F{disk_l, y, disk_r, y + px_value * 1.5f},
                       px_value,
                       dsk_lv > 0 ? DWRITE_FONT_WEIGHT_BOLD : DWRITE_FONT_WEIGHT_NORMAL,
                       DWRITE_TEXT_ALIGNMENT_TRAILING,
                       dsk_lv > 0 ? accent : kValue, alpha);
            table_bar(ctx, D2D1_RECT_F{disk_l, y, disk_r, y + row_h - 2.f},
                      max_disk > 0.f ? r.disk_kbps / max_disk : 0.f, accent, alpha);
        }

        if (view.gpu) {
            // GPU utilisation + dedicated memory in one cell: "7% 0.3G".
            // A process with no GPU activity reports -1 and renders dim "—".
            if (r.gpu_pct >= 0.f || r.gpu_dedicated_mb >= 0.f) {
                const int gpu_lv = level_at(r.gpu_pct, kProcGpuWarn, kProcGpuCrit);
                D2D1_COLOR_F accent = severity_color(77, 209, 102, gpu_lv);
                wchar_t vram[16] = L"";
                if (r.gpu_dedicated_mb >= 1024.f) {
                    swprintf_s(vram, L" %.1fG", r.gpu_dedicated_mb / 1024.f);
                } else if (r.gpu_dedicated_mb >= 0.f) {
                    swprintf_s(vram, L" %.0fM", r.gpu_dedicated_mb);
                }
                swprintf_s(buf, L"%.0f%%%s", std::max(r.gpu_pct, 0.f), vram);
                table_text(ctx, dw, buf, D2D1_RECT_F{gpu_l, y, gpu_r, y + px_value * 1.5f},
                           px_value,
                           gpu_lv > 0 ? DWRITE_FONT_WEIGHT_BOLD : DWRITE_FONT_WEIGHT_NORMAL,
                           DWRITE_TEXT_ALIGNMENT_TRAILING,
                           gpu_lv > 0 ? accent : kValue, alpha);
                table_bar(ctx, D2D1_RECT_F{gpu_l, y, gpu_r, y + row_h - 2.f},
                          max_gpu > 0.f ? r.gpu_pct / max_gpu : 0.f, accent, alpha);
            } else {
                table_text(ctx, dw, L"—", D2D1_RECT_F{gpu_l, y, gpu_r, y + px_value * 1.5f},
                           px_value, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING,
                           D2D1_COLOR_F{1.f, 1.f, 1.f, 0.35f}, alpha);
            }
        }

        if (hits) {
            // The whole row is clickable, not just the name cell.
            hits->push_back(DCompTree::ProcTopHit{
                RECT{LONG(left - 4.f), LONG(y - 1.f), LONG(right), LONG(y + row_h - 2.f)}, 0, 1,
                int(display_index)});
        }
        y += row_h;
    }

    // Footer: the selected row's details replace the verdict line while a row
    // is selected — the user asked "what is this process?", not a summary.
    if (selected_row >= 0 && selected_row < int(order.size())) {
        const auto& r = *order[selected_row];
        wchar_t detail[512];
        const wchar_t* path = r.image_path.empty() ? L"（路径未知）" : r.image_path.c_str();
        if (r.mem_mb >= 1024.f) {
            swprintf_s(detail, L"选中：%s · PID %d · %s · CPU %.0f%% · 内存 %.1f GB",
                       r.name.c_str(), r.pid, path, r.cpu, r.mem_mb / 1024.f);
        } else {
            swprintf_s(detail, L"选中：%s · PID %d · %s · CPU %.0f%% · 内存 %.0f MB",
                       r.name.c_str(), r.pid, path, r.cpu, r.mem_mb);
        }
        table_text(ctx, dw, detail,
                   D2D1_RECT_F{left, y + 4.f * scale, right, y + 22.f * scale}, 13.f * scale,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
                   D2D1_COLOR_F{0.72f, 0.84f, 1.f, 0.92f}, alpha);
    } else if (view.verdict) {
        // The verdict talks about the TOP VISIBLE row, not the daemon's #1 —
        // after a scroll the first row on screen is the interesting one.
        const auto& top_row = order.empty() ? rows.front() : *order.front();
        wchar_t verdict[160];
        if (top_row.mem_mb >= 1024.f) {
            swprintf_s(verdict, L"整体判断：热点是 %s（CPU %.0f%%，工作集 %.1f GB）",
                       top_row.name.c_str(), top_row.cpu, top_row.mem_mb / 1024.f);
        } else {
            swprintf_s(verdict, L"整体判断：热点是 %s（CPU %.0f%%，工作集 %.0f MB）",
                       top_row.name.c_str(), top_row.cpu, top_row.mem_mb);
        }
        table_text(ctx, dw, verdict,
                   D2D1_RECT_F{left, y + 4.f * scale, right, y + 22.f * scale}, 13.f * scale,
                   DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
                   D2D1_COLOR_F{1.f, 1.f, 1.f, 0.72f}, alpha);
    }
}

constexpr float kHotspotH = 88.f;
constexpr float kCoreStripH = 50.f;

/// One thin bar per logical processor, taskinformer style: bottom-anchored
/// fill over a dim track, amber above 60% and red above 85%.
static void paint_proctop_cores(ID2D1DeviceContext* ctx, IDWriteFactory* dw,
                                D2D1_SIZE_F size, const std::vector<unsigned>& cores,
                                float top, float scale, float alpha) {
    if (cores.empty()) return;
    const float left = kCardPad + 6.f;
    const float right = size.width - kCardPad;
    unsigned sum = 0, peak = 0, peak_i = 0;
    for (size_t i = 0; i < cores.size(); ++i) {
        sum += cores[i];
        if (cores[i] > peak) {
            peak = cores[i];
            peak_i = unsigned(i);
        }
    }
    const unsigned avg = unsigned(sum / cores.size());
    wchar_t head[160];
    swprintf_s(head, L"每核负载 · %u 核 · 平均 %u%% · 最高 %u%% (核 %u)",
               unsigned(cores.size()), avg, peak, peak_i + 1);
    table_text(ctx, dw, head, D2D1_RECT_F{left, top, right, top + 18.f * scale},
               12.f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
               D2D1_COLOR_F{1.f, 1.f, 1.f, 0.62f}, alpha);

    const float bar_top = top + 20.f * scale;
    const float bar_h = 24.f * scale;
    const float avail = right - left;
    const int n = int(cores.size());
    const float gap = n > 48 ? 1.f : 2.f;
    const float cell = avail / float(n);
    const float bw = std::max(2.f, cell - gap);
    ComPtr<ID2D1SolidColorBrush> track;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.07f * alpha},
                               track.GetAddressOf());
    for (int i = 0; i < n; ++i) {
        const float x = left + float(i) * cell;
        if (track) {
            ctx->FillRectangle(D2D1_RECT_F{x, bar_top, x + bw, bar_top + bar_h}, track.Get());
        }
        const int lv = level_at(float(cores[i]), 60.f, 85.f);
        D2D1_COLOR_F c = severity_color(51, 143, 255, lv);
        const float hgt = bar_h * (float(cores[i]) / 100.f);
        if (hgt <= 0.f) continue;
        ComPtr<ID2D1SolidColorBrush> fill;
        ctx->CreateSolidColorBrush(D2D1_COLOR_F{c.r, c.g, c.b, 0.95f * alpha},
                                   fill.GetAddressOf());
        if (fill) {
            ctx->FillRectangle(D2D1_RECT_F{x, bar_top + bar_h - hgt, x + bw, bar_top + bar_h},
                               fill.Get());
        }
    }
}

/// Three accent cards spotlighting the busiest process per metric — the
/// taskinformer "at a glance" row. Values turn amber/red at the same
/// per-process thresholds the table cells use.
static void paint_proctop_hotspots(ID2D1DeviceContext* ctx, IDWriteFactory* dw,
                                   D2D1_SIZE_F size,
                                   const std::vector<DCompTree::ProcTopRow>& rows,
                                   float top, float scale, float alpha) {
    if (rows.empty()) return;
    const DCompTree::ProcTopRow* best[3] = {nullptr, nullptr, nullptr};
    for (const auto& r : rows) {
        if (!best[0] || r.cpu > best[0]->cpu) best[0] = &r;
        if (!best[1] || r.mem_mb > best[1]->mem_mb) best[1] = &r;
        if (!best[2] || r.disk_kbps > best[2]->disk_kbps) best[2] = &r;
    }
    const float left = kCardPad + 6.f;
    const float right = size.width - kCardPad;
    const float gap = 10.f * scale;
    const float w = (right - left - gap * 2.f) / 3.f;
    const float h = kHotspotH * scale;
    static const wchar_t* kTitles[3] = {L"CPU 最高", L"内存 最大", L"磁盘 最忙"};
    for (int i = 0; i < 3; ++i) {
        const auto* r = best[i];
        if (!r) continue;
        const float x = left + float(i) * (w + gap);
        int level = 0;
        wchar_t value[32];
        D2D1_COLOR_F accent{0.2f, 0.56f, 1.f, 1.f};
        if (i == 0) {
            level = level_at(r->cpu, kProcCpuWarn, kProcCpuCrit);
            swprintf_s(value, L"%.1f%%", r->cpu);
            accent = severity_color(51, 143, 255, level);
        } else if (i == 1) {
            level = level_at(r->mem_mb, kProcMemWarn, kProcMemCrit);
            if (r->mem_mb >= 1024.f) {
                swprintf_s(value, L"%.1fG", r->mem_mb / 1024.f);
            } else {
                swprintf_s(value, L"%.0fM", r->mem_mb);
            }
            accent = severity_color(46, 199, 168, level);
        } else {
            level = level_at(r->disk_kbps, kProcDiskWarn, kProcDiskCrit);
            if (r->disk_kbps >= 1024.f) {
                swprintf_s(value, L"%.1fM/s", r->disk_kbps / 1024.f);
            } else {
                swprintf_s(value, L"%.0fK/s", r->disk_kbps);
            }
            accent = severity_color(159, 128, 255, level);
        }
        ComPtr<ID2D1SolidColorBrush> fill;
        ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.055f * alpha},
                                   fill.GetAddressOf());
        if (fill) {
            D2D1_ROUNDED_RECT rr{D2D1_RECT_F{x, top, x + w, top + h}, 12.f, 12.f};
            ctx->FillRoundedRectangle(rr, fill.Get());
        }
        ComPtr<ID2D1SolidColorBrush> stripe;
        ctx->CreateSolidColorBrush(D2D1_COLOR_F{accent.r, accent.g, accent.b,
                                                (level > 0 ? 0.95f : 0.7f) * alpha},
                                   stripe.GetAddressOf());
        if (stripe) {
            D2D1_ROUNDED_RECT rr{D2D1_RECT_F{x + 4.f, top + 12.f, x + 8.f, top + h - 12.f},
                                 2.f, 2.f};
            ctx->FillRoundedRectangle(rr, stripe.Get());
        }
        table_text(ctx, dw, kTitles[i],
                   D2D1_RECT_F{x + 16.f, top + 6.f, x + w - 8.f, top + 24.f * scale},
                   11.5f * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING,
                   D2D1_COLOR_F{1.f, 1.f, 1.f, 0.5f}, alpha);
        table_text(ctx, dw, value,
                   D2D1_RECT_F{x + 16.f, top + 22.f * scale, x + w - 8.f, top + 52.f * scale},
                   24.f * scale, DWRITE_FONT_WEIGHT_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING,
                   accent, alpha);
        table_text(ctx, dw, r->name.c_str(),
                   D2D1_RECT_F{x + 16.f, top + 58.f * scale, x + w - 8.f, top + h - 4.f},
                   13.f * scale, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING,
                   D2D1_COLOR_F{1.f, 0.98f, 0.96f, level > 0 ? 0.95f : 0.8f}, alpha);
    }
}

static void text_painter_card(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
    ComPtr<ID2D1SolidColorBrush> bg;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.03f, 0.045f, 0.07f, 0.68f}, bg.GetAddressOf());
    if (bg) {
        D2D1_ROUNDED_RECT rr{D2D1_RECT_F{0, 0, size.width, size.height}, 18.f, 18.f};
        ctx->FillRoundedRectangle(rr, bg.Get());
        ComPtr<ID2D1SolidColorBrush> border;
        ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.10f}, border.GetAddressOf());
        if (border) ctx->DrawRoundedRectangle(rr, border.Get(), 1.f);
    }
    ComPtr<ID2D1SolidColorBrush> accent;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.f, 0.48f, 1.f, 0.85f}, accent.GetAddressOf());
    if (accent) {
        D2D1_ROUNDED_RECT bar{D2D1_RECT_F{0, 0, 4.f, size.height}, 2.f, 2.f};
        ctx->FillRoundedRectangle(bar, accent.Get());
    }
    auto* p = static_cast<TextPaintCtx*>(user);
    const DCompTree::ProcTopView fallback;
    const DCompTree::ProcTopView& view = p->view ? *p->view : fallback;
    const float s = float(p->scale);
    const bool has_rows = p->rows && !p->rows->empty();

    int nseries = 0;
    if (view.graphs && p->levels) {
        for (int i = 0; i < 5; ++i) {
            if (p->graphs[i] && !p->graphs[i]->empty()) ++nseries;
        }
    }

    float top = kCardPad;
    if (p->stat && p->stat->valid && view.stats) {
        paint_proctop_stats(ctx, p->dwrite, size, *p->stat, top, s, p->alpha, view);
        top += proctop_stats_h(view) * s;
    } else {
        // No header strip: the title still needs its line before the table.
        float title_h = (has_rows && p->header_lines > 0)
                            ? p->font_px * s * 1.42f * float(p->header_lines)
                            : 34.f * s;
        top += title_h;
    }
    if (has_rows && view.hotspots) {
        paint_proctop_hotspots(ctx, p->dwrite, size, *p->rows, top + 8.f * s, s, p->alpha);
        top += (kHotspotH + 10.f) * s;
    }
    if (view.cores && p->cores && !p->cores->empty()) {
        paint_proctop_cores(ctx, p->dwrite, size, *p->cores, top + 6.f * s, s, p->alpha);
        top += kCoreStripH * s;
    }

    const float row_h = float(view.row_h) * s;
    const bool has_selection = p->pointer && p->pointer->selected_pid != 0;
    const float head_foot =
        kTableHeadH * s + ((view.verdict || has_selection) ? (kTableFootH + 4.f) * s : 0.f);
    const float chart_gap = kChartGap;
    // Smallest chart band we accept: 42px per series plus label gaps.
    const float min_chart =
        nseries > 0 ? (42.f * s * float(nseries) + float(nseries - 1) * chart_gap + 14.f * s)
                    : 0.f;

    float table_top = top + 6.f * s;
    float avail = size.height - kCardPad - table_top - 8.f * s;
    int shown = 0;
    if (has_rows && view.table) {
        shown = view.table_rows > 0 ? std::min<int>(view.table_rows, int(p->rows->size()))
                                    : int(p->rows->size());
    }

    float chart_band = 0.f;
    if (shown > 0) {
        if (view.table_rows > 0 && nseries > 0) {
            // Capped table: the charts get the rest, but no single series
            // should grow into a mostly-empty slab — once the band reaches
            // 200px per series the surplus rows go back to the table.
            const float max_chart =
                200.f * s * float(nseries) + float(nseries - 1) * chart_gap + 14.f * s;
            while (shown > 3 && head_foot + float(shown) * row_h + min_chart > avail) --shown;
            while (shown < int(p->rows->size()) &&
                   avail - (head_foot + float(shown + 1) * row_h) >= max_chart) {
                ++shown;
            }
            chart_band = std::max(min_chart, avail - (head_foot + float(shown) * row_h));
            chart_band = std::min(chart_band, std::max(max_chart, min_chart));
        } else {
            // Auto: fill the card with rows; charts keep their default band.
            float fixed_chart = chart_band_h(nseries) * s;
            int fit = int(std::max(0.f, (avail - head_foot - fixed_chart) / row_h));
            shown = std::min(shown, std::max(0, fit));
            chart_band = fixed_chart;
        }
        if (shown > 0) {
            paint_proctop_table(ctx, p->dwrite, size, *p->rows, table_top, s, p->alpha, view,
                                shown, p->hits, p->pointer, p->display);
        }
    } else if (nseries > 0) {
        chart_band = std::max(min_chart, avail);
    }

    if (nseries > 0 && chart_band > 0.f) {
        paint_graphs(ctx, p->dwrite, size, p->graphs, p->levels, p->values, p->alpha, chart_band);
    }
    text_painter(ctx, size, user);
}

void DCompTree::draw_clock(const wchar_t* text, int align, double scale, const RECT* anchor) {
    int ax = anchor ? anchor->left : 0;
    int ay = anchor ? anchor->top : 0;
    int aw = anchor ? anchor->right - anchor->left : width_;
    int ah = anchor ? anchor->bottom - anchor->top : height_;
    int w = std::min(620, aw);
    int h = 150;
    if (!ensure_text_layer(clock_, w, h)) return;
    float ox = 0, oy = 0;
    align_rect(align, w, h, aw, ah, 28, &ox, &oy);
    int offx = 0, offy = 0;
    widget_offset(NV_WIDGET_CLOCK, &offx, &offy);
    clock_.visual->SetOffsetX(ax + ox + float(offx));
    clock_.visual->SetOffsetY(ay + oy + float(offy));
    TextPaintCtx p{dwrite_.Get(), text, 0.85f, scale, 64.f, DWRITE_FONT_WEIGHT_SEMI_LIGHT, 0.f};
    paint_text_layer(clock_, text_painter, &p);
    // Hit rect = the measured HH:MM box, centred in the layer like the
    // painter draws it. The 620x150 layer is far wider than the text; an
    // overlay parked on the full layer would block desktop clicks around it.
    float tw = 0, th = 0;
    if (measure_text(text, 64.f * float(scale), DWRITE_FONT_WEIGHT_SEMI_LIGHT, L"Segoe UI",
                     float(w), float(h), &tw, &th)) {
        publish_widget_rect(NV_WIDGET_CLOCK,
                            centred_hit_rect(ax, ox, ay, oy, offx, offy, w, h, tw, th));
    } else {
        invalidate_widget_rect(NV_WIDGET_CLOCK);
    }
}

void DCompTree::clear_clock() {
    if (clock_.valid()) {
        paint_text_layer(clock_, [](ID2D1DeviceContext* c, D2D1_SIZE_F, void*) {
            c->Clear(D2D1_COLOR_F{0, 0, 0, 0});
        }, nullptr);
    }
    invalidate_widget_rect(NV_WIDGET_CLOCK);
}

void DCompTree::draw_lyric_current(const wchar_t* text, float alpha, int align, double scale,
                                   const RECT* anchor) {
    int ax = anchor ? anchor->left : 0;
    int ay = anchor ? anchor->top : 0;
    int aw = anchor ? anchor->right - anchor->left : width_;
    int ah = anchor ? anchor->bottom - anchor->top : height_;
    int w = std::min(1900, aw);
    int h = 200;
    if (!ensure_text_layer(lyric_, w, h)) return;
    float ox = 0, oy = 0;
    align_rect(align, w, h, aw, ah, 44, &ox, &oy);
    int offx = 0, offy = 0;
    widget_offset(NV_WIDGET_LYRICS, &offx, &offy);
    lyric_.visual->SetOffsetX(ax + ox + float(offx));
    lyric_.visual->SetOffsetY(ay + oy + float(offy));
    TextPaintCtx p{dwrite_.Get(), text, alpha, scale, 46.f, DWRITE_FONT_WEIGHT_NORMAL, 0.f};
    paint_text_layer(lyric_, text_painter, &p);
    // Only the CURRENT line is interactive (the dim next-line preview is not).
    float tw = 0, th = 0;
    if (measure_text(text, 46.f * float(scale), DWRITE_FONT_WEIGHT_NORMAL, L"Segoe UI",
                     float(w), float(h), &tw, &th)) {
        publish_widget_rect(NV_WIDGET_LYRICS,
                            centred_hit_rect(ax, ox, ay, oy, offx, offy, w, h, tw, th));
    } else {
        invalidate_widget_rect(NV_WIDGET_LYRICS);
    }
}

void DCompTree::draw_lyric_next(const wchar_t* text, int align, double scale, const RECT* anchor) {
    int ax = anchor ? anchor->left : 0;
    int ay = anchor ? anchor->top : 0;
    int aw = anchor ? anchor->right - anchor->left : width_;
    int ah = anchor ? anchor->bottom - anchor->top : height_;
    int w = std::min(1900, aw);
    int h = 120;
    if (!ensure_text_layer(lyric_next_, w, h)) return;
    float ox = 0, oy = 0;
    align_rect(align, w, h, aw, ah, 20, &ox, &oy);
    // The preview always faces away from the screen edge: above the current
    // line for bottom layouts, below it for top layouts. The -128 offset keeps
    // ~16px of clear space between the two text blocks (at the 0.6 preview
    // scale the surfaces themselves overlap, but both are transparent).
    bool top_layout = align == NV_ALIGN_TOP_LEFT || align == NV_ALIGN_TOP_CENTER
                      || align == NV_ALIGN_TOP_RIGHT;
    lyric_next_.visual->SetOffsetX(ax + ox);
    lyric_next_.visual->SetOffsetY(ay + (top_layout ? oy + 128.f : oy - 128.f));
    TextPaintCtx p{dwrite_.Get(), text, 0.4f, scale * 0.6, 46.f, DWRITE_FONT_WEIGHT_NORMAL, 0.f};
    paint_text_layer(lyric_next_, text_painter, &p);
}

void DCompTree::clear_lyric_next() {
    if (!lyric_next_.valid()) return;
    paint_text_layer(lyric_next_, [](ID2D1DeviceContext* c, D2D1_SIZE_F, void*) {
        c->Clear(D2D1_COLOR_F{0, 0, 0, 0});
    }, nullptr);
}

void DCompTree::draw_text_widget(int slot_idx, const wchar_t* text, int align, double scale,
                                 const RECT* anchor) {
    if (slot_idx < 0 || slot_idx >= NVDESK_TEXT_SLOT_COUNT) return;
    TextLayer& layer = text_slots_[slot_idx];
    int ax = anchor ? anchor->left : 0;
    int ay = anchor ? anchor->top : 0;
    int aw = anchor ? anchor->right - anchor->left : width_;
    int ah = anchor ? anchor->bottom - anchor->top : height_;
    const bool detailed = slot_idx == int(NV_WIDGET_PROCTOP) - int(NV_WIDGET_TEXT);
    const auto& view = proctop_view_;
    // Monospaced 26px keeps the space-padded columns of the process table
    // aligned; the card is sized from the same constant so the panel height
    // tracks the row count exactly.
    constexpr float kProctopPx = 26.f;
    // The 68-cell process table measures ~990px in this face, so the card
    // needs ~1030px of inner width; 1100 leaves a little slack on the 1200px
    // portrait panel. With fill=1 the card instead stretches to the monitor
    // work area minus a 28px margin on each side.
    int w = std::min(detailed ? 1100 : 760, aw);
    int h = 340;
    int lines = 1;
    if (detailed) {
        // Fit the glass card to the number of rows so a 5-row list and a
        // 40-row list both look tight instead of leaving a large empty panel.
        // The engine-painted table and the chart band add fixed reserves.
        for (const wchar_t* q = text; q && *q; ++q) {
            if (*q == L'\n') ++lines;
        }
        h = int(std::max(kProctopPx * float(scale) * 1.42f * float(lines),
                         proctop_stat_.valid && view.stats ? proctop_stats_h(view) * float(scale)
                                                           : 0.f) +
                40.f +
                (proctop_table_h(view.table_rows > 0
                                     ? std::min(view.table_rows, proctop_row_count())
                                     : proctop_row_count(),
                                 view, proctop_selected_pid_ != 0) +
                 chart_band_h(view.graphs ? proctop_graph_rows() : 0) +
                 (view.hotspots && proctop_row_count() > 0 ? kHotspotH + 10.f : 0.f) +
                 (view.cores && !proctop_cores_.empty() ? kCoreStripH : 0.f)) *
                    float(scale));
        h = std::max(140, std::min(h, 1080));
        if (view.fill) {
            w = std::max(360, std::min(aw - 56, 2400));
            h = std::max(300, std::min(ah - 56, 2300));
        }
    }
    if (!ensure_text_layer(layer, w, h)) return;
    float ox = 0, oy = 0;
    align_rect(align, w, h, aw, ah, 28, &ox, &oy);
    int offx = 0, offy = 0;
    widget_offset(int(NV_WIDGET_TEXT) + slot_idx, &offx, &offy);
    layer.visual->SetOffsetX(ax + ox + float(offx));
    layer.visual->SetOffsetY(ay + oy + float(offy));
    if (!detailed) {
        // Generic widget hit rect: the measured text box (the layer is much
        // larger than e.g. a two-line weather readout, and an overlay parked
        // on the whole layer would block desktop clicks in the empty area).
        float tw = 0, th = 0;
        if (measure_text(text, 34.f * float(scale), DWRITE_FONT_WEIGHT_NORMAL, L"Segoe UI",
                         float(w), float(h), &tw, &th)) {
            publish_widget_rect(int(NV_WIDGET_TEXT) + slot_idx,
                                centred_hit_rect(ax, ox, ay, oy, offx, offy, w, h, tw, th));
        } else {
            invalidate_widget_rect(int(NV_WIDGET_TEXT) + slot_idx);
        }
    }
    static int last_w = -1, last_h = -1, last_x = -1, last_y = -1;
    if (detailed && (w != last_w || h != last_h || int(ax + ox) != last_x || int(ay + oy) != last_y)) {
        NV_LOG_INFO(L"proctop layer w=%d h=%d x=%d y=%d", w, h, int(ax + ox), int(ay + oy));
        last_w = w;
        last_h = h;
        last_x = int(ax + ox);
        last_y = int(ay + oy);
    }
    // Slightly smaller and dimmer than the clock; explicit \n in the feed
    // breaks lines (DirectWrite honors LF even with NO_WRAP).
    TextPaintCtx p{dwrite_.Get(), text, detailed ? 0.92f : 0.8f, scale,
                   detailed ? kProctopPx : 34.f, DWRITE_FONT_WEIGHT_NORMAL,
                   detailed ? 18.f : 0.f,
                   detailed ? mono_family(dwrite_.Get()) : L"Segoe UI"};
    if (detailed) {
        p.top_align = true;
        p.bottom_reserve =
            view.graphs ? chart_band_h(proctop_graph_rows()) * float(scale) : 0.f;
        for (int i = 0; i < 5; ++i) p.graphs[i] = &proctop_graph_[i];
        p.levels = proctop_level_;
        p.values = proctop_value_;
        p.header_lines = lines;
        p.rows = &proctop_rows_;
        p.stat = &proctop_stat_;
        p.cores = &proctop_cores_;
        p.hits = &proctop_hits_;
        proctop_pointer_.hover_row = proctop_hover_row_;
        proctop_pointer_.selected_row = proctop_selected_row_;
        proctop_pointer_.hover_pid = proctop_hover_pid_;
        proctop_pointer_.selected_pid = proctop_selected_pid_;
        proctop_pointer_.scroll = proctop_scroll_;
        p.pointer = &proctop_pointer_;
        p.display = &proctop_display_;
        p.view = &view;
        proctop_hits_.clear();
        proctop_card_rect_ = RECT{LONG(ax + ox), LONG(ay + oy), LONG(ax + ox + w),
                                  LONG(ay + oy + h)};
        proctop_card_shown_ = !text || !*text ? false : true;
    }
    paint_text_layer(layer, detailed ? text_painter_card : text_painter, &p);
    if (detailed) {
        std::lock_guard<std::mutex> lk(proctop_ui_mutex_);
        proctop_hits_pub_ = proctop_hits_;
        proctop_display_pub_ = proctop_display_;
        proctop_card_pub_ = proctop_card_rect_;
    }
}

int DCompTree::proctop_graph_rows() const {
    int rows = 0;
    for (int i = 0; i < 5; ++i) {
        if (!proctop_graph_[i].empty()) ++rows;
    }
    return rows;
}

void DCompTree::set_proctop_graph(int series, const float* points, int count, int level,
                                  float value) {
    if (series < 0 || series >= 5) return;
    int n = std::max(0, std::min(count, 256));
    proctop_graph_[series].assign(points, points + n);
    proctop_level_[series] = level;
    proctop_value_[series] = value;
}

void DCompTree::set_proctop_row(int index, int count, const wchar_t* name, int category,
                                bool hot, float cpu, float mem_mb, float disk_kbps,
                                float score, int threads, int handles) {
    set_proctop_row_full(index, count, name, 0, nullptr, category, hot, cpu, mem_mb, disk_kbps,
                         score, threads, handles);
}

void DCompTree::set_proctop_row_full(int index, int count, const wchar_t* name, int pid,
                                     const wchar_t* image_path, int category, bool hot,
                                     float cpu, float mem_mb, float disk_kbps, float score,
                                     int threads, int handles, float gpu_pct,
                                     float gpu_dedicated_mb) {
    if (count <= 0) {
        proctop_rows_.clear();
        return;
    }
    count = std::min(count, 64);
    if (index < 0 || index >= count) return;
    if (int(proctop_rows_.size()) != count) proctop_rows_.resize(count);
    auto& row = proctop_rows_[index];
    row.name = name ? name : L"";
    row.pid = pid;
    row.image_path = image_path ? image_path : L"";
    row.category = category;
    row.hot = hot;
    row.cpu = cpu;
    row.mem_mb = mem_mb;
    row.disk_kbps = disk_kbps;
    row.gpu_pct = gpu_pct;
    row.gpu_dedicated_mb = gpu_dedicated_mb;
    row.score = score;
    row.threads = threads;
    row.handles = handles;
}

const DCompTree::ProcTopRow* DCompTree::proctop_display_row(int display_index) const {
    std::lock_guard<std::mutex> lk(proctop_ui_mutex_);
    if (display_index < 0 || display_index >= int(proctop_display_pub_.size())) return nullptr;
    const int idx = proctop_display_pub_[display_index];
    if (idx < 0 || idx >= int(proctop_rows_.size())) return nullptr;
    return &proctop_rows_[idx];
}

/// Resolve a display index to its PID using the published display order.
int DCompTree::proctop_pid_at(int display_index) const {
    std::lock_guard<std::mutex> lk(proctop_ui_mutex_);
    if (display_index < 0 || display_index >= int(proctop_display_pub_.size())) return 0;
    const int idx = proctop_display_pub_[display_index];
    if (idx < 0 || idx >= int(proctop_rows_.size())) return 0;
    return proctop_rows_[idx].pid;
}

/// Hover / selection are remembered by PID: the daemon re-sorts on every
/// refresh, so a row index would drift onto another process. A row without a
/// PID (never happens in practice — every process has one) simply cannot be
/// selected.
void DCompTree::set_proctop_hover(int row) {
    proctop_hover_row_ = row;
    proctop_hover_pid_ = proctop_pid_at(row);
}

void DCompTree::set_proctop_selected(int row) {
    proctop_selected_row_ = row;
    proctop_selected_pid_ = proctop_pid_at(row);
}

void DCompTree::set_proctop_cores(int start, int count, const unsigned* percent) {
    if (count <= 0 || start < 0) {
        proctop_cores_.clear();
        return;
    }
    size_t need = size_t(start) + size_t(count);
    if (proctop_cores_.size() < need) proctop_cores_.resize(need, 0u);
    for (int i = 0; i < count; ++i) {
        proctop_cores_[size_t(start + i)] = percent ? percent[i] : 0u;
    }
}

std::vector<DCompTree::ProcTopHit> DCompTree::proctop_header_hits() const {
    std::lock_guard<std::mutex> lk(proctop_ui_mutex_);
    return proctop_hits_pub_;
}

RECT DCompTree::proctop_card_rect() const {
    std::lock_guard<std::mutex> lk(proctop_ui_mutex_);
    return proctop_card_pub_;
}

bool DCompTree::proctop_card_visible() const { return proctop_card_shown_; }

void DCompTree::clear_text_widget(int slot_idx) {
    if (slot_idx < 0 || slot_idx >= NVDESK_TEXT_SLOT_COUNT) return;
    TextLayer& layer = text_slots_[slot_idx];
    if (!layer.valid()) return;
    paint_text_layer(layer, [](ID2D1DeviceContext* c, D2D1_SIZE_F, void*) {
        c->Clear(D2D1_COLOR_F{0, 0, 0, 0});
    }, nullptr);
    invalidate_widget_rect(int(NV_WIDGET_TEXT) + slot_idx);
}

// --- widget interaction (drag offsets + hit rects) --------------------------

void DCompTree::set_widget_offset(int kind, int dx, int dy) {
    if (kind < 0 || kind >= kWidCount) return;
    std::lock_guard<std::mutex> lk(widget_ui_mutex_);
    widget_off_[kind] = {dx, dy};
}

void DCompTree::widget_offset(int kind, int* dx, int* dy) const {
    if (dx) *dx = 0;
    if (dy) *dy = 0;
    if (kind < 0 || kind >= kWidCount) return;
    std::lock_guard<std::mutex> lk(widget_ui_mutex_);
    if (dx) *dx = widget_off_[kind].x;
    if (dy) *dy = widget_off_[kind].y;
}

void DCompTree::publish_widget_rect(int kind, const RECT& r) {
    if (kind < 0 || kind >= kWidCount) return;
    std::lock_guard<std::mutex> lk(widget_ui_mutex_);
    widget_rect_pub_[kind] = r;
}

void DCompTree::invalidate_widget_rect(int kind) {
    if (kind < 0 || kind >= kWidCount) return;
    std::lock_guard<std::mutex> lk(widget_ui_mutex_);
    widget_rect_pub_[kind] = RECT{};
}

bool DCompTree::widget_hit_rect(int kind, RECT* out) const {
    if (out) *out = RECT{};
    if (!out || kind < 0 || kind >= kWidCount) return false;
    // The proctop glass card already publishes its rect for its own input
    // overlay; reuse it so the widget menu and the card overlay agree.
    if (kind == NV_WIDGET_PROCTOP) {
        const RECT r = proctop_card_rect();
        if (r.right <= r.left || r.bottom <= r.top) return false;
        *out = r;
        return true;
    }
    std::lock_guard<std::mutex> lk(widget_ui_mutex_);
    const RECT& r = widget_rect_pub_[kind];
    if (r.right <= r.left || r.bottom <= r.top) return false;
    *out = r;
    return true;
}

bool DCompTree::measure_text(const wchar_t* text, float px, DWRITE_FONT_WEIGHT weight,
                             const wchar_t* family, float max_w, float max_h,
                             float* out_w, float* out_h) const {
    if (out_w) *out_w = 0;
    if (out_h) *out_h = 0;
    if (!text || !*text) return false;
    auto fmt = make_format(dwrite_.Get(), px, weight, DWRITE_TEXT_ALIGNMENT_CENTER, false, family);
    if (!fmt) return false;
    ComPtr<IDWriteTextLayout> layout;
    if (FAILED(dwrite_->CreateTextLayout(text, UINT32(wcslen(text)), fmt.Get(), max_w, max_h,
                                         layout.GetAddressOf())) ||
        !layout) {
        return false;
    }
    DWRITE_TEXT_METRICS m{};
    if (FAILED(layout->GetMetrics(&m)) || m.width <= 0 || m.height <= 0) return false;
    if (out_w) *out_w = m.width;
    if (out_h) *out_h = m.height;
    return true;
}

void DCompTree::clear_lyrics() {
    if (lyric_.valid()) {
        float ox, oy;
        align_rect(NV_ALIGN_BOTTOM_CENTER, lyric_.width, lyric_.height, width_, height_, 44, &ox, &oy);
        lyric_.visual->SetOffsetX(ox);
        lyric_.visual->SetOffsetY(oy);
        paint_text_layer(lyric_, [](ID2D1DeviceContext* c, D2D1_SIZE_F, void*) {
            c->Clear(D2D1_COLOR_F{0, 0, 0, 0});
        }, nullptr);
    }
    if (lyric_next_.valid()) {
        paint_text_layer(lyric_next_, [](ID2D1DeviceContext* c, D2D1_SIZE_F, void*) {
            c->Clear(D2D1_COLOR_F{0, 0, 0, 0});
        }, nullptr);
    }
    invalidate_widget_rect(NV_WIDGET_LYRICS);
}

// --- organizer boxes ---------------------------------------------------------

DCompTree::IconEntry* DCompTree::icon_for(const std::wstring& path) {
    auto it = icon_cache_.find(path);
    if (it != icon_cache_.end()) return &it->second;

    IconEntry entry;
    DWORD attrs = GetFileAttributesW(path.c_str());
    entry.is_dir = attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;

    // display name: file name with the last extension stripped (directories
    // keep their name verbatim)
    size_t slash = path.find_last_of(L"\\/");
    entry.name = slash == std::wstring::npos ? path : path.substr(slash + 1);
    if (!entry.is_dir) {
        size_t dot = entry.name.find_last_of(L'.');
        if (dot != std::wstring::npos && dot > 0) entry.name.resize(dot);
    }

    // shell icon (resolves .lnk targets) → WIC bitmap → D2D bitmap
    SHFILEINFOW sfi{};
    DWORD_PTR ok = SHGetFileInfoW(path.c_str(), entry.is_dir ? FILE_ATTRIBUTE_DIRECTORY
                                                             : FILE_ATTRIBUTE_NORMAL,
                                  &sfi, sizeof(sfi), SHGFI_ICON | SHGFI_USEFILEATTRIBUTES);
    if (ok && sfi.hIcon) {
        ComPtr<IWICImagingFactory2> wic;
        if (SUCCEEDED(CoCreateInstance(CLSID_WICImagingFactory2, nullptr, CLSCTX_INPROC_SERVER,
                                       IID_PPV_ARGS(wic.GetAddressOf())))) {
            ComPtr<IWICBitmap> wic_bmp;
            if (SUCCEEDED(wic->CreateBitmapFromHICON(sfi.hIcon, wic_bmp.GetAddressOf()))) {
                ComPtr<IWICFormatConverter> conv;
                if (SUCCEEDED(wic->CreateFormatConverter(conv.GetAddressOf())) &&
                    SUCCEEDED(conv->Initialize(wic_bmp.Get(), GUID_WICPixelFormat32bppPBGRA,
                                               WICBitmapDitherTypeNone, nullptr, 0.f,
                                               WICBitmapPaletteTypeCustom))) {
                    D2D1_BITMAP_PROPERTIES1 props{};
                    props.pixelFormat =
                        D2D1_PIXEL_FORMAT{DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED};
                    d2d_ctx_->CreateBitmapFromWicBitmap(conv.Get(), &props,
                                                        entry.bitmap.GetAddressOf());
                }
            }
        }
        DestroyIcon(sfi.hIcon);
    }

    // Cap the cache: desktops reshuffle rarely, and 256 icons at 32px is a few MB.
    if (icon_cache_.size() >= 256) icon_cache_.clear();
    auto [ins, _] = icon_cache_.emplace(path, std::move(entry));
    return &ins->second;
}

namespace {

struct BoxPaintCtx {
    DCompTree* tree;
    const DCompTree::BoxRender* box;
    int hover_item;
};

void draw_box_panel(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
    auto* p = static_cast<BoxPaintCtx*>(user);
    const DCompTree::BoxRender& box = *p->box;

    ComPtr<ID2D1SolidColorBrush> fill, line, text_brush, dim;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{0.05f, 0.07f, 0.11f, 0.52f}, fill.GetAddressOf());
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.10f}, line.GetAddressOf());
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.92f}, text_brush.GetAddressOf());
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.55f}, dim.GetAddressOf());
    if (!fill) return;
    if (box.accent.a > 0.01f) {
        D2D1_COLOR_F a{box.accent.r, box.accent.g, box.accent.b, 0.52f};
        fill->SetColor(a);
    }

    // panel: translucent rounded rect + hairline border
    D2D1_ROUNDED_RECT panel{
        D2D1_RECT_F{0.5f, 0.5f, size.width - 0.5f, size.height - 0.5f}, 10.f, 10.f};
    ctx->FillRoundedRectangle(panel, fill.Get());
    ctx->DrawRoundedRectangle(panel, line.Get());

    // header: title left, hairline separator below
    auto fmt_title =
        make_format(p->tree->dwrite(), 20.f, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_TEXT_ALIGNMENT_LEADING, true);
    if (fmt_title && text_brush) {
        D2D1_RECT_F rc{BOX_PAD_X, 0.f, size.width - BOX_PAD_X, BOX_HEADER_H};
        ctx->DrawText(box.title.c_str(), (UINT32)box.title.size(), fmt_title.Get(), rc,
                      text_brush.Get(), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                      DWRITE_MEASURING_MODE_NATURAL);
    }
    ctx->FillRectangle(D2D1_RECT_F{BOX_PAD_X, BOX_HEADER_H - 6.f,
                                   size.width - BOX_PAD_X, BOX_HEADER_H - 5.f},
                       line.Get());

    // item grid — row-major; MUST match organizer.rs hit-test math
    const float inner_w = size.width - 2.f * BOX_PAD_X;
    const float inner_h = size.height - BOX_HEADER_H - BOX_PAD_Y;
    int cols = std::max(1, int((inner_w + CELL_GAP_X) / (CELL_W + CELL_GAP_X)));
    int rows = std::max(1, int((inner_h + CELL_GAP_Y) / (CELL_H + CELL_GAP_Y)));

    ComPtr<ID2D1SolidColorBrush> hover_brush;
    ctx->CreateSolidColorBrush(D2D1_COLOR_F{1.f, 1.f, 1.f, 0.14f}, hover_brush.GetAddressOf());
    auto fmt_name = make_format(p->tree->dwrite(), NAME_PX, DWRITE_FONT_WEIGHT_NORMAL,
                                DWRITE_TEXT_ALIGNMENT_CENTER, true);

    int shown = std::min<size_t>(box.paths.size(), size_t(cols) * size_t(rows));
    for (int i = 0; i < shown; ++i) {
        int row = i / cols;
        int col = i % cols;
        float cx = BOX_PAD_X + col * (CELL_W + CELL_GAP_X);
        float cy = BOX_HEADER_H + row * (CELL_H + CELL_GAP_Y);
        if (p->hover_item == i && hover_brush) {
            ctx->FillRoundedRectangle(
                D2D1_ROUNDED_RECT{D2D1_RECT_F{cx, cy, cx + CELL_W, cy + CELL_H}, 6.f, 6.f},
                hover_brush.Get());
        }
        const DCompTree::IconEntry* icon = p->tree->icon_for(box.paths[i]);
        if (icon && icon->bitmap) {
            D2D1_RECT_F dst{cx + (CELL_W - ICON_PX) / 2.f, cy + 8.f,
                            cx + (CELL_W + ICON_PX) / 2.f, cy + 8.f + ICON_PX};
            ctx->DrawBitmap(icon->bitmap.Get(), dst, 1.f, D2D1_INTERPOLATION_MODE_LINEAR);
        }
        if (icon && fmt_name) {
            D2D1_RECT_F rc{cx, cy + 8.f + ICON_PX + 2.f, cx + CELL_W, cy + CELL_H};
            ctx->DrawText(icon->name.c_str(), (UINT32)icon->name.size(), fmt_name.Get(), rc,
                          dim.Get(), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                          DWRITE_MEASURING_MODE_NATURAL);
        }
    }
}

} // namespace

void DCompTree::set_boxes(const std::vector<BoxRender>& boxes, int hover_box, int hover_item) {
    if (!dcomp_ || !d2d_ctx_) return;
    hover_box_ = hover_box;
    hover_item_ = hover_item;

    bool structure_changed = box_layers_.size() != boxes.size();
    box_layers_.resize(boxes.size());
    for (size_t i = 0; i < boxes.size(); ++i) {
        const BoxRender& box = boxes[i];
        TextLayer& layer = box_layers_[i];
        int w = std::max(60, int(box.w));
        int h = std::max(60, int(box.h));
        bool was_valid = layer.valid();
        if (!ensure_text_layer(layer, w, h)) continue;
        if (!was_valid) structure_changed = true;
        layer.visual->SetOffsetX(box.x);
        layer.visual->SetOffsetY(box.y);
        BoxPaintCtx p{this, &box, i == hover_box_ ? hover_item_ : -1};
        paint_text_layer(layer, draw_box_panel, &p);
    }
    // Rebuilding the visual tree on every box repaint makes the text widgets
    // (proctop) blink; only relayout when layers were actually added/removed.
    if (structure_changed) layout_visuals();
    commit();
}

void DCompTree::clear_boxes() {
    if (box_layers_.empty()) return;
    box_layers_.clear();
    layout_visuals();
    commit();
}

void DCompTree::commit() {
    if (dcomp_) dcomp_->Commit();
}

void DCompTree::resize(int width, int height) {
    if (width == width_ && height == height_) return;
    width_ = width;
    height_ = height;
    if (swapchain_) {
        back_buffer_.Reset();
        swapchain_->ResizeBuffers(0, width_, height_, DXGI_FORMAT_UNKNOWN, 0);
        // ResizeBuffers reallocates the back buffer at the new size; keep the
        // tracked creation size in sync or ensure_video_swapchain() sees a
        // stale value and tears down a perfectly good swapchain on the next
        // pause/resume (a black frame on every unlock across multi-monitor).
        swapchain_width_ = width_;
        swapchain_height_ = height_;
        // Re-assert the swapchain as the video visual's content after a resize.
        // The visual was first bound while the window was still 100x100; on
        // some DWM builds the composition extent cached at SetContent time does
        // not follow ResizeBuffers, so the frame is composited at the old size
        // and appears shifted / only covering part of the virtual desktop.
        // Rebinding to the same (now full-size) swapchain refreshes that extent.
        if (video_visual_) video_visual_->SetContent(swapchain_.Get());
    }
    if (dcomp_ && media_visual_) {
        media_surface_.Reset();
        dcomp_->CreateSurface(width_, height_, DXGI_FORMAT_B8G8R8A8_UNORM,
                              DXGI_ALPHA_MODE_PREMULTIPLIED, media_surface_.GetAddressOf());
        media_visual_->SetContent(media_surface_.Get());
    }
    clock_.reset();
    lyric_.reset();
    lyric_next_.reset();
    for (auto& slot : text_slots_) slot.reset();
    box_layers_.clear();
    layout_visuals();
    commit();
}

void DCompTree::shutdown() {
    if (target_) target_->SetRoot(nullptr);
    commit();
    clock_.reset();
    lyric_.reset();
    lyric_next_.reset();
    for (auto& slot : text_slots_) slot.reset();
    box_layers_.clear();
    icon_cache_.clear();
    media_visual_.Reset();
    media_surface_.Reset();
    video_visual_.Reset();
    swapchain_.Reset();
    back_buffer_.Reset();
    root_.Reset();
    target_.Reset();
    dcomp_.Reset();
    d2d_ctx_.Reset();
    d2d_device_.Reset();
    dwrite_.Reset();
    dxgi_factory_.Reset();
    dxgi_device_.Reset();
    context_.Reset();
    device_.Reset();
}
