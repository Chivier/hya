# Hya Blog Cover Generator (`scripts/blog-cover`)

Zero-dependency Node.js + macOS CoreText procedural header generator for Hya
Blog posts (`1200×720` PNG, `5:3` aspect ratio).

## Mainlines & Palettes

- **Mainlines (`--style`)**
  - `quadtree` (**Mainline C**, default): 70s `24→12→6px` recursive quadtree
    punch-card square cascade (`gen-quadtree.mjs`).
  - `crt-bayer` (**Mainline A**): Retro CRT `9×9px` monospace square grid with
    `8×8` Bayer ordered-dither waves (`gen-crt-bayer.mjs`).
- **Category palettes (`--palette` / `--category`)**
  - `announcement` / `fjord-slate`: Fjord petrol cyan-blue
  - `system` / `nothing-graphite`: Industrial titanium graphite + signal-red calibration dots
  - `engineering` / `phosphor-sage`: VFD phosphor sage green
  - `release` / `terracotta-amber`: Warm sunset terracotta amber
  - `research` / `twilight-mauve`: Twilight aubergine & mauve
  - `security` / `solar-ochre`: Burnished solar ochre

## Canonical Layout Specification

- **Top-left brand lockup**: Official `[Hya Icon + Hya]` cat-ear shield + square-dot
  wordmark (`x=72, y=64`), with no category/announcement badge pill.
- **Mobile-legible typography**: Bundled `Chakra Petch` SemiBold (`84px`) display
  headline + `Geist Mono` Medium (`28px`, PingFang SC CJK fallback) technical
  subtitle, registered in-process from `scripts/blog-cover/fonts/` without
  system-wide installation.
- **Unbroken dot flow**: Three-tier value separation keeps halftone square waves
  flowing edge-to-edge without rectangular text cutouts.

## Usage

```sh
node scripts/blog-cover/generate.mjs \
  --style quadtree \
  --palette announcement \
  --title "Hya is Open Source" \
  --subtitle "Agent runtime built for the long horizon · 现已开源" \
  --seed hya-quad-2 \
  --out public/assets/blog/hya-open-source.png
```
