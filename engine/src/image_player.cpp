#include "image_player.h"
#include "log.h"

bool ImagePlayer::open(ID2D1DeviceContext* ctx, const std::wstring& path) {
    close();
    if (!ctx) return false;

    wrl::ComPtr<IWICImagingFactory2> factory;
    if (FAILED(CoCreateInstance(CLSID_WICImagingFactory2, nullptr, CLSCTX_INPROC_SERVER,
                                IID_PPV_ARGS(factory.GetAddressOf())))) {
        NV_LOG_ERR(L"WIC factory failed");
        return false;
    }
    wrl::ComPtr<IWICBitmapDecoder> decoder;
    HRESULT hr = factory->CreateDecoderFromFilename(path.c_str(), nullptr, GENERIC_READ,
                                                    WICDecodeMetadataCacheOnDemand,
                                                    decoder.GetAddressOf());
    if (FAILED(hr)) {
        NV_LOG_ERR(L"CreateDecoderFromFilename(%s) hr=0x%08lx", path.c_str(), hr);
        return false;
    }

    const UINT kMaxFrames = 96;
    for (UINT i = 0; i < kMaxFrames; ++i) {
        wrl::ComPtr<IWICBitmapFrameDecode> frame;
        if (FAILED(decoder->GetFrame(i, frame.GetAddressOf()))) break;

        int delay_ms = 100;
        wrl::ComPtr<IWICMetadataQueryReader> meta;
        if (SUCCEEDED(frame->GetMetadataQueryReader(meta.GetAddressOf()))) {
            PROPVARIANT v{};
            if (SUCCEEDED(meta->GetMetadataByName(L"/grctlext/delay", &v))) {
                if (v.vt == VT_UI2) delay_ms = static_cast<int>(v.uiVal) * 10;  // centiseconds
                PropVariantClear(&v);
            }
        }
        if (delay_ms <= 0) delay_ms = 100;

        wrl::ComPtr<IWICFormatConverter> conv;
        if (FAILED(factory->CreateFormatConverter(conv.GetAddressOf()))) break;
        if (FAILED(conv->Initialize(frame.Get(), GUID_WICPixelFormat32bppPBGRA,
                                    WICBitmapDitherTypeNone, nullptr, 0.f,
                                    WICBitmapPaletteTypeCustom))) break;

        D2D1_BITMAP_PROPERTIES1 props{};
        props.pixelFormat = D2D1_PIXEL_FORMAT{DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED};
        Frame f;
        f.delay_ms = delay_ms;
        if (FAILED(ctx->CreateBitmapFromWicBitmap(conv.Get(), &props, f.bitmap.GetAddressOf())))
            break;
        if (frames_.empty()) {
            D2D1_SIZE_F sz = f.bitmap->GetSize();
            img_w_ = sz.width;
            img_h_ = sz.height;
        }
        total_cycle_ms_ += delay_ms;
        frames_.push_back(std::move(f));
    }

    if (frames_.empty()) {
        NV_LOG_ERR(L"no decodable frames in %s", path.c_str());
        return false;
    }
    started_ = GetTickCount64();
    NV_LOG_INFO(L"image opened: %s frames=%u gif=%d %ux%0.f", path.c_str(),
                (unsigned)frames_.size(), is_gif() ? 1 : 0, img_w_, img_h_);
    return true;
}

void ImagePlayer::close() {
    frames_.clear();
    total_cycle_ms_ = 0;
}

ID2D1Bitmap* ImagePlayer::current_frame() {
    if (frames_.empty()) return nullptr;
    if (frames_.size() == 1) return frames_[0].bitmap.Get();
    ULONGLONG elapsed = (GetTickCount64() - started_) % total_cycle_ms_;
    int acc = 0;
    for (auto& f : frames_) {
        acc += f.delay_ms;
        if (elapsed < static_cast<ULONGLONG>(acc)) return f.bitmap.Get();
    }
    return frames_.back().bitmap.Get();
}

D2D1_RECT_F ImagePlayer::fit_rect(float win_w, float win_h) const {
    if (img_w_ <= 0 || img_h_ <= 0 || win_w <= 0 || win_h <= 0) return D2D1_RECT_F{0, 0, win_w, win_h};
    float scale = std::min(win_w / img_w_, win_h / img_h_);
    float w = img_w_ * scale;
    float h = img_h_ * scale;
    float x = (win_w - w) / 2.f;
    float y = (win_h - h) / 2.f;
    return D2D1_RECT_F{x, y, x + w, y + h};
}

// Fixed centred cover: the image fills the rect and the overflow is cropped
// symmetrically. There is deliberately no zoom/pan here — see the header.
D2D1_RECT_F ImagePlayer::cover_rect(float win_w, float win_h) const {
    if (img_w_ <= 0 || img_h_ <= 0 || win_w <= 0 || win_h <= 0) {
        return D2D1_RECT_F{0, 0, win_w, win_h};
    }
    float scale = std::max(win_w / img_w_, win_h / img_h_);
    float w = img_w_ * scale;
    float h = img_h_ * scale;
    float x = -(w - win_w) / 2.f;
    float y = -(h - win_h) / 2.f;
    return D2D1_RECT_F{x, y, x + w, y + h};
}
