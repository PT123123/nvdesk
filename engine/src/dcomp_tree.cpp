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

ComPtr<IDWriteTextFormat> make_format(IDWriteFactory* dw, float px, DWRITE_FONT_WEIGHT weight,
                                      DWRITE_TEXT_ALIGNMENT halign = DWRITE_TEXT_ALIGNMENT_CENTER,
                                      bool ellipsis = false) {
    ComPtr<IDWriteTextFormat> fmt;
    if (!dw) return fmt;
    dw->CreateTextFormat(L"Segoe UI", nullptr, weight, DWRITE_FONT_STYLE_NORMAL,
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
    if (swapchain_) return true;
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
    commit();
    return true;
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
    if (FAILED(layer.surface->BeginDraw(&update, IID_PPV_ARGS(tex.GetAddressOf()), &offset)))
        return false;
    ComPtr<IDXGISurface> surf;
    if (FAILED(tex.As(&surf))) { layer.surface->EndDraw(); return false; }

    // nullptr properties: same zero-DPI pitfall as the media surface.
    ComPtr<ID2D1Bitmap1> bmp;
    if (FAILED(d2d_ctx_->CreateBitmapFromDxgiSurface(surf.Get(), nullptr, bmp.GetAddressOf()))) {
        layer.surface->EndDraw();
        return false;
    }
    d2d_ctx_->SetTarget(bmp.Get());
    d2d_ctx_->BeginDraw();
    d2d_ctx_->Clear(D2D1_COLOR_F{0, 0, 0, 0});
    painter(d2d_ctx_.Get(), D2D1_SIZE_F{float(layer.width), float(layer.height)}, user);
    d2d_ctx_->EndDraw();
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
};

static void text_painter(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, void* user) {
    auto* p = static_cast<TextPaintCtx*>(user);
    if (!p->dwrite) return;
    float px = p->font_px * float(p->scale);
    auto fmt = make_format(p->dwrite, px, p->weight);
    if (!fmt) return;
    D2D1_RECT_F rect{0, 0, size.width, size.height};
    draw_halo_text(ctx, fmt.Get(), rect, p->text, p->alpha,
                   D2D1_COLOR_F{1.f, 1.f, 1.f, 1.f});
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
    clock_.visual->SetOffsetX(ax + ox);
    clock_.visual->SetOffsetY(ay + oy);
    TextPaintCtx p{dwrite_.Get(), text, 0.85f, scale, 64.f, DWRITE_FONT_WEIGHT_SEMI_LIGHT};
    paint_text_layer(clock_, text_painter, &p);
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
    lyric_.visual->SetOffsetX(ax + ox);
    lyric_.visual->SetOffsetY(ay + oy);
    TextPaintCtx p{dwrite_.Get(), text, alpha, scale, 46.f, DWRITE_FONT_WEIGHT_NORMAL};
    paint_text_layer(lyric_, text_painter, &p);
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
    TextPaintCtx p{dwrite_.Get(), text, 0.4f, scale * 0.6, 46.f, DWRITE_FONT_WEIGHT_NORMAL};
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
    int w = std::min(760, aw);
    int h = 340;
    if (!ensure_text_layer(layer, w, h)) return;
    float ox = 0, oy = 0;
    align_rect(align, w, h, aw, ah, 28, &ox, &oy);
    layer.visual->SetOffsetX(ax + ox);
    layer.visual->SetOffsetY(ay + oy);
    // Slightly smaller and dimmer than the clock; explicit \n in the feed
    // breaks lines (DirectWrite honors LF even with NO_WRAP).
    TextPaintCtx p{dwrite_.Get(), text, 0.8f, scale, 34.f, DWRITE_FONT_WEIGHT_NORMAL};
    paint_text_layer(layer, text_painter, &p);
}

void DCompTree::clear_text_widget(int slot_idx) {
    if (slot_idx < 0 || slot_idx >= NVDESK_TEXT_SLOT_COUNT) return;
    TextLayer& layer = text_slots_[slot_idx];
    if (!layer.valid()) return;
    paint_text_layer(layer, [](ID2D1DeviceContext* c, D2D1_SIZE_F, void*) {
        c->Clear(D2D1_COLOR_F{0, 0, 0, 0});
    }, nullptr);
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

    box_layers_.resize(boxes.size());
    for (size_t i = 0; i < boxes.size(); ++i) {
        const BoxRender& box = boxes[i];
        TextLayer& layer = box_layers_[i];
        int w = std::max(60, int(box.w));
        int h = std::max(60, int(box.h));
        if (!ensure_text_layer(layer, w, h)) continue;
        layer.visual->SetOffsetX(box.x);
        layer.visual->SetOffsetY(box.y);
        BoxPaintCtx p{this, &box, i == hover_box_ ? hover_item_ : -1};
        paint_text_layer(layer, draw_box_panel, &p);
    }
    layout_visuals();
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
