#pragma once
#include <windows.h>
#include <wrl/client.h>
#include <d2d1_1.h>
#include <d2d1_1helper.h>
#include <wincodec.h>
#include <vector>
#include <string>

namespace wrl = Microsoft::WRL;

// WIC still-image and GIF player. Frames are decoded to D2D bitmaps (BGRA
// premultiplied) and blitted into the media DComp surface by the render loop.
// Memory guard: at most 96 frames are pre-decoded (report §8.4 caps total
// texture memory; anything larger degrades to the first frame).
class ImagePlayer {
public:
    bool open(ID2D1DeviceContext* ctx, const std::wstring& path);
    void close();

    bool valid() const { return !frames_.empty(); }
    bool is_gif() const { return frames_.size() > 1; }

    // Returns the bitmap that should be on screen right now.
    ID2D1Bitmap* current_frame();
    // Letterboxed destination rect inside a (win_w, win_h) surface.
    D2D1_RECT_F fit_rect(float win_w, float win_h) const;
    // Cover destination rect: fills (win_w, win_h) while preserving aspect
    // ratio, cropping the overflow (centred).
    //
    // This is deliberately fixed: no zoom, no pan, no drift. Motion on screen
    // comes only from the overlay effects painted on top (clouds / rain /
    // snow / dust); the artwork itself never moves. The old zoom/pan parameters
    // were removed rather than left at their neutral values so that "move the
    // background" cannot come back by editing one call site.
    D2D1_RECT_F cover_rect(float win_w, float win_h) const;

private:
    struct Frame {
        wrl::ComPtr<ID2D1Bitmap1> bitmap;
        int delay_ms = 100;
    };
    std::vector<Frame> frames_;
    ULONGLONG started_ = 0;
    int total_cycle_ms_ = 0;
    float img_w_ = 0;
    float img_h_ = 0;
};
