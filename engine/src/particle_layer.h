#pragma once
#include <windows.h>
#include <d2d1_1.h>
#include <wrl/client.h>
#include <cstdint>

namespace wrl = Microsoft::WRL;

// Procedural weather/dust overlays for the still wallpaper.
//
// Like cloud_layer, these paint ON TOP of the picture: the artwork itself never
// moves, zooms or pans. What moves is the effect — rain streaks falling, snow
// drifting, dust motes floating through light.
//
// Every particle position is a pure function of the wall clock and a per-index
// seed (`hash`), so no state is advanced between frames: a slot that repaints
// late shows exactly what it should have shown. Deterministic, cheap, and safe
// to run once per monitor at ~15 fps.
class ParticleLayer {
public:
    enum Kind : int {
        Rain = 2,   // falling streaks, slightly slanted
        Snow = 3,   // slow flakes with a gentle sway
        Dust = 4,   // large soft motes (bokeh) drifting through light
    };

    // Builds the brushes a kind needs. Returns false when D2D refuses, in which
    // case the caller simply renders without the effect.
    bool ensure(ID2D1DeviceContext* ctx, Kind kind);

    void paint(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, ULONGLONG now_ms,
               float speed, Kind kind);

    // True when `kind` was built successfully and can be painted.
    bool ready(Kind kind) const { return kind_ == kind && ready_; }

    /// Deterministic per-index pseudo-random value in [0, 1).
    static float hash(int index);

private:
    void paint_rain(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, float now_s, float speed);
    void paint_snow(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, float now_s, float speed);
    void paint_dust(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, float now_s, float speed);

    Kind kind_ = Rain;
    bool ready_ = false;

    /// Stroke/fill brushes, quantised so a handful of objects covers all
    /// particles instead of one brush per dot.
    wrl::ComPtr<ID2D1SolidColorBrush> rain_streak_;
    wrl::ComPtr<ID2D1SolidColorBrush> snow_flake_;
    wrl::ComPtr<ID2D1SolidColorBrush> snow_flake_soft_;

    /// Shared radial gradient for the soft dust motes (re-centred per mote).
    wrl::ComPtr<ID2D1RadialGradientBrush> dust_glow_;
};
