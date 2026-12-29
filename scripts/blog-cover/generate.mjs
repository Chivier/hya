#!/usr/bin/env node
/**
 * Unified CLI for Hya's Blog Cover Header Generator.
 *
 * Two canonical retro-futurist 2D square-halftone mainlines:
 * - Mainline C (`quadtree`, default): 70s 24->12->6px Quadtree Punch-Card Square Cascade
 * - Mainline A (`crt-bayer`): Retro CRT 9x9px Monospace Grid + 8x8 Bayer Ordered-Dither Wave
 *
 * Both mainlines share the unified Top-Left brand specification:
 * - Official `[Hya Icon + Hya]` lockup at top-left (no category/announcement card pill)
 * - Large mobile-legible Display Headline (82px) & Subtitle (32px)
 * - Continuous unbroken edge-to-edge halftone square flow via three-tier value separation
 *
 * Examples:
 *   node scripts/blog-cover/generate.mjs \
 *     --style quadtree --palette announcement \
 *     --title "Hya is Open Source" \
 *     --subtitle "Agent runtime built for the long horizon · 现已开源" \
 *     --seed hya-quad-2 --out public/assets/blog/hya-open-source.png
 *
 *   node scripts/blog-cover/generate.mjs --style crt-bayer --palette release \
 *     --title "Hya v0.70 Release" --subtitle "Native ABI v3 & isolated swarm worktrees" \
 *     --out public/assets/blog/hya-v0-70.png
 */

import { execFileSync } from 'node:child_process';
import { unlinkSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseCliArgs } from './core.mjs';
import { renderCrtBayer } from './gen-crt-bayer.mjs';
import { renderQuadtree } from './gen-quadtree.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const OVERLAY_SCRIPT = path.join(HERE, 'overlay-text.jxa.js');

export const GENERATORS = {
  quadtree: {
    id: 'quadtree',
    code: 'line-c',
    title: 'Mainline C · Quadtree Cascade (70s 四叉树多尺度穿孔方点流)',
    render: renderQuadtree,
    showcase: [
      { seed: 'hya-quad-1', category: 'phosphor-sage' },
      { seed: 'hya-quad-2', category: 'nothing-graphite' },
      { seed: 'hya-quad-3', category: 'fjord-slate' },
    ],
  },
  'crt-bayer': {
    id: 'crt-bayer',
    code: 'line-a',
    title: 'Mainline A · CRT Bayer Wave (复古 CRT 等宽方点 + 8×8 有序抖动波)',
    render: renderCrtBayer,
    showcase: [
      { seed: 'hya-crt-1', category: 'fjord-slate' },
      { seed: 'hya-crt-2', category: 'terracotta-amber' },
      { seed: 'hya-crt-3', category: 'twilight-mauve' },
    ],
  },
};

const STYLE_ALIASES = {
  c: 'quadtree',
  'option-c': 'quadtree',
  'line-c': 'quadtree',
  quadtree: 'quadtree',
  'quadtree-cascade': 'quadtree',
  a: 'crt-bayer',
  'option-a': 'crt-bayer',
  'line-a': 'crt-bayer',
  crt: 'crt-bayer',
  bayer: 'crt-bayer',
  'crt-bayer': 'crt-bayer',
  'crt-bayer-wave': 'crt-bayer',
};

function resolveGenerator(name = 'quadtree') {
  const key = STYLE_ALIASES[String(name).toLowerCase()] || String(name).toLowerCase();
  if (!GENERATORS[key]) {
    throw new Error(`Unknown style "${name}". Choose: quadtree (Line C) or crt-bayer (Line A).`);
  }
  return GENERATORS[key];
}

function applyBatchTypography(jobs) {
  if (!jobs.length) return;
  const manifestPath = path.join(os.tmpdir(), `hya-blog-cover-jobs-${process.pid}-${Date.now()}.json`);
  try {
    writeFileSync(manifestPath, JSON.stringify(jobs, null, 2));
    execFileSync('/usr/bin/osascript', ['-l', 'JavaScript', OVERLAY_SCRIPT, manifestPath, HERE], {
      stdio: 'inherit',
    });
  } finally {
    try {
      unlinkSync(manifestPath);
    } catch {
      // ignore
    }
  }
}

export function runCli(argv = process.argv.slice(2)) {
  const opts = parseCliArgs(argv);
  const outDir = path.resolve(opts.outDir || path.join(HERE, 'out'));
  const explicitCategory = argv.some((a) => a === '--category' || a === '--palette' || a === '-c');
  const withText = !opts.noText;
  const generated = [];
  const textJobs = [];

  if (opts.showcase) {
    const perGen = argv.includes('--count') || argv.includes('-n') ? opts.count : 3;
    for (const gen of Object.values(GENERATORS)) {
      for (let i = 0; i < perGen; i++) {
        const preset = gen.showcase[i % gen.showcase.length];
        const category = explicitCategory ? opts.category : preset.category;
        const seed = opts.seed ? `${opts.seed}:${gen.id}:${i + 1}` : preset.seed;
        const canvas = gen.render({
          width: opts.width,
          height: opts.height,
          category,
          seed,
          withText,
        });
        const filePath = path.join(outDir, `${gen.code}-${gen.id}-${i + 1}.png`);
        canvas.savePng(filePath);
        if (withText && canvas.textSpec) {
          textJobs.push({
            ...canvas.textSpec,
            path: filePath,
            title: opts.title,
            subtitle: opts.subtitle,
            titleFont: opts.titleFont,
          });
        }
        generated.push({ generator: gen.id, code: gen.code, seed, category, path: filePath });
        console.log(`[${gen.code}] ${gen.id} #${i + 1} (palette=${category}, seed=${seed}) -> ${filePath}`);
      }
    }
    if (withText) applyBatchTypography(textJobs);
    return generated;
  }

  const gen = resolveGenerator(opts.style);
  const count = opts.count || 1;
  for (let i = 0; i < count; i++) {
    const baseSeed = opts.seed || `${gen.id}-${Math.random().toString(36).slice(2, 10)}`;
    const seed = count === 1 ? baseSeed : `${baseSeed}-${i + 1}`;
    const canvas = gen.render({
      width: opts.width,
      height: opts.height,
      category: opts.category,
      seed,
      withText,
    });
    const filePath =
      opts.out && count === 1
        ? path.resolve(opts.out)
        : path.join(outDir, `${gen.code}-${gen.id}-${i + 1}.png`);
    canvas.savePng(filePath);
    if (withText && canvas.textSpec) {
      textJobs.push({
        ...canvas.textSpec,
        path: filePath,
        title: opts.title,
        subtitle: opts.subtitle,
        titleFont: opts.titleFont,
      });
    }
    generated.push({ generator: gen.id, code: gen.code, seed, category: opts.category, path: filePath });
    console.log(`[${gen.id}] #${i + 1} (palette=${opts.category}, seed=${seed}) -> ${filePath}`);
  }
  if (withText) applyBatchTypography(textJobs);
  return generated;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  runCli();
}
