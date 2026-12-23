# Brand images

Each image exists exactly once in the repository. `tests/repository/test_images.py` fails if two
tracked image files have identical bytes, so link to the existing file instead of copying it.

| File | Size | Used by |
| --- | --- | --- |
| `assets/wisp-banner-fusion.gif` | 1000 × 250 | Animated GitHub README banner with custom lettering and an eight-second Pearl + Mist loop |
| `assets/wisp-banner-fusion.png` | 1000 × 250 | First frame of the animation for readers who prefer reduced motion |
| `assets/wisp-banner-v2.png` | 2400 × 600 | README fallback, printable docs, and published PyPI releases |
| `assets/favicon.png` | 256 × 256 | Browser-tab icon and docs header logo |
| `assets/apple-touch-icon.png` | 180 × 180 | iOS home-screen icon linked by the Astro document layout |
| `assets/tui-ember-session-reference.png` | 2254 × 1236 | Reference screenshot of a TUI session in the Ember theme, which the synthetic captures were modeled on; nothing links it, and the banner script reads it |

Documentation UI captures live in [`docs/`](docs/README.md), with real-session screenshot provenance
and synthetic-fixture regeneration commands. Each master is stored once; Astro generates responsive
derivatives.

## Rules

- **Keep the Fusion still in sync with the GIF.** The approved GIF is the master. From the
  repository root, run `ffmpeg -i assets/wisp-banner-fusion.gif -frames:v 1 assets/wisp-banner-fusion.png`
  to refresh the reduced-motion frame.
- **Never rename or delete `wisp-banner-v2.png`.** Published READMEs since `0.1.0rc1` load
  it from `main` through `raw.githubusercontent.com`. The root README also uses it when a
  renderer ignores the `<picture>` sources.
- **Regenerate the fallback banner and icons together.** `site/scripts/render-banner.ts` reads the
  full-size Pearl + Mist dots and colors from the [Ember welcome frame](docs/README.md#regenerate).
  The icons use heavier dots to keep the flame legible at small sizes. The banner pairs the
  same mark with the bundled JetBrains Mono (600) wordmark and the reference session.
- **The docs use the static v2 banner.** Astro rewrites its `raw.githubusercontent.com` URL
  to the local asset endpoint. Do not add another tracked copy.
