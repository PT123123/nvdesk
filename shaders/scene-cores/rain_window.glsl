// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// Ported from NeoWall examples/shaders/rain_window.glsl (MIT).
// https://github.com/1ay1/neowall
//
// Network and audio inputs are pinned so the scene stays self-contained; the
// rain, bokeh, fog and cursor wipe all still animate.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;
vec4 iMouse = vec4(0.0);

float iNetDown = 0.0;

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

float nwPulse(float x) {
  x = clamp(x, 0.0, 1.0);
  return x * x * (3.0 - 2.0 * x);
}

float pulse(float x) {
  return nwPulse(x);
}

float beat() {
  return 0.0;
}

float dropLayer(vec2 uv, float t, float scale) {
  uv *= scale;
  vec2 id = floor(uv);
  vec2 f = fract(uv) - 0.5;
  float n = nwHash21(id);

  float speed = 0.3 + n * 0.7;
  float y = fract(n - t * speed);
  vec2 dropPos = vec2((n - 0.5) * 0.6, (y - 0.5) * 0.9);
  float d = length((f - dropPos) * vec2(1.4, 1.0));
  float drop = smoothstep(0.12, 0.0, d);

  float trail = smoothstep(0.06, 0.0, abs(f.x - dropPos.x)) *
                smoothstep(0.0, 0.5, f.y - dropPos.y) *
                smoothstep(0.5, 0.0, f.y - dropPos.y) * 0.4;
  return drop + trail;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = fragCoord / iResolution.xy;
  vec2 p = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;

  float rain = 0.3 + pulse(iNetDown) * 1.5;
  float t = iTime;

  vec3 bg = mix(vec3(0.02, 0.03, 0.06), vec3(0.10, 0.08, 0.14), uv.y);
  for (int i = 0; i < 6; i++) {
    vec2 seed = vec2(float(i) * 1.3, float(i) * 2.1);
    vec2 lp = (nwHash22(seed) - 0.5) * vec2(1.6, 1.0);
    lp.x += 0.05 * sin(t * 0.3 + float(i));
    float d = length((p - lp));
    vec3 tint = nwPalette(nwHash21(seed));
    bg += tint * 0.06 / (d * d + 0.02);
  }

  vec2 e = vec2(0.002, 0.0);
  float dc = dropLayer(uv, t, 6.0) * rain + dropLayer(uv * 1.3, t * 1.2, 9.0) * rain * 0.7;
  float dx = (dropLayer(uv + e.xy, t, 6.0) - dropLayer(uv - e.xy, t, 6.0)) * rain;
  float dy = (dropLayer(uv + e.yx, t, 6.0) - dropLayer(uv - e.yx, t, 6.0)) * rain;

  vec3 col = bg;
  vec3 refr = mix(vec3(0.02, 0.03, 0.06), vec3(0.10, 0.08, 0.14), uv.y + dy * 4.0);
  refr.x += dx * 0.5;
  col = mix(col, refr + vec3(0.3, 0.4, 0.5), clamp(dc, 0.0, 1.0));

  float fog = 0.25;
  if (iMouse.x > 1.0) {
    float m = distance(uv, iMouse.xy / iResolution.xy);
    fog *= smoothstep(0.0, 0.25, m);
  }
  col = mix(col, vec3(0.25, 0.28, 0.32), fog * 0.5);

  float flash = beat();
  col += flash * vec3(0.5, 0.55, 0.7) * (0.4 + nwFbm(p * 3.0 + t, 3));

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
