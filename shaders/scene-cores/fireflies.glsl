// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// Ported from NeoWall examples/shaders/fireflies.glsl (MIT).
// https://github.com/1ay1/neowall
//
// Audio and time-of-day inputs are pinned so the scene stays self-contained;
// the swarm still drifts and gathers around the cursor.

#define FLIES 48

vec2 iResolution = vec2(1.0);
float iTime = 0.0;
vec4 iMouse = vec4(0.0);

float iSun = 0.12;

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

float dayNight() {
  return nwPulse(iSun);
}

float beat() {
  return 0.0;
}

vec3 timeOfDayTint() {
  return vec3(1.0);
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;
  float aspect = iResolution.x / iResolution.y;

  vec2 mouse = (iMouse.x > 1.0)
      ? (iMouse.xy - 0.5 * iResolution.xy) / iResolution.y
      : vec2(0.0);
  bool hasMouse = iMouse.x > 1.0;

  vec3 bg = mix(vec3(0.01, 0.015, 0.03), vec3(0.06, 0.07, 0.10), dayNight() * 0.5);
  bg += nwFbm(uv * 1.5 + iTime * 0.02, 4) * vec3(0.02, 0.02, 0.04);
  vec3 col = bg;

  float beatFlare = beat();

  for (int i = 0; i < FLIES; i++) {
    float fi = float(i);
    vec2 seed = vec2(fi * 0.137, fi * 0.911);

    float sp = 0.3 + nwHash21(seed) * 0.6;
    vec2 home = (nwHash22(seed) - 0.5) * vec2(aspect, 1.0) * 1.8;
    vec2 wander = vec2(
        sin(iTime * sp + fi),
        cos(iTime * sp * 0.8 + fi * 1.3)) * 0.25;
    vec2 pos = home + wander;

    if (hasMouse) {
      float pull = 0.3 + 0.5 * nwHash21(seed.yx);
      pos = mix(pos, mouse, pull * smoothstep(2.0, 0.0, distance(pos, mouse)));
    }

    float d = distance(uv, pos);
    float blink = 0.5 + 0.5 * sin(iTime * (2.0 + sp * 4.0) + fi * 2.0);
    float bright = (0.5 + blink) * (0.4 + 0.8 * beatFlare);
    vec3 tint = mix(vec3(1.0, 0.8, 0.3), vec3(0.6, 1.0, 0.7), nwHash21(seed * 3.0));
    col += tint * bright * (0.004 / (d * d + 0.0008));
  }

  if (hasMouse) {
    col += vec3(0.2, 0.3, 0.4) * smoothstep(0.35, 0.0, distance(uv, mouse)) * 0.3;
  }

  col *= timeOfDayTint();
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
