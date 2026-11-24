// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: NeoWall contributors
// A themed black-hole core: gravitationally lensed starfield, a glowing
// accretion disk with differential swirl and Doppler beaming, a photon ring
// and the event-horizon shadow. Purely procedural — no textures, no probes.

vec2 iResolution = vec2(1.0);
float iTime = 0.0;
vec4 iMouse = vec4(0.0);

float iMouseEnergy = 0.0;
float iAudioLevel = 0.0;
float iAudioTreble = 0.0;

#define NW_TAU 6.28318530718

float bhHash21(vec2 p) {
  vec3 p3 = fract(vec3(p.xyx) * 0.1031);
  p3 += dot(p3, p3.yzx + 33.33);
  return fract((p3.x + p3.y) * p3.z);
}

float bhValueNoise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  return mix(mix(bhHash21(i), bhHash21(i + vec2(1.0, 0.0)), u.x),
             mix(bhHash21(i + vec2(0.0, 1.0)), bhHash21(i + vec2(1.0, 1.0)), u.x), u.y);
}

float bhFbm(vec2 p) {
  float v = 0.0;
  float a = 0.5;
  mat2 m = mat2(1.6, 1.2, -1.2, 1.6);
  for (int k = 0; k < 5; k++) {
    v += a * bhValueNoise(p);
    p = m * p;
    a *= 0.5;
  }
  return v;
}

vec2 bhRot(vec2 p, float a) {
  float c = cos(a);
  float s = sin(a);
  return mat2(c, -s, s, c) * p;
}

// Sparse twinkling star grid.
float bhStars(vec2 uv, float thresh) {
  vec2 id = floor(uv);
  vec2 gv = fract(uv) - 0.5;
  float n = bhHash21(id);
  if (n < thresh) {
    return 0.0;
  }
  vec2 off = (vec2(bhHash21(id + 7.1), bhHash21(id + 3.7)) - 0.5) * 0.6;
  float d = length(gv - off);
  float twinkle = 0.65 + 0.35 * sin(iTime * 1.5 + n * 50.0);
  return smoothstep(0.30, 0.0, d) * twinkle;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
  vec2 res = max(iResolution, vec2(1.0));
  vec2 frag = fragCoord - 0.5 * res;
  frag.x *= res.x / res.y;

  // Work in units of the (virtual) horizon radius.
  vec2 p = frag / (0.34 * res.y);
  float t = iTime * 0.55;

  float r = length(p);
  vec2 dir = r > 0.0001 ? p / r : vec2(0.0, 1.0);

  // --- Background: deep space with lensed stars -------------------------
  // Light bends toward the hole, so background features get pushed outward.
  float lens = 0.55 / max(r * r + 0.35, 0.05);
  vec2 starUv = p * (1.0 + lens);

  vec3 col = vec3(0.010, 0.011, 0.020);
  float neb = bhFbm(starUv * 1.4 + vec2(t * 0.02, 0.0));
  col += vec3(0.05, 0.045, 0.10) * neb * neb * 1.5;

  vec3 starTint = vec3(0.85, 0.90, 1.0);
  col += bhStars(starUv * 5.0, 0.90) * starTint * 0.9;
  col += bhStars(starUv * 3.1 + 13.7, 0.93) * vec3(1.0, 0.92, 0.80) * 0.7;
  // Stars pile up near the shadow edge (Einstein ring glow).
  float ringGlow = exp(-abs(r - 1.05) * 4.0);
  col += starTint * ringGlow * bhStars(starUv * 6.5, 0.80) * 0.8;

  // --- Accretion disk ----------------------------------------------------
  // Perspective: the disk plane is squashed vertically.
  float squash = 0.30;
  vec2 q = p / vec2(1.0, squash);
  float rq = length(q);
  float ang = atan(q.y, q.x);

  float rIn = 1.25;
  float rOut = 3.4;
  float band = smoothstep(rIn, rIn + 0.22, rq) * smoothstep(rOut, rOut - 1.1, rq);
  // Thin vertical profile so the ellipse reads as a disk, not a ball.
  float thin = exp(-pow(abs(p.y) / (0.16 + 0.10 * rq), 2.0));

  // Differential swirl: inner material laps faster. Two counter-sheared
  // noise layers approximate the angular velocity gradient.
  float flow = bhFbm(bhRot(q * 1.15, t * 0.55));
  float flow2 = bhFbm(bhRot(q * 2.4 + 19.0, t * 1.15));
  float density = band * thin * (0.45 + 0.75 * flow) * (0.55 + 0.55 * flow2);

  // Temperature: white-hot inner edge, amber body, deep red rim.
  vec3 hot = vec3(1.35, 1.12, 0.85);
  vec3 mid = vec3(1.20, 0.62, 0.22);
  vec3 cool = vec3(0.50, 0.16, 0.07);
  vec3 dcol = mix(cool, mid, smoothstep(rOut, rIn + 0.4, rq));
  dcol = mix(dcol, hot, smoothstep(1.8, rIn + 0.05, rq));

  // Doppler beaming: the side rotating toward the viewer brightens.
  float doppler = max(1.0 + 0.70 * sin(ang + 2.35), 0.30);
  vec3 disk = dcol * density * doppler * (1.1 + 0.5 * iAudioTreble);
  disk *= 1.25 + 1.35 * smoothstep(2.6, rIn, rq);

  // --- Lensed upper arch (the far side of the disk above the shadow) -----
  float archBand = smoothstep(0.95, 1.35, r) * smoothstep(2.35, 1.55, r) * smoothstep(-0.02, 0.28, p.y);
  float archThin = exp(-pow(abs(p.y - 0.30 * r) / (0.34 + 0.16 * r), 2.0));
  float archFlow = bhFbm(bhRot(vec2(r * 2.2, ang * 0.35) + vec2(t * 0.30, 0.0), 0.0));
  float archN = bhFbm(vec2(r * 2.6 - t * 0.35, ang * 1.2));
  float archDensity = archBand * archThin * (0.45 + 0.65 * archFlow) * (0.55 + 0.5 * archN);
  vec3 arch = cool * archDensity * 1.15;
  arch += mid * archDensity * archDensity * 0.85;

  // --- Shadow, photon ring -----------------------------------------------
  float horizon = 1.0;
  float shadow = smoothstep(horizon + 0.02, horizon - 0.04, r);
  float photon = exp(-abs(r - horizon) * 14.0);

  // Composite back to front: starfield, arch, disk, then shadow occludes
  // everything behind it, and the photon ring hugs the shadow edge.
  col += arch;
  col = col * (1.0 - shadow);
  col += vec3(1.0, 0.96, 0.88) * photon * 1.6;
  col += disk;

  // Subtle bloom around the brightest parts.
  float glow = exp(-r * 0.55) * 0.35;
  col += mid * glow;

  col *= 1.0 + 0.06 * iMouseEnergy;
  fragColor = vec4(col, 1.0);
}

vec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {
  iResolution = max(uniforms.resolution.xy, vec2(1.0));
  iTime = uniforms.time_seconds;
  iMouse = uniforms.mouse;
  iMouseEnergy = 0.04 + 0.03 * sin(uniforms.time_seconds * 0.2);
  vec4 fragColor = vec4(0.0);
  mainImage(fragColor, fragCoord);
  return fragColor;
}
