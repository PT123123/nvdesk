#include "media_player.h"
#include "log.h"

bool MediaPlayer::init(IUnknown* dxgi_manager, IMFMediaEngineNotify* notify) {
    if (engine_) return true;
    HRESULT hr = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    if (FAILED(hr)) {
        NV_LOG_ERR(L"MFStartup failed hr=0x%08lx", hr);
        return false;
    }
    wrl::ComPtr<IMFAttributes> attrs;
    if (FAILED(MFCreateAttributes(attrs.GetAddressOf(), 4))) return false;
    attrs->SetUnknown(MF_MEDIA_ENGINE_DXGI_MANAGER, dxgi_manager);
    UINT32 out_format = DXGI_FORMAT_B8G8R8A8_UNORM;
    attrs->SetUINT32(MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, out_format);
    attrs->SetUnknown(MF_MEDIA_ENGINE_CALLBACK, notify);

    // Desktop apps create the engine through the COM class factory.
    wrl::ComPtr<IMFMediaEngineClassFactory> factory;
    hr = CoCreateInstance(CLSID_MFMediaEngineClassFactory, nullptr, CLSCTX_INPROC_SERVER,
                          IID_PPV_ARGS(factory.GetAddressOf()));
    if (FAILED(hr)) {
        NV_LOG_ERR(L"MFMediaEngineClassFactory CoCreateInstance failed hr=0x%08lx", hr);
        return false;
    }
    hr = factory->CreateInstance(0, attrs.Get(), engine_.GetAddressOf());
    if (FAILED(hr)) {
        NV_LOG_ERR(L"MFMediaEngineClassFactory::CreateInstance failed hr=0x%08lx", hr);
        return false;
    }
    engine_.As(&engine_ex_);
    NV_LOG_INFO(L"media engine created");
    return true;
}

void MediaPlayer::shutdown() {
    if (engine_) {
        engine_->Shutdown();
        engine_.Reset();
        engine_ex_.Reset();
    }
    opened_ = false;
    playing_ = false;
}

bool MediaPlayer::open(const std::wstring& path) {
    if (!engine_) return false;
    close();
    // SetSource wants a BSTR; absolute paths resolve through the source
    // resolver as local files. N版系统/缺解码器会在 OPEN 失败事件里报错。
    BSTR bstr = SysAllocString(path.c_str());
    HRESULT hr = engine_->SetSource(bstr);
    SysFreeString(bstr);
    if (FAILED(hr)) {
        last_error_ = L"SetSource failed";
        NV_LOG_ERR(L"SetSource failed hr=0x%08lx", hr);
        return false;
    }
    opened_ = true;
    return true;
}

void MediaPlayer::close() {
    if (engine_) engine_->SetSource(nullptr);
    opened_ = false;
    playing_ = false;
}

void MediaPlayer::play() {
    if (engine_) {
        engine_->Play();
        playing_ = true;
    }
}

void MediaPlayer::pause() {
    if (engine_) {
        engine_->Pause();
        playing_ = false;
    }
}

void MediaPlayer::set_loop(bool loop) {
    if (engine_) engine_->SetLoop(loop ? TRUE : FALSE);
}

void MediaPlayer::set_volume(float permille_0_1000) {
    if (engine_) engine_->SetVolume(std::max(0.f, std::min(1.f, permille_0_1000 / 1000.f)));
}

void MediaPlayer::set_muted(bool muted) {
    if (engine_) engine_->SetMuted(muted ? TRUE : FALSE);
}

bool MediaPlayer::on_stream_tick() {
    if (!engine_) return false;
    LONGLONG pts = 0;
    return engine_->OnVideoStreamTick(&pts) == S_OK;
}

bool MediaPlayer::transfer_frame(ID3D11Texture2D* dst, const RECT& dst_rect) {
    if (!engine_ex_ || !dst) return false;
    MFVideoNormalizedRect src{0.f, 0.f, 1.f, 1.f};
    MFARGB border{0, 0, 0, 0};
    RECT full = dst_rect;
    HRESULT hr = engine_ex_->TransferVideoFrame(dst, &src, &full, &border);
    return SUCCEEDED(hr);
}
