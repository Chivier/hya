#!/usr/bin/env node
/**
 * Mainline C (`quadtree`): 70s Multi-Scale 24->12->6px Quadtree Punch-Card Square Cascade.
 *
 * Zero text masks! The 3-level recursive 24->12->6px IBM punch-card quadtree
 * square wave sweeps 100% uninterrupted from left edge to right edge across a
 * deep mineral fluid field (L~13-25) in mid-tone phosphor/metallic ink (L~50-70),
 * while top-left `[Hya Icon + Hya]` and large mobile-legible white typography
 * overprint cleanly above the continuous wave stream.
 */

import {
  bayer8,
  clamp,
  CoverCanvas,
  createNoise2D,
  createRng,
  hashSeed,
  lerp,
  resolvePalette,
  smoothstep,
} from './core.mjs';

export function renderQuadtree({
  width = 1200,
  height = 720,
  category = 'nothing-graphite',
  seed = 'hya-quad-2',
  withText = true,
} = {}) {
  const palette = resolvePalette(category);
  const rng = createRng(`quadtree:${seed}`);
  const n2d = createNoise2D(`quadtree:noise:${seed}`);
  const salt = hashSeed(`quadtree:salt:${seed}`);
  const canvas = new CoverCanvas(width, height, palette);
  const c = palette.meshColors;

  const anchors = [
    { x: 0.16, y: 0.22, sigma: 0.56, color: palette.deepGround, weight: 2.0 },
    { x: 0.45, y: 0.50, sigma: 0.56, color: c[0], weight: 1.65 },
    { x: 0.84, y: 0.34, sigma: 0.52, color: c[1], weight: 1.4 },
    { x: 0.78, y: 0.84, sigma: 0.52, color: c[0], weight: 1.55 },
    { x: 0.22, y: 0.84, sigma: 0.52, color: palette.deepGround, weight: 1.75 },
  ];

  canvas.renderMeshGradient(anchors, {
    baseColor: palette.deepGround,
    warpSeed: `mesh:${seed}`,
    warpAmount: 0.15,
    warpScale: 1.05,
  });

  // Unbroken sweeping S-wave from left edge to right edge
  const angle = rng.range(-0.42, 0.38);
  const cosA = Math.cos(angle);
  const sinA = Math.sin(angle);
  const phase = rng.range(0, Math.PI * 2);

  function waveEnergy(nx, ny) {
    const u = (nx - 0.5) * cosA - (ny - 0.54) * sinA;
    const v = (nx - 0.5) * sinA + (ny - 0.54) * cosA;
    const curve =
      Math.sin(u * Math.PI * 1.85 + phase) * 0.15 +
      n2d.fluid(nx * 1.25 + 1.1, ny * 1.25 - 0.8) * 0.10;
    const d = Math.abs(v - curve);
    const secondary = Math.abs(v - curve + 0.27);
    return clamp(
      Math.max(Math.exp(-(d * d) / 0.024), Math.exp(-(secondary * secondary) / 0.011) * 0.76),
      0,
      1,
    );
  }

  const macro = 24;
  const cols = Math.floor(width / macro);
  const rows = Math.floor(height / macro);
  const startX = Math.floor((width - cols * macro) * 0.5);
  const startY = Math.floor((height - rows * macro) * 0.5);

  for (let gy = 0; gy < rows; gy++) {
    const y0 = startY + gy * macro;
    const cy = y0 + macro * 0.5;
    const ny = cy / height;

    for (let gx = 0; gx < cols; gx++) {
      const x0 = startX + gx * macro;
      const cx = x0 + macro * 0.5;
      const nx = cx / width;

      const eCenter = waveEnergy(nx, ny);
      if (eCenter < 0.05) continue;

      const eL = waveEnergy((x0 + 2) / width, ny);
      const eR = waveEnergy((x0 + macro - 2) / width, ny);
      const eT = waveEnergy(nx, (y0 + 2) / height);
      const eB = waveEnergy(nx, (y0 + macro - 2) / height);
      const slope = Math.max(Math.abs(eR - eL), Math.abs(eB - eT));
      const cellHash = ((Math.imul(gx * 73 + 19, gy * 137 + 53) ^ salt) >>> 0) % 100;

      const crestT = smoothstep(0.55, 0.96, eCenter);
      const ink = [
        lerp(palette.waveOnDark[0], palette.waveOnDarkHi[0], crestT * 0.7),
        lerp(palette.waveOnDark[1], palette.waveOnDarkHi[1], crestT * 0.7),
        lerp(palette.waveOnDark[2], palette.waveOnDarkHi[2], crestT * 0.7),
      ];

      if (eCenter > 0.75 && slope < 0.16 && cellHash < 62) {
        canvas.drawSquareDot(cx, cy, 9.5, ink, 0.88);
        if (cellHash < 16) {
          const bg = canvas.samplePixel(x0 + 1, y0 + 1);
          canvas.drawSquareDot(cx, cy, 4.0, bg, 0.92);
        } else if (cellHash === 17 && (nx > 0.76 || ny > 0.48)) {
          // Signal-accent calibration square outside the top-left reading zone
          canvas.drawSquareDot(cx, cy, 9.5, palette.accentTag, 0.94);
        }
      } else if (eCenter > 0.38 && (slope < 0.24 || cellHash < 55)) {
        const sub = macro / 2;
        for (let sy = 0; sy < 2; sy++) {
          for (let sx = 0; sx < 2; sx++) {
            const scx = x0 + (sx + 0.5) * sub;
            const scy = y0 + (sy + 0.5) * sub;
            const se = waveEnergy(scx / width, scy / height);
            if (se > bayer8(gx * 2 + sx, gy * 2 + sy) * 0.75 + 0.16) {
              const half = se > 0.70 ? 4.5 : 3.5;
              canvas.drawSquareDot(scx, scy, half, ink, lerp(0.58, 0.86, se));
            }
          }
        }
      } else {
        const micro = macro / 4;
        for (let my = 0; my < 4; my++) {
          for (let mx = 0; mx < 4; mx++) {
            const mcx = x0 + (mx + 0.5) * micro;
            const mcy = y0 + (my + 0.5) * micro;
            const me = waveEnergy(mcx / width, mcy / height);
            if (me > bayer8(gx * 4 + mx, gy * 4 + my) * 0.85 + 0.11) {
              canvas.drawSquareDot(mcx, mcy, 2.0, ink, lerp(0.48, 0.78, me));
            }
          }
        }
      }
    }
  }

  canvas.applySoftFilmGrain({ seed, amount: 5.6 });
  if (withText) {
    canvas.textSpec = canvas.buildTopLeftTextSpec();
  }
  return canvas;
}
