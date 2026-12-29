#!/usr/bin/env node
/**
 * Mainline A (`crt-bayer`): Retro CRT 9x9px Monospace Square Grid + 8x8 Bayer Ordered-Dither Wave.
 *
 * Zero text masks! Fixed-size 9x9px CRT Bayer-dithered square pixels flow 100%
 * continuously from edge to edge in mid-tone phosphor ink (L~52-70) over a deep
 * mineral fluid mesh field (L~14-26). Unified to the canonical Top-Left brand
 * (`[Hya Icon + Hya]`) and large mobile-legible headline layout.
 */

import {
  bayer8,
  clamp,
  CoverCanvas,
  createNoise2D,
  createRng,
  lerp,
  resolvePalette,
  smoothstep,
} from './core.mjs';

export function renderCrtBayer({
  width = 1200,
  height = 720,
  category = 'fjord-slate',
  seed = 'hya-crt-1',
  withText = true,
} = {}) {
  const palette = resolvePalette(category);
  const rng = createRng(`crt-bayer:${seed}`);
  const n2d = createNoise2D(`crt-bayer:noise:${seed}`);
  const canvas = new CoverCanvas(width, height, palette);
  const c = palette.meshColors;

  const anchors = [
    { x: 0.16, y: 0.20, sigma: 0.58, color: palette.deepGround, weight: 2.0 },
    { x: 0.22, y: 0.78, sigma: 0.56, color: c[0], weight: 1.7 },
    { x: 0.64, y: 0.48, sigma: 0.58, color: c[1], weight: 1.35 },
    { x: 0.88, y: 0.26, sigma: 0.48, color: c[5], weight: 1.25 },
    { x: 0.84, y: 0.82, sigma: 0.52, color: c[0], weight: 1.55 },
  ];

  canvas.renderMeshGradient(anchors, {
    baseColor: palette.deepGround,
    warpSeed: `mesh:${seed}`,
    warpAmount: 0.16,
    warpScale: 1.1,
  });

  const tilt = rng.range(-0.42, 0.36);
  const cosT = Math.cos(tilt);
  const sinT = Math.sin(tilt);
  const phase1 = rng.range(0, Math.PI * 2);
  const phase2 = rng.range(0, Math.PI * 2);
  const freq = rng.range(1.25, 1.65);

  function waveField(nx, ny) {
    const warpX = n2d.fluid(nx * 1.15 + 1.3, ny * 1.15 - 0.7) * 0.22;
    const warpY = n2d.fluid(nx * 1.05 - 2.4, ny * 1.05 + 1.9) * 0.22;
    const u = (nx - 0.5 + warpX) * cosT - (ny - 0.5 + warpY) * sinT;
    const v = (nx - 0.5 + warpX) * sinT + (ny - 0.5 + warpY) * cosT;

    const primary =
      0.5 + 0.5 * Math.cos(v * Math.PI * freq * 2 + Math.sin(u * Math.PI * 1.35 + phase2) * 0.85 + phase1);
    const broad = 0.5 + 0.5 * Math.sin(u * Math.PI * 0.9 - v * 1.15 + phase2);
    return clamp(primary * 0.74 + broad * 0.26, 0, 1);
  }

  const pitch = 12;
  const pixelHalf = 4.5;

  // 100% uninterrupted edge-to-edge Bayer square wave
  canvas.renderSquareMatrix({
    pitch,
    margin: 0,
    evaluator(nx, ny, _cx, _cy, gx, gy) {
      const f = waveField(nx, ny);
      const thresh = bayer8(gx, gy);

      const ditherLevel = smoothstep(0.34, 0.95, f);
      if (ditherLevel > thresh) {
        const crestT = smoothstep(0.62, 0.98, f);
        const ink = [
          lerp(palette.waveOnDark[0], palette.waveOnDarkHi[0], crestT * 0.65),
          lerp(palette.waveOnDark[1], palette.waveOnDarkHi[1], crestT * 0.65),
          lerp(palette.waveOnDark[2], palette.waveOnDarkHi[2], crestT * 0.65),
        ];
        return {
          halfSize: pixelHalf,
          color: ink,
          alpha: lerp(0.60, 0.86, ditherLevel),
        };
      }

      const troughLevel = smoothstep(0.26, 0.02, f) * 0.68;
      if (troughLevel > thresh) {
        return {
          halfSize: pixelHalf,
          color: palette.deepInk,
          alpha: 0.45,
        };
      }
      return null;
    },
  });

  canvas.applySoftFilmGrain({ seed, amount: 5.6 });
  if (withText) {
    canvas.textSpec = canvas.buildTopLeftTextSpec();
  }
  return canvas;
}
