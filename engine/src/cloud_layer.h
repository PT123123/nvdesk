#pragma once
#include <windows.h>
#include <wrl/client.h>
#include <d2d1_1.h>
#include <cstdint>

namespace wrl = Microsoft::WRL;

// Programmatic cloud overlay for the still-image wallpaper.
//
// The picture itself is completely static (one cover crop per monitor, drawn
// once per wallpaper change). The "alive" motion comes from this layer: a
// seamlessly tileable cloud texture, generated from periodic value noise and
// repeated over the frame with a wrapped bitmap brush that drifts.
//
// Deliberately dependency-free: no video decoder, no shader runtime, no XML,
// no new DLL (d2d1.dll only). The whole effect is one 512x512 BGRA texture
// (1 MB) plus one fill per repaint.
//
// The tile is periodic in x and y by construction — the noise lattice wraps
// at the tile edge — so the repeat is invisible and the drift can loop
// forever without a seam.
class CloudLayer {
public:
    // Builds the tile and the brush (once). Returns false when the D2D
    // device cannot allocate the bitmap; the wallpaper then simply renders
    // without clouds.
    bool ensure(ID2D1DeviceContext* ctx);

    // Paints the cloud overlay across `size`. `now_ms` is the wall clock, so
    // the drift is continuous across repaints and independent of the frame
    // cadence; `speed` scales it (1.0 = reference speed).
    void paint(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, ULONGLONG now_ms, float speed);

    bool ready() const { return brush_ != nullptr; }

    // Tile edge in pixels. Also the wrap period of the drift.
    static constexpr int kTile = 512;

    // Fills `out` (kTile * kTile * 4 bytes, BGRA8 premultiplied) with one
    // seamless cloud tile. Exposed for the unit test that checks the tile
    // really is periodic.
    static void build_tile(uint8_t* out, uint32_t seed);

private:
    wrl::ComPtr<ID2D1Bitmap> tile_;
    wrl::ComPtr<ID2D1BitmapBrush> brush_;
};
