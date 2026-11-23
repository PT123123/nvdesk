// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// Ported from NeoWall examples/shaders/starfield_warp.glsl (MIT).
// https://github.com/1ay1/neowall
//
// Audio inputs are pinned to zero and the pointer energy drifts with time so
// the starfield keeps moving without any system probes.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;
vec4 iMouse = vec4(0.0);

float iMouseEnergy = 0.0;
float iAudioLevel = 0.0;
float iAudioTreble = 0.0;

#define LAYERS 14
#define NW_TAU 6.28318530718

float nwHash21(vec2 p) {
  vec3 p3 = fract(vec3(p.xyx) * 0.1031);
  p3 += dot(p3, p3.yzx + 33.33);
  return fract((p3.x + p3.y) * p3.z);
}

vec2 nwHash22(vec2 p) {
  vec3 p3 = fract(vec3(p.xyx) * vec3(0.1031, 0.1030, 0.0973));
  p3 += dot(p3, p3.yzx + 33.33);
  return fract((p3.xx + p3.yz) * p3.zy);
}

float nwValueNoise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  return mix(mix(nwHash21(i + vec2(0.0, 0.0)), nwHash21(i + vec2(1.0, 0.0)), u.x),
             mix(nwHash21(i + vec2(0.0, 1.0)), nwHash21(i + vec2(1.0, 1.0)), u.x), u.y);
}

float nwFbm(vec2 p, int oct) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(1.6, 1.2, -1.2, 1.6);
  for (int i = 0; i < 8; i++) {
    if (i >= oct) {
      break;
    }
    v += a * nwValueNoise(p);
    p = m * p;
    a *= 0.5;
  }
  return v;
}

vec3 nwPalette(float t, vec3 a, vec3 b, vec3 c, vec3 d) {
  return a + b * cos(NW_TAU * (c * t + d));
}

vec3 nwPalette(float t) {
  return nwPalette(t, vec3(0.5), vec3(0.5), vec3(1.0), vec3(0.0, 0.33, 0.67));
}

vec3 nwTonemap(vec3 x) {
  x *= 0.6;
  float a = 2.51;
  float b = 0.03;
  float c = 2.43;
  float d = 0.59;
  float e = 0.14;
  return clamp((x * (a * x + b)) / (x * (c * x + d) + e), 0.0, 1.0);
}

vec3 nwGamma(vec3 c) {
  return pow(clamp(c, 0.0, 1.0), vec3(0.4545));
}

float beat() {
  return 0.0;
}

float star(vec2 p, float seed) {
  vec2 g = nwHash22(vec2(seed, seed * 1.7));
  p -= g;
  float d = length(p);
  return smoothstep(0.06, 0.0, d) + smoothstep(0.25, 0.0, d) * 0.3;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;

  vec2 center = (iMouse.x > 1.0)
      ? (iMouse.xy - 0.5 * iResolution.xy) / iResolution.y
      : vec2(0.0);
  uv -= center * 0.4;

  float speed = 0.15 + iMouseEnergy * 1.2 + iAudioLevel * 0.8 + beat() * 1.5;
  float t = iTime * speed;

  vec3 col = vec3(0.0);
  float r = length(uv);
  float a = atan(uv.y, uv.x);

  for (int i = 0; i < LAYERS; i++) {
    float fi = float(i) / float(LAYERS);
    float depth = fract(fi + t * 0.3);
    vec2 sp = vec2(a * 0.6, log(r + 0.02) + depth * 3.0);
    sp *= 8.0;
    vec2 cell = floor(sp);
    float s = star(fract(sp) - 0.5, cell.x + cell.y * 31.0);
    float fade = smoothstep(0.0, 0.2, depth) * smoothstep(1.0, 0.7, depth);
    vec3 tint = nwPalette(fract(cell.x * 0.13 + 0.6));
    col += s * fade * mix(vec3(1.0), tint, 0.5) * (0.6 + iAudioTreble);
  }

  float streak = pow(r, 1.5) * speed * 0.6;
  col += streak * nwPalette(0.6 + a * 0.1) * smoothstep(0.2, 1.2, r);

  float neb = nwFbm(uv * 2.0 + t * 0.1, 4);
  col += neb * vec3(0.05, 0.04, 0.12);

  col += beat() * exp(-r * 2.5) * vec3(0.7, 0.8, 1.0);

  fragColor = vec4(nwGamma(nwTonemap(col * 1.3)), 1.0);
}

vec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {
  iResolution = max(uniforms.resolution.xy, vec2(1.0));
  iTime = uniforms.time_seconds;
  iMouse = uniforms.mouse;
  iMouseEnergy = 0.08 + 0.04 * sin(uniforms.time_seconds * 0.2);
  vec4 fragColor = vec4(0.0);
  mainImage(fragColor, fragCoord);
  return fragColor;
}
