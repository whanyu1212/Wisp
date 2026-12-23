// Render the README banner and site icons from the same full-size TUI frame.
// Usage: node --import tsx scripts/render-banner.ts /tmp/wisp-docs-captures
import { readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { chromium } from "@playwright/test";
import { repoRoot } from "../src/content/paths.ts";
import { brailleDots, welcomeFrame } from "./braille.ts";

const input = process.argv[2];
if (!input)
  throw new Error("Pass the directory from capture_conversation_screens");

const welcome = JSON.parse(
  readFileSync(join(input, `${welcomeFrame}.json`), "utf8"),
) as { width: number; cells: { text: string; fg: string; bg: string }[] };

// Work in dot coordinates so a tiny icon can use heavier dots than the banner.
const dots = welcome.cells.flatMap((cell, index) => {
  const mask = (cell.text.codePointAt(0) ?? 0) - 0x2800;
  if (mask <= 0 || mask > 255) return [];
  return brailleDots.flatMap(([column, row], bit) =>
    mask & (1 << bit)
      ? [
          {
            x: (index % welcome.width) * 2 + column,
            y: Math.floor(index / welcome.width) * 4 + row,
            color: cell.fg,
          },
        ]
      : [],
  );
});
if (!dots.length) throw new Error("The welcome capture has no Braille logo");
const xs = dots.map((dot) => dot.x);
const ys = dots.map((dot) => dot.y);
const left = Math.min(...xs);
const top = Math.min(...ys);
const mark = {
  width: Math.max(...xs) - left + 1,
  height: Math.max(...ys) - top + 1,
  dots: dots.map(({ x, y, color }) => ({
    x: x - left + 0.5,
    y: y - top + 0.5,
    color,
  })),
  background: welcome.cells[0].bg,
};

const dataUrl = (path: string, type: string) =>
  `data:${type};base64,${readFileSync(path).toString("base64")}`;
const fontFiles = join(
  dirname(createRequire(import.meta.url).resolve("@fontsource/jetbrains-mono")),
  "files",
);
const mono = dataUrl(
  join(fontFiles, "jetbrains-mono-latin-400-normal.woff2"),
  "font/woff2",
);
const wordmarkMono = dataUrl(
  join(fontFiles, "jetbrains-mono-latin-600-normal.woff2"),
  "font/woff2",
);
const logoRightEdge = 76 + Math.round(220 * (mark.width / mark.height));
const windowLeftEdge = 758 + 14;
// A real session screenshot.
const screenshotImage = dataUrl(
  join(repoRoot, "assets/tui-ember-session-reference.png"),
  "image/png",
);
// The terminal's own pixels inside the screenshot, without the macOS chrome,
// which the banner redraws as its own title bar.
const screenshot = { width: 2254, height: 1236 };
const terminal = { x: 12, y: 66, width: 2226, height: 1152 };
const screenWidth = 412;
const screenScale = screenWidth / terminal.width;
const screenHeight = Math.round(terminal.height * screenScale);

// Ember palette from rust/wisp-tui/src/theme_catalog.json.
const html = `<!doctype html>
<style>
  @font-face { font-family: "Banner Mono"; src: url(${mono}) format("woff2"); font-weight: 400; }
  @font-face { font-family: "Banner Mono"; src: url(${wordmarkMono}) format("woff2"); font-weight: 600; }
  html, body { margin: 0; }
  body {
    width: 1200px; height: 300px; overflow: hidden; position: relative;
    background:
      radial-gradient(420px 260px at 120px 150px, #fab28322, transparent 70%),
      radial-gradient(520px 320px at 1060px 40px, #f58b6b1c, transparent 70%),
      #100f0f;
    color: #eeeeee;
  }
  .logo {
    position: absolute; left: 76px; top: 40px; height: 220px;
  }
  .copy {
    position: absolute; left: ${logoRightEdge}px; width: ${windowLeftEdge - logoRightEdge}px;
    top: 0; height: 300px; display: flex; align-items: center; justify-content: center;
  }
  h1 {
    margin: 0 0 6px; padding: 0.14em 0.08em;
    font: 600 86px/1 "Banner Mono", monospace; letter-spacing: -0.04em;
    -webkit-font-smoothing: antialiased;
    background: linear-gradient(180deg, #ffd4b4 0%, #fab283 58%, #e48c62 100%);
    -webkit-background-clip: text; color: transparent;
    filter: drop-shadow(0 0 26px rgba(250, 178, 131, 0.2));
  }
  /* The terminal floats in a gentle perspective tilt, as in the promo video. */
  .stage { position: absolute; left: 758px; top: 0; width: 442px; height: 300px; perspective: 1300px; }
  .orbit {
    position: absolute; left: -12px; top: 92px; width: 470px; height: 140px;
    border: 1px solid #fab28326; border-radius: 50%; transform: rotate(-9deg);
  }
  .orbit::after {
    content: ""; position: absolute; left: 34px; top: 104px; width: 6px; height: 6px;
    border-radius: 50%; background: #fab283; box-shadow: 0 0 10px 3px #fab28388;
  }
  .window {
    position: absolute; left: 14px; top: 34px; width: ${screenWidth}px;
    border: 1px solid #4a4440; border-radius: 10px; overflow: hidden;
    background: #100f0f; transform-origin: 50% 50%;
    transform: rotateY(-14deg) rotateX(5deg) rotateZ(-1.5deg);
    box-shadow: 0 0 0 1px #00000088, 0 24px 60px -12px #000000ee,
      0 0 70px -18px #fab28355;
  }
  .bar {
    display: flex; align-items: center; gap: 6px; height: 22px; padding: 0 10px;
    background: #1c1b1a; border-bottom: 1px solid #2c2a28;
    font: 10px/1 "Banner Mono", monospace; color: #8f8a85;
  }
  .bar i { width: 8px; height: 8px; border-radius: 50%; }
  .bar b { margin-left: 8px; font-weight: 400; }
  .screen { position: relative; height: ${screenHeight}px; overflow: hidden; }
  .screen img {
    position: absolute; width: ${screenshot.width * screenScale}px;
    left: ${-terminal.x * screenScale}px; top: ${-terminal.y * screenScale}px;
  }
  /* A soft sheen across the glass keeps the tilt from reading as flat. */
  .screen::after {
    content: ""; position: absolute; inset: 0;
    background: linear-gradient(115deg, #ffffff0d, transparent 40%);
  }
</style>
<canvas class="logo"></canvas>
<div class="copy">
  <h1>wisp</h1>
</div>
<div class="stage">
  <div class="orbit"></div>
  <div class="window">
    <div class="bar">
      <i style="background:#ff5f57"></i><i style="background:#febc2e"></i><i style="background:#28c840"></i>
      <b>wisp — ~/Wisp</b>
    </div>
    <div class="screen"><img src="${screenshotImage}" alt=""></div>
  </div>
</div>`;

const browser = await chromium.launch({
  channel: process.env.PLAYWRIGHT_CHANNEL,
});
try {
  const page = await browser.newPage({
    viewport: { width: 1200, height: 300 },
    deviceScaleFactor: 2,
  });
  await page.setContent(html, { waitUntil: "load" });
  // Keep the icon strokes legible even at browser-tab size. The larger
  // banner has enough room to leave daylight between the Braille dots.
  for (const target of [
    { file: "favicon.png", size: 256, inset: 12 },
    { file: "apple-touch-icon.png", size: 180, inset: 15 },
    { file: null, size: 0, inset: 0 },
  ]) {
    const png = await page.evaluate(
      ({ mark, target }) => {
        const canvas = target.file
          ? document.createElement("canvas")
          : document.querySelector("canvas")!;
        const { size, inset } = target;
        canvas.width = size || mark.width * 12;
        canvas.height = size || mark.height * 12;
        const ctx = canvas.getContext("2d")!;
        if (size) {
          ctx.fillStyle = mark.background;
          ctx.fillRect(0, 0, size, size);
        }
        const pitch = size
          ? (size - 2 * inset) / Math.max(mark.width, mark.height)
          : 12;
        ctx.translate(
          (canvas.width - mark.width * pitch) / 2,
          (canvas.height - mark.height * pitch) / 2,
        );
        ctx.scale(pitch, pitch);
        for (const { x, y, color } of mark.dots) {
          ctx.fillStyle = color;
          ctx.beginPath();
          ctx.arc(x, y, size ? 0.54 : 0.34, 0, 2 * Math.PI);
          ctx.fill();
        }
        return size ? canvas.toDataURL("image/png").split(",")[1] : null;
      },
      { mark, target },
    );
    if (target.file && png) {
      writeFileSync(
        join(repoRoot, "assets", target.file),
        Buffer.from(png, "base64"),
      );
    }
  }
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({ path: join(repoRoot, "assets/wisp-banner-v2.png") });
} finally {
  await browser.close();
}
