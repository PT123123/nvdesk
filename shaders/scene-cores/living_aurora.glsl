// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// Ported from NeoWall examples/shaders/living_aurora.glsl (MIT).
// https://github.com/1ay1/neowall
//
// NeoWall's reactive uniforms are pinned to a quiet night so the scene stays
// self-contained; the aurora itself is still fully time-driven.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;

float iSun = 0.12;
float iNetDown = 0.0;
float iKeyEnergy = 0.0;
float iBattery = 1.0;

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

float dayNight() {
  return nwPulse(iSun);
}

float aurora(vec2 uv, float t) {
  float v = 0.0;
  for (int i = 1; i <= 4; i++) {
    float fi = float(i);
    float band = nwFbm(vec2(uv.x * (1.5 + fi) + t * (0.2 + 0.1 * fi),
                            uv.y * 0.6 + fi), 5);
    float curtain = smoothstep(0.0, 1.0, band) *
                    exp(-abs(uv.y - (0.1 * fi - 0.2) - band * 0.4) * 6.0);
    v += curtain / fi;
  }
  return v;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = fragCoord / iResolution.xy;
  vec2 p = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;

  float day = dayNight();
  float netRush = pulse(iNetDown);
  float t = iTime * (0.3 + 0.7 * netRush);

  vec3 night = vec3(0.02, 0.03, 0.08);
  vec3 dusk = vec3(0.18, 0.10, 0.30);
  vec3 daysky = vec3(0.45, 0.62, 0.85);
  vec3 sky = mix(mix(night, dusk, smoothstep(0.0, 0.4, day)),
                 daysky, smoothstep(0.4, 1.0, day));
  sky *= mix(0.7, 1.0, uv.y);

  float starField = step(0.997, nwHash21(floor(fragCoord * 0.5)));
  float twinkle = 0.5 + 0.5 * sin(iTime * 3.0 + nwHash21(floor(fragCoord)) * 30.0);
  float stars = starField * twinkle * (1.0 - day) * mix(0.2, 1.0, iBattery);
  sky += stars;

  vec2 auv = vec2(p.x, p.y * 0.9 + 0.15);
  float a = aurora(auv, t);
  vec3 auroraCol = nwPalette(0.35 + auv.x * 0.15 + iTime * 0.02,
                             vec3(0.3, 0.5, 0.4), vec3(0.3, 0.4, 0.3),
                             vec3(1.0, 1.0, 1.0), vec3(0.0, 0.33, 0.55));
  sky += auroraCol * a * (1.2 - 0.8 * day);

  float embers = 0.0;
  if (iKeyEnergy > 0.05) {
    vec2 ep = uv * vec2(40.0, 20.0);
    ep.y -= iTime * 2.0;
    vec2 cell = floor(ep);
    float h = nwHash21(cell);
    float spark = smoothstep(0.96, 1.0, h) * fract(h * 13.0);
    embers = spark * iKeyEnergy * smoothstep(0.0, 0.3, uv.y);
  }
  sky += embers * vec3(1.0, 0.6, 0.2);

  fragColor = vec4(nwGamma(nwTonemap(sky)), 1.0);
}

vec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {
  iResolution = max(uniforms.resolution.xy, vec2(1.0));
  iTime = uniforms.time_seconds;
  vec4 fragColor = vec4(0.0);
  mainImage(fragColor, fragCoord);
  return fragColor;
}
