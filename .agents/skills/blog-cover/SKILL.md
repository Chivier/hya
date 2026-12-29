---
name: blog-cover
description: Generate canonical Hya Blog cover header images (1200x720 PNG) and publish bilingual blog posts under public/blog/. Use whenever adding or updating a blog post or blog header artwork on the Hya website.
---

# Hya Blog Cover & Post Workflow

Every blog post under `public/blog/<slug>/index.html` ships with a procedurally
generated `1200×720` (`5:3`) cover header at `public/assets/blog/<slug>.png`
produced by `scripts/blog-cover/generate.mjs`. Do not hand-draw ad-hoc banners
or use external stock images.

## Canonical visual specification

All Hya blog covers follow one unified retro-futurist design system combining
linear-sRGB fluid mineral mesh gradients, subtle analog film grain, and **2D
square-dot halftone waves**:

1. **Two mainlines (`--style`)**
   - `quadtree` (**Mainline C**, default): 70s `24→12→6px` recursive quadtree
     punch-card square cascade (`scripts/blog-cover/gen-quadtree.mjs`).
   - `crt-bayer` (**Mainline A**): Retro CRT `9×9px` monospace square grid with
     `8×8` Bayer ordered-dither waves (`scripts/blog-cover/gen-crt-bayer.mjs`).
2. **Category base-color palettes (`--palette`)**
   Differentiate post types by base palette:
   - `announcement` (`fjord-slate`) — Hya fjord petrol cyan-blue; or `system`
     (`nothing-graphite`) — industrial titanium graphite with signal-red
     calibration squares for flagship runtime milestones.
   - `engineering` (`phosphor-sage`) — VFD phosphor sage green for architecture
     and systems deep dives.
   - `release` (`terracotta-amber`) — warm sunset terracotta amber for version
     releases.
   - `research` (`twilight-mauve`) — twilight aubergine mauve for benchmarks and
     evaluations.
   - `security` (`solar-ochre`) — burnished solar ochre for advisories and
     operational notes.
3. **Top-left brand & typography invariants**
   - All brand and text elements sit strictly at **Top-Left** across **both**
     `quadtree` and `crt-bayer`.
   - Render the official `[Hya Icon + Hya]` cat-ear shield + square-dot wordmark
     lockup at top-left. **Never** add category/date badge cards or pills onto
     the cover image.
   - Keep the default bundled **T3** typography (`Chakra Petch` SemiBold `84px`
     headline + `Geist Mono` Medium `28px` subtitle, loaded in-process from
     `scripts/blog-cover/fonts/` via CoreText without global font installation)
     so titles remain legible on small mobile cards.
   - **Never** add quiet-box masks or cutouts behind text: square halftone dots
     must flow uninterrupted edge-to-edge underneath the overprinted typography.

## Generating a cover

Run on macOS (`node` + `/usr/bin/osascript` CoreText compositor):

```sh
# Mainline C (default: quadtree)
node scripts/blog-cover/generate.mjs \
  --style quadtree \
  --palette engineering \
  --title "Inside the Event-Sourced Kernel" \
  --subtitle "Three primitives for long-horizon coding · 架构深潜" \
  --seed hya-kernel-01 \
  --out public/assets/blog/event-sourced-kernel.png

# Mainline A (crt-bayer)
node scripts/blog-cover/generate.mjs \
  --style crt-bayer \
  --palette release \
  --title "Hya v0.70 Release" \
  --subtitle "Native ABI v3 & isolated swarm worktrees" \
  --seed hya-v0-70 \
  --out public/assets/blog/hya-v0-70.png
```

When exploring multiple `--seed` candidates, write drafts to a temporary
directory (`--out /tmp/...`) rather than bulk-writing scratch PNGs into the
repository checkout, and copy only the chosen PNG to `public/assets/blog/`.

## Publishing a blog post

1. Generate `public/assets/blog/<slug>.png` (`1200×720`) with `generate.mjs`.
2. Create `public/blog/<slug>/index.html` with bilingual `<span data-en>` /
   `<span data-zh>` copy, matching light/dark theme bootstrap, `og:image` /
   `twitter:image` metadata, and active `Blog` header navigation.
3. Add the post to `public/blog/index.html` (promote to `.blog-featured` when
   flagship, and prepend to `.blog-ledger-section` with matching
   `data-category`).
4. Verify static assets, anchors, and site assembly checks:
   ```sh
   python3 .github/scripts/check_web.py
   node --test docs/site/test/*.test.mjs
   ```
