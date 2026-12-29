# Ferrosa branding assets

This directory holds the Discord/community identity assets for Ferrosa Memory.

The mark preserves the parent Ferrosa grammar — periodic-table frame, orbital system, serif chemistry monogram — while changing color, symbol, and secondary motif so it stays visually distinct.

## Brand guide

`brand.html` is the full Ferrosa Memory brand guide — logo, favicon, color palette, typography, voice & tone, logo usage, and naming. Open it in a browser. It mirrors the base Ferrosa brand guide with the blued-steel Memory palette.

| Asset | Use |
|---|---|
| `brand.html` | The brand guide. Single self-contained HTML page. |
| `logo.svg` | Full logo with wordmark + tagline (460×120). |
| `logo-icon.svg` | Icon mark only (100×100) — avatars, badges. |
| `favicon.svg` | Compact `Fm` mark for 16–64px. Embedded inline by the viz UI. |

**Palette (blued steel):** Electric Cyan `#7ee7ff`, Core Blue `#348cff`, Blued Steel `#516d92`, Pale Cyan `#d7fbff`, Deep Field `#05070c` / `#09111f`. Semantic: Verdigris `#6bc9a0`, Amber `#f4a261`, Rust Red `#e25b5b`.

## Ferrosa Memory Discord logo

Ferrosa Memory uses an electric blued-steel treatment: `Fm / 100`, memory graph paths, and cool blue/cyan tones.

| Asset | Use |
|---|---|
| `ferrosa-memory-discord-logo.svg` | Source vector asset. Use this for future edits and exports. |
| `ferrosa-memory-discord-logo-1024.png` | Primary Discord server/avatar upload asset. |
| `ferrosa-memory-discord-logo-512.png` | Smaller raster export for docs, previews, and integrations. |
| `ferrosa-memory-discord-logo-preview.png` | Review sheet showing square and circular Discord crops. |
| `render-ferrosa-memory-logo.mjs` | Rebuild script for PNG exports from the SVG source. |

### Memory visual notes

- **Family resemblance:** periodic-table frame, orbital system, serif chemistry monogram.
- **Distinct Memory treatment:** electric blued steel instead of terracotta/copper, memory graph paths/nodes, `Fm` rather than `Fe`.
- **Primary palette:**
  - Electric cyan: `#7ee7ff`
  - Core blue: `#348cff`
  - Blued steel: `#516d92`
  - Deep field: `#05070c` / `#09111f`
- **Discord guidance:** use `ferrosa-memory-discord-logo-1024.png`; the composition is inset for Discord's circular crop.

## Rebuild

From the `ferrosa-memory` repo root:

```bash
node docs/brand/render-ferrosa-memory-logo.mjs
```

These regenerate the 1024px, 512px, and preview PNGs from the SVG source.
