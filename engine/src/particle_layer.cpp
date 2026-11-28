#include "particle_layer.h"
#include "log.h"
#include <cmath>

// Deterministic hash (FNV-1a style, normalised) so a particle's seed never
// depends on the order in which slots happened to be created.
float ParticleLayer::hash(int index) {
    uint32_t h = 2166136261u ^ static_cast<uint32_t>(index * 7919 + 17);
    h ^= h >> 13;
    h *= 1274126177u;
    h ^= h >> 16;
    return float(h & 0xFFFFFF) / float(0x1000000);
}

bool ParticleLayer::ensure(ID2D1DeviceContext* ctx, Kind kind) {
    if (!ctx) return false;
    kind_ = kind;
    ready_ = false;

    if (kind == Rain) {
        // One cool-white streak brush: drops vary in length and speed rather
        // than tone, which reads as weather instead of a field of greys.
        if (FAILED(ctx->CreateSolidColorBrush(
                D2D1_COLOR_F{0.82f, 0.89f, 1.0f, 0.35f},
                rain_streak_.GetAddressOf()))) {
            return false;
        }
        ready_ = true;
        return true;
    }

    if (kind == Snow) {
        // A crisp flake and a soft one, so size and alpha stay independent.
        if (FAILED(ctx->CreateSolidColorBrush(
                D2D1_COLOR_F{1.0f, 1.0f, 1.0f, 0.95f},
                snow_flake_.GetAddressOf()))) {
            return false;
        }
        if (FAILED(ctx->CreateSolidColorBrush(
                D2D1_COLOR_F{1.0f, 1.0f, 1.0f, 0.45f},
                snow_flake_soft_.GetAddressOf()))) {
            return false;
        }
        ready_ = true;
        return true;
    }

    if (kind == Dust) {
        // One radial gradient, re-centred per mote: white core fading to fully
        // transparent at the edge, which is what makes a mote look out of focus.
        const D2D1_GRADIENT_STOP stops[2] = {
            {0.0f, D2D1_COLOR_F{1.0f, 0.97f, 0.90f, 0.55f}},
            {1.0f, D2D1_COLOR_F{1.0f, 0.97f, 0.90f, 0.0f}},
        };
        wrl::ComPtr<ID2D1GradientStopCollection> collection;
        if (FAILED(ctx->CreateGradientStopCollection(
                stops, 2, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP,
                collection.GetAddressOf()))) {
            return false;
        }
        const D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES props{
            D2D1_POINT_2F{0.f, 0.f}, D2D1_POINT_2F{0.f, 0.f}, 1.f, 1.f};
        if (FAILED(ctx->CreateRadialGradientBrush(
                props, collection.Get(), dust_glow_.GetAddressOf()))) {
            return false;
        }
        ready_ = true;
        return true;
    }

    return false;
}

void ParticleLayer::paint(ID2D1DeviceContext* ctx, D2D1_SIZE_F size, ULONGLONG now_ms,
                          float speed, Kind kind) {
    if (!ready(kind)) return;
    float now_s = float(now_ms) / 1000.f;
    switch (kind) {
        case Rain: paint_rain(ctx, size, now_s, speed); break;
        case Snow: paint_snow(ctx, size, now_s, speed); break;
        case Dust: paint_dust(ctx, size, now_s, speed); break;
        default: break;
    }
}

// Rain: ~110 streaks falling at slightly different speeds, with a small slant
// so they read as weather rather than scanlines.
void ParticleLayer::paint_rain(ID2D1DeviceContext* ctx, D2D1_SIZE_F size,
                               float now_s, float speed) {
    if (!rain_streak_) return;
    const int count = 110;
    const float fall = (size.height * 0.9f) / 6.0f;  // full screen in ~6 s
    const float slant = 0.18f;
    for (int i = 0; i < count; ++i) {
        float x = hash(i * 2 + 1) * (size.width + 80.f) - 40.f;
        float offset = hash(i * 2 + 2);
        float len = 12.f + 20.f * hash(i * 3 + 5);
        float velocity = fall * (0.7f + 0.6f * hash(i * 5 + 9));
        float span = size.height + len * 2.f;
        float y = std::fmod(offset * span + now_s * velocity * speed, span) - len;
        float dx = len * slant;
        ctx->DrawLine(D2D1_POINT_2F{x, y}, D2D1_POINT_2F{x + dx, y + len},
                      rain_streak_.Get(), 1.2f);
    }
}

// Snow: fewer, larger flakes with a sideways sway driven by their own phase.
void ParticleLayer::paint_snow(ID2D1DeviceContext* ctx, D2D1_SIZE_F size,
                               float now_s, float speed) {
    const int count = 70;
    const float fall = (size.height * 0.9f) / 22.0f;  // gentle: full screen in ~22 s
    for (int i = 0; i < count; ++i) {
        float base_x = hash(i * 2 + 1) * (size.width + 40.f) - 20.f;
        float offset = hash(i * 2 + 2);
        float radius = 1.2f + 2.8f * hash(i * 3 + 5);
        float velocity = fall * (0.6f + 0.8f * hash(i * 5 + 9));
        float sway = size.width * 0.02f * (0.5f + hash(i * 7 + 11));
        float span = size.height + radius * 4.f;
        float y = std::fmod(offset * span + now_s * velocity * speed, span) - radius * 2.f;
        float x = base_x + sway * std::sin((y / size.height) * 6.2831853f +
                                           hash(i * 11 + 13) * 6.2831853f);
        D2D1_ELLIPSE ellipse{D2D1_POINT_2F{x, y}, radius, radius};
        ctx->FillEllipse(ellipse, (i % 3 == 0) ? snow_flake_soft_.Get()
                                               : snow_flake_.Get());
    }
}

// Dust: slow, huge, soft motes rising diagonally — the "light through a window"
// effect from photo wallpapers.
void ParticleLayer::paint_dust(ID2D1DeviceContext* ctx, D2D1_SIZE_F size,
                               float now_s, float speed) {
    if (!dust_glow_) return;
    const int count = 26;
    const float rise = (size.height * 0.8f) / 30.0f;  // very slow upward drift
    for (int i = 0; i < count; ++i) {
        float base_x = hash(i * 2 + 1) * size.width;
        float offset = hash(i * 2 + 2);
        float radius = std::min(size.width, size.height) *
                       (0.05f + 0.16f * hash(i * 3 + 5));
        float velocity = rise * (0.5f + 1.0f * hash(i * 5 + 9));
        float span = size.height + radius * 4.f;
        float y = std::fmod(offset * span + now_s * velocity * speed, span) - radius * 2.f;
        float x = base_x + size.width * 0.05f *
                               std::sin((y / size.height) * 6.2831853f +
                                        hash(i * 7 + 11) * 6.2831853f);
        dust_glow_->SetRadiusX(radius);
        dust_glow_->SetRadiusY(radius);
        dust_glow_->SetCenter(D2D1_POINT_2F{x, y});
        D2D1_ELLIPSE ellipse{D2D1_POINT_2F{x, y}, radius, radius};
        ctx->FillEllipse(ellipse, dust_glow_.Get());
    }
}
