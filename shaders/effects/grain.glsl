float aura_effect_hash(vec2 value) {
    return fract(sin(dot(value, vec2(12.9898, 78.233))) * 43758.5453);
}

// Per-pixel film grain. The hash is driven by the frame index halved, so the
// grain re-rolls at 30 Hz instead of shimmering every frame.
vec4 aura_effect_grain(vec4 src, vec2 uv, vec2 resolution, float opacity, float amount, float frame_index) {
    vec2 pixel = floor(uv * max(resolution, vec2(1.0)));
    float tick = floor(frame_index * 0.5);
    float noise = aura_effect_hash(pixel + vec2(tick * 17.0, tick * 31.0)) - 0.5;
    return vec4(src.rgb + vec3(noise * 2.0 * amount * clamp(opacity, 0.0, 1.0)), src.a);
}
