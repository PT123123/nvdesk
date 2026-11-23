// Radial darkening towards the display corners.
vec4 aura_effect_vignette(vec4 src, vec2 uv, float opacity, float strength) {
    vec2 offset = uv - vec2(0.5);
    float falloff = clamp(
        1.0 - dot(offset, offset) * mix(0.8, 3.2, clamp(strength, 0.0, 1.0)),
        0.0,
        1.0
    );
    float shade = mix(1.0, falloff, clamp(opacity, 0.0, 1.0));
    return vec4(src.rgb * shade, src.a);
}
