// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// Ported from NeoWall examples/shaders/plasma_touch.glsl (MIT).
// https://github.com/1ay1/neowall
//
// Audio and pointer-energy inputs are pinned so the scene stays self-contained;
// the cursor gravity well and the plasma flow still animate.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;
vec4 iMouse = vec4(0.0);

float iMouseEnergy = 0.0;
float iAudioBass = 0.0;

#define NW_TAU 6.28318530718

float nwHash21(vec2 p) {
  vec3 p3 = fract(vec3(p.xyx) * 0.1031);
  p3 += dot(p3, p3.yzx + 33.33);
  return fract((p3.x + p3.y) * p3.z);
}

float nwValueNoise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  return mix(mix(nwHash21(i + vec2(0.0, 0.0)), nwHash21(i + vec2(1.0, 0.0)), u.x),
             mix(nwHash21(i + vec2(0.0, 1.0)), nwHash21(i + vec2(1.0, 1.0)), u.x), u.y);
}

float nwFbm(vec2 p) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(1.6, 1.2, -1.2, 1.6);
  for (int i = 0; i < 6; i++) {
    v += a * nwValueNoise(p);
    p = m * p;
    a *= 0.5;
  }
  return v;
}

vec2 nwCurl(vec2 p) {
  float e = 0.01;
  float n1 = nwFbm(p + vec2(0.0, e));
  float n2 = nwFbm(p - vec2(0.0, e));
  float n3 = nwFbm(p + vec2(e, 0.0));
  float n4 = nwFbm(p - vec2(e, 0.0));
  return vec2(n1 - n2, -(n3 - n4)) / (2.0 * e);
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

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;

  float t = iTime * (0.4 + iMouseEnergy * 1.5);

  vec2 warp = vec2(0.0);
  if (iMouse.x > 1.0) {
    vec2 m = (iMouse.xy - 0.5 * iResolution.xy) / iResolution.y;
    vec2 d = uv - m;
    float r = length(d) + 0.05;
    warp = -normalize(d) * 0.15 / (r * r + 0.3);
  }
  vec2 q = uv + warp;

  float v = 0.0;
  v += sin(q.x * 4.0 + t);
  v += sin((q.y * 4.0 + t) * 1.2);
  v += sin((q.x + q.y) * 3.0 + t * 0.7);
  vec2 cn = nwCurl(q * 1.5 + t * 0.1);
  v += sin(length(q + cn * 0.3) * 8.0 - t * 1.5);
  v *= 0.25;

  float hue = 0.5 + v * 0.5 + iTime * 0.03 + iAudioBass * 0.3;
  vec3 col = nwPalette(hue);
  col *= 0.6 + 0.6 * abs(v) + iAudioBass * 0.8;

  if (iMouse.z > 1.0) {
    vec2 c = (iMouse.zw - 0.5 * iResolution.xy) / iResolution.y;
    float d = distance(uv, c);
    col += smoothstep(0.05, 0.0, d) * vec3(1.0, 0.9, 0.7) * 2.0;
  }

  if (iMouse.x > 1.0) {
    vec2 m = (iMouse.xy - 0.5 * iResolution.xy) / iResolution.y;
    col += smoothstep(0.08, 0.0, distance(uv, m)) * vec3(0.4, 0.5, 0.8);
  }

  col += beat() * 0.2 * nwPalette(hue + 0.3);

  fragColor = vec4(nwGamma(nwTonemap(col)), 1.0);
}

vec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {
  iResolution = max(uniforms.resolution.xy, vec2(1.0));
  iTime = uniforms.time_seconds;
  iMouse = uniforms.mouse;
  vec4 fragColor = vec4(0.0);
  mainImage(fragColor, fragCoord);
  return fragColor;
}
