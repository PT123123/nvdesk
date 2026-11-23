// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: Pablo Roman Andrioli
// Star Nest by Pablo Roman Andrioli, MIT.
// Ported from NeoWall examples/shaders/star_next.glsl (MIT).
// https://github.com/1ay1/neowall
//
// Heavy volumetric shader: 20 volume steps x 17 iterations per pixel. Lower
// the renderer resolution (30-50%) on large displays.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;
vec4 iMouse = vec4(0.0);

#define iterations 17
#define formuparam 0.53

#define volsteps 20
#define stepsize 0.1

#define zoom 0.800
#define tile 0.850
#define speed 0.010

#define brightness 0.0015
#define darkmatter 0.300
#define distfading 0.730
#define saturation 0.850

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = fragCoord.xy / iResolution.xy - 0.5;
  uv.y *= iResolution.y / iResolution.x;
  vec3 dir = vec3(uv * zoom, 1.0);
  float time = iTime * speed + 0.25;

  float a1 = 0.5 + iMouse.x / iResolution.x * 2.0;
  float a2 = 0.8 + iMouse.y / iResolution.y * 2.0;
  mat2 rot1 = mat2(cos(a1), sin(a1), -sin(a1), cos(a1));
  mat2 rot2 = mat2(cos(a2), sin(a2), -sin(a2), cos(a2));
  dir.xz *= rot1;
  dir.xy *= rot2;
  vec3 from = vec3(1.0, 0.5, 0.5);
  from += vec3(time * 2.0, time, -2.0);
  from.xz *= rot1;
  from.xy *= rot2;

  float s = 0.1;
  float fade = 1.0;
  vec3 v = vec3(0.0);
  for (int r = 0; r < volsteps; r++) {
    vec3 p = from + s * dir * 0.5;
    p = abs(vec3(tile) - mod(p, vec3(tile * 2.0)));
    float pa = 0.0;
    float a = 0.0;
    for (int i = 0; i < iterations; i++) {
      p = abs(p) / dot(p, p) - formuparam;
      a += abs(length(p) - pa);
      pa = length(p);
    }
    float dm = max(0.0, darkmatter - a * a * 0.001);
    a *= a * a;
    if (r > 6) {
      fade *= 1.0 - dm;
    }
    v += fade;
    v += vec3(s, s * s, s * s * s * s) * a * brightness * fade;
    fade *= distfading;
    s += stepsize;
  }
  v = mix(vec3(length(v)), v, saturation);
  fragColor = vec4(v * 0.01, 1.0);
}

vec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {
  iResolution = max(uniforms.resolution.xy, vec2(1.0));
  iTime = uniforms.time_seconds;
  iMouse = uniforms.mouse;
  vec4 fragColor = vec4(0.0);
  mainImage(fragColor, fragCoord);
  return fragColor;
}
