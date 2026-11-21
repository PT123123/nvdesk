#pragma once
#include <windows.h>
#include <d3d11.h>
#include <dxgi.h>
#include <mfapi.h>
#include <mfmediaengine.h>
#include <wrl/client.h>
#include <string>

namespace wrl = Microsoft::WRL;

// Media Foundation `IMFMediaEngine` in frame-server mode:
// we own the D3D11 device (via MFCreateDXGIDeviceManager), pump frames with
// OnVideoStreamTick + TransferVideoFrame straight into the DComp swapchain
// back buffer — no extra color-conversion pass, no custom MediaSink.
class MediaPlayer {
public:
    // dxgi_manager: IMFDXGIDeviceManager owned by the caller (shared device).
    bool init(IUnknown* dxgi_manager, IMFMediaEngineNotify* notify);
    void shutdown();

    bool open(const std::wstring& path);  // false if the format/decoder is unavailable
    void close();
    void play();
    void pause();
    void set_loop(bool loop);
    void set_volume(float permille_0_1000);
    void set_muted(bool muted);

    // Returns true when a fresh frame is waiting; then call transfer_frame().
    bool on_stream_tick();
    bool transfer_frame(ID3D11Texture2D* dst, const RECT& dst_rect);
    bool ready() const { return engine_ != nullptr && opened_; }
    bool playing() const { return playing_; }

    std::wstring last_error() const { return last_error_; }

private:
    wrl::ComPtr<IMFMediaEngine> engine_;
    wrl::ComPtr<IMFMediaEngineEx> engine_ex_;
    bool opened_ = false;
    bool playing_ = false;
    std::wstring last_error_;
};
