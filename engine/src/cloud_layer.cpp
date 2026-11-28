#include "cloud_layer.h"
#include "log.h"
#include <cmath>
#include <vector>

namespace {

inline float lerpf(float a, float b, float t) { return a + (b - a) * t; }

inline float smoothstepf(float e0, float e1, float x) {
    float t = (x - e0) / (e1 - e0);
    if (t < 0.f) t = 0.f;
    if (t > 1.f) t = 1.f;
    return t * t * (3.f - 2.f * t);
}

// Integer hash -> [0,1). Deterministic: the sky must look the same after an
// engine restart, otherwise the wallpaper "changes" on every boot.
inline float lattice_hash(int x, int y, uint32_t seed) {
    uint32_t h = seed;
    h ^= uint32_t(x) * 0x9E3779B9u;
    h ^= uint32_t(y) * 0x85EBCA6Bu;
    h ^= h >> 15; h *= 0x2C1B3C6Du;
    h ^= h >> 12; h *= 0x297A2D39u;
    h ^= h >> 15;
    return float(h & 0x00FFFFFFu) / float(0x00FFFFFFu);
}

// Periodic value noise. The lattice wraps at `freq`, so the result repeats
// with period 1 in (u, v) — that periodicity is what makes the tile seamless.
float value_noise(float u, float v, int freq, uint32_t seed) {
    float fx = u * float(freq);
    float fy = v * float(freq);
    float fx0 = std::floor(fx);
    float fy0 = std::floor(fy);
    int ix = int(fx0);
    int iy = int(fy0);
    float tx = fx - fx0;
    float ty = fy - fy0;
    tx = tx * tx * (3.f - 2.f * tx);
    ty = ty * ty * (3.f - 2.f * ty);
    int wx0 = ((ix % freq) + freq) % freq;
    int wy0 = ((iy % freq) + freq) % freq;
    int wx1 = (wx0 + 1) % freq;
    int wy1 = (wy0 + 1) % freq;
    float v00 = lattice_hash(wx0, wy0, seed);
    float v10 = lattice_hash(wx1, wy0, seed);
    float v01 = lattice_hash(wx0, wy1, seed);
    float v11 = lattice_hash(wx1, wy1, seed);
    return lerpf(lerpf(v00, v10, tx), lerpf(v01, v11, tx), ty);
}

// Fractal sum of the periodic noise. Every octave uses a lattice that
// divides the tile, so the sum stays periodic.
float fbm(float u, float v, int base_freq, int octaves, uint32_t seed) {
    float sum = 0.f;
    float amp = 0.5f;
    float norm = 0.f;
    int freq = base_freq;
    for (int o = 0; o < octaves; ++o) {
        sum += amp * value_noise(u, v, freq, seed + uint32_t(o) * 7919u);
        norm += amp;
        amp *= 0.5f;
        freq *= 2;
    }
    return sum / norm;
}

}  // namespace

void CloudLayer::build_tile(uint8_t* out, uint32_t seed) {
    const int size = kTile;
    for (int y = 0; y < size; ++y) {
        const float v = float(y) / float(size);
        for (int x = 0; x < size; ++x) {
            const float u = float(x) / float(size);
            // Two bands: soft cumulus blobs plus a finer wisp layer that
            // breaks the blob edges up.
            const float body = fbm(u, v, 4, 5, seed);
            const float wisp = fbm(u, v, 8, 3, seed ^ 0x5BF03635u);
            float a = smoothstepf(0.50f, 0.88f, body) * 0.82f +
                      smoothstepf(0.62f, 0.95f, wisp) * 0.30f;
            if (a > 1.f) a = 1.f;
            if (a < 0.f) a = 0.f;
            const uint8_t alpha = uint8_t(a * 255.f + 0.5f);
            uint8_t* px = out + (size_t(y) * size_t(size) + size_t(x)) * 4;
            // Premultiplied BGRA; a faintly cool white reads as sky haze
            // instead of a milky white veil over the photo.
            px[0] = uint8_t(alpha);          // B
            px[1] = uint8_t(alpha);          // G
            px[2] = uint8_t(uint8_t(alpha * 0.97f));  // R
            px[3] = alpha;                   // A
        }
    }
}

bool CloudLayer::ensure(ID2D1DeviceContext* ctx) {
    if (brush_) return true;
    if (!ctx) return false;

    std::vector<uint8_t> pixels(size_t(kTile) * size_t(kTile) * 4, 0);
    build_tile(pixels.data(), 0x5EED1234u);

    D2D1_BITMAP_PROPERTIES props{};
    // B8G8R8A8_UNORM is B,G,R,A in memory on little-endian - matches the byte
    // order build_tile() writes.
    props.pixelFormat.format = DXGI_FORMAT_B8G8R8A8_UNORM;
    props.pixelFormat.alphaMode = D2D1_ALPHA_MODE_PREMULTIPLIED;
    // Match the context DPI so one tile pixel is one device pixel (the
    // context runs at the default 96 DPI — the engine paints in pixels).
    FLOAT dpi_x = 96.f;
    FLOAT dpi_y = 96.f;
    ctx->GetDpi(&dpi_x, &dpi_y);
    props.dpiX = dpi_x;
    props.dpiY = dpi_y;

    wrl::ComPtr<ID2D1Bitmap> tile;
    const D2D1_SIZE_U tile_size{uint32_t(kTile), uint32_t(kTile)};
    HRESULT hr = ctx->CreateBitmap(tile_size, pixels.data(), UINT32(kTile * 4), &props,
                                   tile.GetAddressOf());
    if (FAILED(hr) || !tile) {
        NV_LOG_ERR(L"cloud tile bitmap failed hr=0x%08lx", hr);
        return false;
    }

    wrl::ComPtr<ID2D1BitmapBrush> brush;
    D2D1_BITMAP_BRUSH_PROPERTIES brush_props{};
    // WRAP makes the tile repeat forever, so the drift never runs out of
    // texture and never needs a second surface.
    brush_props.extendModeX = D2D1_EXTEND_MODE_WRAP;
    brush_props.extendModeY = D2D1_EXTEND_MODE_WRAP;
    brush_props.interpolationMode = D2D1_BITMAP_INTERPOLATION_MODE_LINEAR;
    hr = ctx->CreateBitmapBrush(tile.Get(), brush_props, brush.GetAddressOf());
    if (FAILED(hr) || !brush) {
        NV_LOG_ERR(L"cloud brush failed hr=0x%08lx", hr);
        return false;
    }
    brush->SetExtendModeX(D2D1_EXTEND_MODE_WRAP);
    brush->SetExtendModeY(D2D1_EXTEND_MODE_WRAP);
    brush->SetInterpolationMode(D2D1_BITMAP_INTERPOLATION_MODE_LINEAR);

    tile_ = tile;
    brush_ = brush;
    NV_LOG_INFO(L"cloud layer ready (tile %dx%d)", kTile, kTile);
    return true;
}

void CloudLayer::paint(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, ULONGLONG now_ms,
                       float speed) {
    if (!brush_ || !ctx) return;
    if (speed <= 0.f) speed = 1.f;

    // Two layers at different scales and speeds: the parallax breaks up the
    // tile repeat and reads as depth.
    struct Layer {
        float scale;       // on-screen size of the tile
        float px_per_s;    // drift speed
        float opacity;
        double phase;
    };
    static const Layer kLayers[2] = {
        {2.0f, 5.0f, 0.30f, 0.0},
        {1.0f, 11.0f, 0.22f, 137.0},
    };

    const double t = double(now_ms) / 1000.0;
    for (const Layer& layer : kLayers) {
        const double period = double(kTile) * double(layer.scale);
        // The offset wraps on the tile period, so the loop is seamless: the
        // pattern after one period is pixel-identical to the pattern before.
        double ox = std::fmod(t * double(layer.px_per_s) * double(speed) + layer.phase, period);
        double oy = std::fmod(t * double(layer.px_per_s) * 0.28 * double(speed) +
                                  layer.phase * 0.7, period);
        if (ox < 0) ox += period;
        if (oy < 0) oy += period;

        D2D1_MATRIX_3X2_F m{};
        m._11 = layer.scale;
        m._12 = 0.f;
        m._21 = 0.f;
        m._22 = layer.scale;
        m._31 = float(ox);
        m._32 = float(oy);
        brush_->SetTransform(m);
        brush_->SetOpacity(layer.opacity);
        ctx->FillRectangle(D2D1_RECT_F{0.f, 0.f, size.width, size.height}, brush_.Get());
    }
}
