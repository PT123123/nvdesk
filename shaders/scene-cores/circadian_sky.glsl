// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// Ported from NeoWall examples/shaders/circadian_sky.glsl (MIT).
// https://github.com/1ay1/neowall
//
// NeoWall drives this from the real clock and network activity. Without those
// probes nvdesk runs a slow synthetic day: one full cycle every ten minutes,
// starting at noon.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;

float iSun = 1.0;
float iTimeOfDay = 0.5;
float iNetDown = 0.0;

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

vec3 skyGradient(float y, float sun) {
  vec3 night = mix(vec3(0.02, 0.03, 0.08), vec3(0.0, 0.0, 0.02), y);
  vec3 dawn = mix(vec3(0.9, 0.4, 0.25), vec3(0.25, 0.2, 0.45), y);
  vec3 day = mix(vec3(0.55, 0.75, 1.0), vec3(0.15, 0.4, 0.85), y);
  vec3 lowSky = mix(night, dawn, smoothstep(0.0, 0.35, sun));
  return mix(lowSky, day, smoothstep(0.25, 0.8, sun));
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 uv = fragCoord / iResolution.xy;
  vec2 p = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;

  float sun = iSun;
  float tod = iTimeOfDay;

  vec3 col = skyGradient(uv.y, sun);

  float arc = tod * 6.2831 - 1.5708;
  vec2 sunPos = vec2(cos(arc) * 0.9, sin(arc) * 0.7);
  float toSun = distance(p, sunPos);

  float dayAmt = smoothstep(0.05, 0.3, sun);
  col += dayAmt * (smoothstep(0.08, 0.0, toSun) * vec3(1.0, 0.95, 0.8) * 3.0);
  col += dayAmt * (0.15 / (toSun + 0.1)) * vec3(1.0, 0.8, 0.5);

  float nightAmt = smoothstep(0.25, 0.0, sun);
  vec2 moonPos = -sunPos;
  float toMoon = distance(p, moonPos);
  col += nightAmt * smoothstep(0.06, 0.0, toMoon) * vec3(0.9, 0.92, 1.0) * 2.0;
  col += nightAmt * (0.04 / (toMoon + 0.08)) * vec3(0.4, 0.5, 0.7);

  float starN = nwHash21(floor(fragCoord * 0.7));
  float s = step(0.9975, starN);
  float tw = 0.5 + 0.5 * sin(iTime * 3.0 + starN * 50.0);
  col += s * tw * nightAmt * uv.y * 1.2;

  float wind = 0.02 + pulse(iNetDown) * 0.2;
  vec2 cuv = uv * vec2(2.5, 1.5) + vec2(iTime * wind, 0.0);
  float clouds = nwFbm(cuv, 6);
  clouds = smoothstep(0.45, 0.9, clouds) * smoothstep(0.0, 0.5, uv.y);
  vec3 cloudCol = mix(vec3(0.5, 0.45, 0.5), vec3(1.0, 0.98, 0.95), sun);
  cloudCol = mix(cloudCol, vec3(1.0, 0.6, 0.4), smoothstep(0.4, 0.0, toSun) * (1.0 - dayAmt));
  col = mix(col, cloudCol, clouds * 0.7);

  col += exp(-uv.y * 8.0) * mix(vec3(0.1, 0.05, 0.1), vec3(0.9, 0.6, 0.4), sun) * 0.4;

  fragColor = vec4(nwGamma(nwTonemap(col)), 1.0);
}

vec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {
  iResolution = max(uniforms.resolution.xy, vec2(1.0));
  iTime = uniforms.time_seconds;
  iTimeOfDay = fract(uniforms.time_seconds / 600.0 + 0.5);
  iSun = clamp(sin((iTimeOfDay - 0.25) * NW_TAU), 0.0, 1.0);
  vec4 fragColor = vec4(0.0);
  mainImage(fragColor, fragCoord);
  return fragColor;
}
