/**
 * Core procedural engine for Hya's Blog Cover Generator.
 *
 * Implements the two canonical retro-futurist square-halftone mainlines
 * (`quadtree` [Line C] and `crt-bayer` [Line A]) across 6 semantic/editorial
 * palettes, using linear-sRGB fluid mesh blending, pixel-snapped sharp square
 * matrices, 8x8 Bayer CRT dithering, and three-tier value separation so
 * overprinted top-left typography never interrupts the halftone flow.
 */

import { mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { deflateSync } from 'node:zlib';

export const PALETTES = {
  // Default for major open-source / product announcements (Hya native fjord petrol)
  'fjord-slate': {
    name: 'fjord-slate',
    category: 'announcement',
    label: 'Fjord Slate · 峡湾灰青蓝',
    meshColors: [
      [12, 48, 68],
      [21, 98, 128],
      [108, 170, 196],
      [166, 214, 224],
      [239, 246, 248],
      [68, 110, 146],
    ],
    deepGround: [10, 34, 50],
    deepInk: [8, 28, 42],
    waveOnDark: [66, 146, 178],
    waveOnDarkHi: [126, 196, 220],
    brightInk: [248, 252, 253],
    accentTag: [115, 200, 232],
    crestTop: [140, 214, 242], // Official Hya dark-mode crest top (#8CD6F2)
    crestBot: [37, 137, 181],  // Official Hya dark-mode crest bot (#2589B5)
  },
  // Industrial titanium + Nothing signal red + official Hya cyan crest
  'nothing-graphite': {
    name: 'nothing-graphite',
    category: 'system',
    label: 'Nothing Graphite · 工业钛灰与信号红',
    meshColors: [
      [26, 28, 34],
      [70, 74, 84],
      [158, 162, 170],
      [208, 210, 215],
      [243, 242, 238],
      [108, 116, 130],
    ],
    deepGround: [19, 21, 26],
    deepInk: [14, 15, 20],
    waveOnDark: [106, 112, 122],
    waveOnDarkHi: [158, 164, 174],
    brightInk: [250, 250, 248],
    accentTag: [228, 48, 34], // Signal Red (#E43022)
    crestTop: [140, 214, 242],
    crestBot: [37, 137, 181],
  },
  // Engineering & architecture deep dives (VFD phosphor sage)
  'phosphor-sage': {
    name: 'phosphor-sage',
    category: 'engineering',
    label: 'Phosphor Sage · VFD 荧光松石绿',
    meshColors: [
      [15, 64, 56],
      [36, 122, 108],
      [120, 188, 168],
      [180, 224, 208],
      [241, 248, 244],
      [62, 140, 146],
    ],
    deepGround: [10, 40, 35],
    deepInk: [8, 32, 28],
    waveOnDark: [58, 148, 130],
    waveOnDarkHi: [120, 200, 178],
    brightInk: [249, 253, 251],
    accentTag: [110, 218, 186],
    crestTop: [152, 230, 206],
    crestBot: [38, 136, 118],
  },
  // Releases & milestones (Warm sunset terracotta)
  'terracotta-amber': {
    name: 'terracotta-amber',
    category: 'release',
    label: 'Terracotta Amber · 落日陶橙琥珀',
    meshColors: [
      [120, 38, 19],
      [196, 84, 44],
      [238, 158, 106],
      [247, 206, 158],
      [252, 245, 235],
      [188, 92, 98],
    ],
    deepGround: [62, 19, 10],
    deepInk: [48, 14, 7],
    waveOnDark: [198, 92, 52],
    waveOnDarkHi: [236, 148, 98],
    brightInk: [254, 251, 246],
    accentTag: [244, 142, 72],
    crestTop: [248, 186, 134],
    crestBot: [204, 88, 46],
  },
  // Research & benchmarks (Twilight aubergine & mauve)
  'twilight-mauve': {
    name: 'twilight-mauve',
    category: 'research',
    label: 'Twilight Mauve · 暮光紫檀藕荷',
    meshColors: [
      [46, 26, 74],
      [94, 62, 134],
      [178, 130, 178],
      [216, 190, 226],
      [246, 241, 249],
      [86, 96, 162],
    ],
    deepGround: [30, 17, 48],
    deepInk: [24, 12, 40],
    waveOnDark: [132, 92, 170],
    waveOnDarkHi: [188, 148, 212],
    brightInk: [253, 250, 255],
    accentTag: [212, 152, 198],
    crestTop: [216, 180, 238],
    crestBot: [118, 78, 166],
  },
  // Security & advisories / special notes (Burnished solar ochre)
  'solar-ochre': {
    name: 'solar-ochre',
    category: 'security',
    label: 'Solar Ochre · 复古沙金与浓咖墨',
    meshColors: [
      [66, 46, 18],
      [146, 104, 36],
      [214, 178, 112],
      [236, 216, 172],
      [250, 246, 235],
      [176, 114, 58],
    ],
    deepGround: [42, 29, 11],
    deepInk: [34, 22, 7],
    waveOnDark: [168, 124, 52],
    waveOnDarkHi: [218, 180, 110],
    brightInk: [254, 252, 246],
    accentTag: [228, 168, 68],
    crestTop: [238, 206, 142],
    crestBot: [162, 114, 38],
  },
};

export const PALETTE_ALIASES = {
  announcement: 'fjord-slate',
  blue: 'fjord-slate',
  petrol: 'fjord-slate',
  system: 'nothing-graphite',
  graphite: 'nothing-graphite',
  nothing: 'nothing-graphite',
  mono: 'nothing-graphite',
  engineering: 'phosphor-sage',
  sage: 'phosphor-sage',
  green: 'phosphor-sage',
  teal: 'phosphor-sage',
  release: 'terracotta-amber',
  amber: 'terracotta-amber',
  orange: 'terracotta-amber',
  research: 'twilight-mauve',
  violet: 'twilight-mauve',
  purple: 'twilight-mauve',
  security: 'solar-ochre',
  ochre: 'solar-ochre',
  gold: 'solar-ochre',
};

export function resolvePalette(name = 'fjord-slate') {
  const key = PALETTE_ALIASES[name.toLowerCase()] || name.toLowerCase();
  if (!PALETTES[key]) {
    throw new Error(`Unknown palette/category "${name}". Available: ${Object.keys(PALETTES).join(', ')}`);
  }
  return PALETTES[key];
}

export const clamp = (v, lo = 0, hi = 1) => (v < lo ? lo : v > hi ? hi : v);
export const lerp = (a, b, t) => a + (b - a) * t;
export const smoothstep = (e0, e1, x) => {
  const t = clamp((x - e0) / (e1 - e0), 0, 1);
  return t * t * (3 - 2 * t);
};

const BAYER_8X8 = [
   0, 48, 12, 60,  3, 51, 15, 63,
  32, 16, 44, 28, 35, 19, 47, 31,
   8, 56,  4, 52, 11, 59,  7, 55,
  40, 24, 36, 20, 43, 27, 39, 23,
   2, 50, 14, 62,  1, 49, 13, 61,
  34, 18, 46, 30, 33, 17, 45, 29,
  10, 58,  6, 54,  9, 57,  5, 53,
  42, 26, 38, 22, 41, 25, 37, 21,
].map((v) => (v + 0.5) / 64);

export function bayer8(ix, iy) {
  return BAYER_8X8[((iy & 7) << 3) | (ix & 7)];
}

const LIN_TO_SRGB = new Float32Array(4096);
for (let i = 0; i < 4096; i++) LIN_TO_SRGB[i] = Math.pow(i / 4095, 1 / 2.2) * 255;

export function rgbToLin(rgb) {
  return [
    Math.pow(clamp(rgb[0] / 255, 0, 1), 2.2),
    Math.pow(clamp(rgb[1] / 255, 0, 1), 2.2),
    Math.pow(clamp(rgb[2] / 255, 0, 1), 2.2),
  ];
}

export function linToSrgbByte(lin) {
  return LIN_TO_SRGB[clamp(Math.round(lin * 4095), 0, 4095)];
}

export function hashSeed(seed) {
  const str = String(seed);
  let h = 1779033703 ^ str.length;
  for (let i = 0; i < str.length; i++) {
    h = Math.imul(h ^ str.charCodeAt(i), 3432918353);
    h = (h << 13) | (h >>> 19);
  }
  h = Math.imul(h ^ (h >>> 16), 2246822507);
  h = Math.imul(h ^ (h >>> 13), 3266489909);
  return (h ^ (h >>> 16)) >>> 0;
}

export function createRng(seed) {
  let a = hashSeed(seed) || 1;
  const next = () => {
    a |= 0;
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  return {
    next,
    range: (min, max) => min + (max - min) * next(),
    int: (min, max) => Math.floor(min + (max - min + 1) * next()),
    pick: (arr) => arr[Math.floor(next() * arr.length)],
    sign: () => (next() < 0.5 ? -1 : 1),
  };
}

export function createNoise2D(seed) {
  const rng = createRng(seed);
  const perm = new Uint8Array(512);
  const p = new Uint8Array(256);
  for (let i = 0; i < 256; i++) p[i] = i;
  for (let i = 255; i > 0; i--) {
    const j = Math.floor(rng.next() * (i + 1));
    const tmp = p[i];
    p[i] = p[j];
    p[j] = tmp;
  }
  for (let i = 0; i < 512; i++) perm[i] = p[i & 255];

  const GX = [1, -1, 1, -1, 1, -1, 0, 0, 0.7071, -0.7071, 0.7071, -0.7071];
  const GY = [1, 1, -1, -1, 0, 0, 1, -1, 0.7071, 0.7071, -0.7071, -0.7071];

  function noise(x, y) {
    const xi = Math.floor(x);
    const yi = Math.floor(y);
    const xf = x - xi;
    const yf = y - yi;
    const X = xi & 255;
    const Y = yi & 255;
    const u = xf * xf * xf * (xf * (xf * 6 - 15) + 10);
    const v = yf * yf * yf * (yf * (yf * 6 - 15) + 10);

    const g00 = perm[X + perm[Y]] % 12;
    const g10 = perm[X + 1 + perm[Y]] % 12;
    const g01 = perm[X + perm[Y + 1]] % 12;
    const g11 = perm[X + 1 + perm[Y + 1]] % 12;

    const n00 = GX[g00] * xf + GY[g00] * yf;
    const n10 = GX[g10] * (xf - 1) + GY[g10] * yf;
    const n01 = GX[g01] * xf + GY[g01] * (yf - 1);
    const n11 = GX[g11] * (xf - 1) + GY[g11] * (yf - 1);

    return lerp(lerp(n00, n10, u), lerp(n01, n11, u), v);
  }

  function fluid(x, y) {
    return 0.68 * noise(x, y) + 0.32 * noise(x * 1.9 + 3.7, y * 1.9 - 2.1);
  }

  return { noise, fluid };
}

export class CoverCanvas {
  constructor(width = 1200, height = 720, palette = PALETTES['fjord-slate']) {
    this.width = width;
    this.height = height;
    this.palette = palette;
    this.pixels = new Float32Array(width * height * 3);
  }

  renderMeshGradient(
    anchors,
    {
      baseColor = this.palette.deepGround,
      warpSeed = 'mesh',
      warpAmount = 0.15,
      warpScale = 1.08,
    } = {},
  ) {
    const { width: w, height: h, pixels } = this;
    const aspect = w / h;
    const n2d = createNoise2D(warpSeed);
    const baseLin = rgbToLin(baseColor);
    const linAnchors = anchors.map((a) => ({
      x: a.x,
      y: a.y,
      inv2Sigma2: 1 / (2 * a.sigma * a.sigma),
      weight: a.weight ?? 1.0,
      lin: rgbToLin(a.color),
    }));

    const step = 8;
    const gw = Math.ceil(w / step) + 2;
    const gh = Math.ceil(h / step) + 2;
    const gR = new Float32Array(gw * gh);
    const gG = new Float32Array(gw * gh);
    const gB = new Float32Array(gw * gh);

    for (let j = 0; j < gh; j++) {
      const ny = (j * step) / h;
      for (let i = 0; i < gw; i++) {
        const nx = (i * step) / w;
        const wx = warpAmount * n2d.fluid(nx * warpScale + 1.1, ny * warpScale + 2.4);
        const wy = warpAmount * n2d.fluid(nx * warpScale - 3.2, ny * warpScale + 0.7);
        const ux = nx + wx;
        const uy = ny + wy;

        let sumW = 0.30;
        let accR = baseLin[0] * sumW;
        let accG = baseLin[1] * sumW;
        let accB = baseLin[2] * sumW;

        for (let k = 0; k < linAnchors.length; k++) {
          const a = linAnchors[k];
          const dx = (ux - a.x) * aspect;
          const dy = uy - a.y;
          const wt = a.weight * Math.exp(-(dx * dx + dy * dy) * a.inv2Sigma2);
          accR += a.lin[0] * wt;
          accG += a.lin[1] * wt;
          accB += a.lin[2] * wt;
          sumW += wt;
        }

        const idx = j * gw + i;
        gR[idx] = linToSrgbByte(accR / sumW);
        gG[idx] = linToSrgbByte(accG / sumW);
        gB[idx] = linToSrgbByte(accB / sumW);
      }
    }

    const invStep = 1 / step;
    for (let y = 0; y < h; y++) {
      const fy = y * invStep;
      const j0 = fy | 0;
      const ty = fy - j0;
      const r0 = j0 * gw;
      const r1 = (j0 + 1) * gw;
      let dst = y * w * 3;
      for (let x = 0; x < w; x++) {
        const fx = x * invStep;
        const i0 = fx | 0;
        const tx = fx - i0;
        const w00 = (1 - tx) * (1 - ty);
        const w10 = tx * (1 - ty);
        const w01 = (1 - tx) * ty;
        const w11 = tx * ty;
        pixels[dst++] = gR[r0 + i0] * w00 + gR[r0 + i0 + 1] * w10 + gR[r1 + i0] * w01 + gR[r1 + i0 + 1] * w11;
        pixels[dst++] = gG[r0 + i0] * w00 + gG[r0 + i0 + 1] * w10 + gG[r1 + i0] * w01 + gG[r1 + i0 + 1] * w11;
        pixels[dst++] = gB[r0 + i0] * w00 + gB[r0 + i0 + 1] * w10 + gB[r1 + i0] * w01 + gB[r1 + i0 + 1] * w11;
      }
    }
  }

  samplePixel(cx, cy) {
    const x = clamp(Math.round(cx), 0, this.width - 1);
    const y = clamp(Math.round(cy), 0, this.height - 1);
    const idx = (y * this.width + x) * 3;
    return [this.pixels[idx], this.pixels[idx + 1], this.pixels[idx + 2]];
  }

  drawSquareDot(cx, cy, halfSize, color, alpha = 1.0) {
    if (halfSize <= 0.35 || alpha <= 0.008) return;
    const { width: w, height: h, pixels } = this;
    const aa = 0.40;
    const ext = halfSize + aa;
    if (cx < -ext || cx > w + ext || cy < -ext || cy > h + ext) return;

    const x0 = Math.max(0, Math.floor(cx - ext));
    const x1 = Math.min(w - 1, Math.ceil(cx + ext));
    const y0 = Math.max(0, Math.floor(cy - ext));
    const y1 = Math.min(h - 1, Math.ceil(cy + ext));

    const cr = color[0];
    const cg = color[1];
    const cb = color[2];

    for (let y = y0; y <= y1; y++) {
      const dy = Math.abs(y + 0.5 - cy) - halfSize;
      if (dy >= aa) continue;
      const covY = dy <= -aa ? 1.0 : 1.0 - (dy + aa) / (2 * aa);
      for (let x = x0; x <= x1; x++) {
        const dx = Math.abs(x + 0.5 - cx) - halfSize;
        if (dx >= aa) continue;
        const covX = dx <= -aa ? 1.0 : 1.0 - (dx + aa) / (2 * aa);
        const cov = covX * covY * alpha;
        const idx = (y * w + x) * 3;
        pixels[idx] += (cr - pixels[idx]) * cov;
        pixels[idx + 1] += (cg - pixels[idx + 1]) * cov;
        pixels[idx + 2] += (cb - pixels[idx + 2]) * cov;
      }
    }
  }

  renderSquareMatrix({ pitch = 12, margin = 0, evaluator }) {
    const { width: w, height: h } = this;
    const cols = Math.floor((w - margin * 2) / pitch);
    const rows = Math.floor((h - margin * 2) / pitch);
    const startX = Math.floor((w - cols * pitch) * 0.5);
    const startY = Math.floor((h - rows * pitch) * 0.5);

    for (let gy = 0; gy < rows; gy++) {
      const cy = startY + (gy + 0.5) * pitch;
      const ny = cy / h;
      for (let gx = 0; gx < cols; gx++) {
        const cx = startX + (gx + 0.5) * pitch;
        const nx = cx / w;
        const spec = evaluator(nx, ny, cx, cy, gx, gy, cols, rows);
        if (!spec || spec.halfSize <= 0.35) continue;
        this.drawSquareDot(cx, cy, spec.halfSize, spec.color, spec.alpha ?? 1.0);
      }
    }
  }

  /** Standard unified top-left brand + large mobile-legible typography spec. */
  buildTopLeftTextSpec() {
    const p = this.palette;
    return {
      x: 72,
      y: 62,
      fg: p.brightInk,
      crestTop: p.crestTop,
      crestBot: p.crestBot,
      crestInner: p.deepInk,
    };
  }

  applySoftFilmGrain({ seed = 1, amount = 5.6 } = {}) {
    const { width: w, height: h, pixels } = this;
    const rng = createRng(`${seed}:film-grain`);
    const tileA = new Float32Array(256 * 256);
    const tileB = new Float32Array(256 * 256);
    for (let i = 0; i < 65536; i++) {
      tileA[i] = (rng.next() + rng.next() + rng.next()) / 1.5 - 1.0;
      tileB[i] = (rng.next() - 0.5) * 0.55;
    }

    for (let y = 0; y < h; y++) {
      const rA = (y & 255) << 8;
      const rB = ((y * 3 + 17) & 255) << 8;
      let idx = y * w * 3;
      for (let x = 0; x < w; x++) {
        const r = pixels[idx];
        const g = pixels[idx + 1];
        const b = pixels[idx + 2];
        const lum = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
        const softMask = 0.35 + 1.45 * lum * (1 - lum);
        const n = (tileA[rA | (x & 255)] * 0.75 + tileB[rB | ((x * 3 + 31) & 255)] * 0.45) * amount * softMask;
        pixels[idx] = clamp(r + n, 0, 255);
        pixels[idx + 1] = clamp(g + n, 0, 255);
        pixels[idx + 2] = clamp(b + n, 0, 255);
        idx += 3;
      }
    }
  }

  toPngBuffer() {
    const { width: w, height: h, pixels } = this;
    const stride = w * 3 + 1;
    const raw = Buffer.allocUnsafe(stride * h);

    for (let y = 0; y < h; y++) {
      const rowOffset = y * stride;
      raw[rowOffset] = 1;
      let pR = 0;
      let pG = 0;
      let pB = 0;
      let pIdx = y * w * 3;
      let dst = rowOffset + 1;
      for (let x = 0; x < w; x++) {
        const R = (pixels[pIdx++] + 0.5) | 0;
        const G = (pixels[pIdx++] + 0.5) | 0;
        const B = (pixels[pIdx++] + 0.5) | 0;
        raw[dst++] = (R - pR) & 0xff;
        raw[dst++] = (G - pG) & 0xff;
        raw[dst++] = (B - pB) & 0xff;
        pR = R;
        pG = G;
        pB = B;
      }
    }

    const compressed = deflateSync(raw, { level: 6 });
    const ihdr = Buffer.alloc(13);
    ihdr.writeUInt32BE(w, 0);
    ihdr.writeUInt32BE(h, 4);
    ihdr[8] = 8;
    ihdr[9] = 2;

    return Buffer.concat([
      Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
      pngChunk('IHDR', ihdr),
      pngChunk('IDAT', compressed),
      pngChunk('IEND', Buffer.alloc(0)),
    ]);
  }

  savePng(outPath) {
    mkdirSync(path.dirname(outPath), { recursive: true });
    writeFileSync(outPath, this.toPngBuffer());
    return outPath;
  }
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const typeBuf = Buffer.from(type, 'ascii');
  const lenBuf = Buffer.alloc(4);
  lenBuf.writeUInt32BE(data.length, 0);
  const crcInput = Buffer.concat([typeBuf, data]);
  const crcBuf = Buffer.alloc(4);
  crcBuf.writeUInt32BE(crc32(crcInput), 0);
  return Buffer.concat([lenBuf, crcInput, crcBuf]);
}

export function parseCliArgs(argv = process.argv.slice(2)) {
  const opts = {
    style: 'quadtree',
    category: 'nothing-graphite',
    titleFont: 'chakra-mech',
    seed: null,
    count: 1,
    width: 1200,
    height: 720,
    out: null,
    outDir: null,
    title: 'Hya is Open Source',
    subtitle: 'Agent runtime built for the long horizon · 现已开源',
    noText: false,
    showcase: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = () => argv[++i];
    if (arg === '--style' || arg === '--generator' || arg === '-g') opts.style = next();
    else if (arg === '--category' || arg === '--palette' || arg === '-c') opts.category = next();
    else if (arg === '--title-font' || arg === '--font' || arg === '-f') opts.titleFont = next();
    else if (arg === '--seed' || arg === '-s') opts.seed = next();
    else if (arg === '--count' || arg === '-n') opts.count = Number(next());
    else if (arg === '--width' || arg === '-w') opts.width = Number(next());
    else if (arg === '--height' || arg === '-h') opts.height = Number(next());
    else if (arg === '--out' || arg === '-o') opts.out = next();
    else if (arg === '--out-dir') opts.outDir = next();
    else if (arg === '--title') opts.title = next();
    else if (arg === '--subtitle') opts.subtitle = next();
    else if (arg === '--no-text') opts.noText = true;
    else if (arg === '--showcase' || arg === '--all-options') opts.showcase = true;
  }
  return opts;
}
