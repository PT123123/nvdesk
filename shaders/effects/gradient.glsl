// Vertical colour grade over the composed scene. `uv.y` is 0 at the bottom
// and 1 at the top (gl_FragCoord is bottom-up), so `top_color` maps to the
// top of the display.
vec4 aura_effect_gradient(vec4 src, vec2 uv, float opacity, vec4 top_color, vec4 bottom_color) {
    vec3 gradient = mix(bottom_color.rgb, top_color.rgb, clamp(uv.y, 0.0, 1.0));
    return vec4(mix(src.rgb, gradient, clamp(opacity, 0.0, 1.0)), src.a);
}
