import { brailleDots } from "../../scripts/braille";

type Context = CanvasRenderingContext2D;
const { sin, cos, PI } = Math;
const turn = 2 * PI;
const copper = "255,118,45";
const gold = "255,201,121";

// Preserve the row-by-row compositing order within each Braille cell.
const rows = [...brailleDots.entries()].sort(
  ([, [x, y]], [, [u, v]]) => y - v || x - u,
);

// Custom lowercase lettering in the same coordinates as the Fusion banner.
const lettering = new Path2D(
  "M4 2 Q20 0 21 16 L29 70 C32 90 47 84 53 59 L67 7 Q68 3 74 3 L80 3 L91 68 C95 91 110 82 116 57 C122 33 113 15 130 4 L137 0 C133 17 138 36 128 63 C114 104 82 105 77 76 L70 35 L59 72 C49 103 21 102 16 77 Z " +
    "M155 9 Q161 3 173 3 L173 70 Q173 82 184 82 L193 81 Q190 94 174 94 Q157 94 157 73 L157 20 Z " +
    "M273 17 C257 4 224 6 224 25 C224 42 280 30 280 65 C280 97 229 103 207 82 L213 69 C230 88 264 84 264 67 C264 48 209 60 209 27 C209 1 246 -9 274 8 Z " +
    "M301 9 Q307 3 317 3 L317 17 C341 -16 388 0 388 46 C388 89 345 109 317 82 L317 111 Q317 128 300 133 Q302 120 302 106 L302 24 Z " +
    "M317 49 C317 96 372 92 372 47 C372 0 317 1 317 49 Z",
);

// Ember colors keyed by the shade strip in startup_logo/pearl.rs.
const shades: Record<string, string> = {
  "0": "452c24",
  "1": "55342b",
  "2": "653d31",
  "3": "754638",
  "4": "864f3e",
  "5": "965745",
  "6": "a6604b",
  "7": "b66952",
  "8": "c67258",
  "9": "d77b5f",
  a: "e78365",
  b: "f58c6c",
  c: "f6926f",
  d: "f79772",
  e: "f79c76",
  f: "f8a279",
  g: "f9a77c",
  h: "f9ad80",
  i: "fab283",
  j: "fbb789",
  k: "fcbd8f",
  l: "fdc296",
  m: "fdc79c",
  n: "fecda2",
  o: "ffd2a8",
  p: "fed5ae",
  q: "fcd7b5",
  x: "efece8",
};

function flameDots(frame: string, light: boolean) {
  const dots = [];
  for (const [row, line] of frame.split("\n").entries()) {
    const [cells, tones] = line.split(" ");
    for (const [column, cell] of Array.from(cells).entries()) {
      const mask = cell.charCodeAt(0) - 0x2800;
      if (!mask) continue;
      const ink = Number.parseInt(shades[tones[column]], 16);
      const r = ink >> 16,
        g = (ink >> 8) & 255,
        b = ink & 255;
      const color = light
        ? `rgb(${Math.round((r + 154) / 2)},${Math.round((g + 53) / 2)},${Math.round((b + 14) / 2)})`
        : "#" + shades[tones[column]];
      const radius =
        (197 / 64) * 0.44 * (0.67 + 0.33 * Math.min(1, (r + g + b) / 590));
      for (const [bit, [dx, dy]] of rows) {
        if (mask & (1 << bit))
          dots.push({
            x: column * 2 + dx - 33.5,
            y: row * 4 + dy - 31.5,
            color,
            radius,
          });
      }
    }
  }
  return dots;
}

function dot(
  ctx: Context,
  x: number,
  y: number,
  radius: number,
  fill: string | CanvasGradient,
) {
  ctx.fillStyle = fill;
  ctx.beginPath();
  ctx.arc(x, y, radius, 0, turn);
  ctx.fill();
}

function glow(
  ctx: Context,
  light: boolean,
  x: number,
  y: number,
  w: number,
  h: number,
  color: string,
  opacity: number,
) {
  ctx.save();
  if (!light) ctx.globalCompositeOperation = "lighter";
  ctx.translate(x, y);
  ctx.scale(w, h);
  const gradient = ctx.createRadialGradient(0, 0, 0, 0, 0, 1);
  for (const [at, alpha] of [
    [0, 1],
    [0.17, 0.68],
    [0.43, 0.28],
    [0.72, 0.07],
    [1, 0],
  ]) {
    gradient.addColorStop(at, `rgba(${color},${alpha * opacity})`);
  }
  ctx.fillStyle = gradient;
  ctx.fillRect(-1, -1, 2, 2);
  ctx.restore();
}

function drawFlame(
  ctx: Context,
  light: boolean,
  dots: ReturnType<typeof flameDots>,
  phase: number,
  pulse: number,
) {
  const step = 197 / 64;
  glow(ctx, light, 394, 170, 149, 145, copper, 0.115 + 0.085 * pulse);
  glow(ctx, light, 394, 170, 61, 61, copper, 0.21 + 0.26 * pulse);
  for (const { x, y, color, radius } of dots) {
    const tip = Math.max(0, (-y - 6) / 24) ** 2;
    const shimmer = sin(y * 0.22 + x * 0.091 + 2 * phase);
    const dx = 394 + x * step + tip * (3.8 * sin(phase) + 1.5 * sin(3 * phase));
    const dy = 150 + y * step + tip * 2.2 * cos(phase);
    ctx.globalAlpha = 0.92 + 0.08 * shimmer;
    dot(ctx, dx, dy, radius * (1 + 0.058 * shimmer), color);
  }
  ctx.globalAlpha = 1;
  for (let i = 0; i < 34; i++) {
    const age = (phase / turn + i * 0.618) % 1;
    const theta = i * 2.39 + 0.36 * age;
    const distance = 24 + age * 20;
    const fade = sin(age * PI);
    dot(
      ctx,
      394 + cos(theta) * distance,
      170 + sin(theta) * distance * 0.91 - 7 * age,
      0.65 + 1.22 * fade,
      `rgba(${gold},${fade ** 2 * 0.57})`,
    );
  }
  const radius = 18 + 2.3 * pulse;
  glow(ctx, light, 394, 170, 31, 31, gold, 0.46 + 0.38 * pulse);
  const sx = 388 + 5 * sin(phase),
    sy = 163 + 3 * cos(phase);
  const pearl = ctx.createRadialGradient(sx, sy, 0, 394, 170, radius);
  pearl.addColorStop(0, "#fffef8");
  pearl.addColorStop(0.32, "#fff1c9f5");
  pearl.addColorStop(0.61, "#ffc482aa");
  pearl.addColorStop(0.87, "#ff843f33");
  pearl.addColorStop(1, "#ffcf927a");
  dot(ctx, 394, 170, radius, pearl);
  glow(ctx, light, sx, sy, 9, 8, "255,241,196", 0.88);
}

function drawLetters(
  ctx: Context,
  light: boolean,
  phase: number,
  pulse: number,
) {
  ctx.translate(526, 104);
  const ink = ctx.createLinearGradient(0, 0, 0, 134);
  ink.addColorStop(0, light ? "#281e18" : "#fff9ed");
  ink.addColorStop(1, light ? "#673117" : "#ffcd9a");
  ctx.fillStyle = ink;
  ctx.fill(lettering, "evenodd");
  glow(ctx, light, 165, -27, 48, 48, copper, 0.21 + 0.34 * pulse);
  const pearl = ctx.createRadialGradient(
    161 + 2 * sin(phase),
    -31,
    0,
    165,
    -27,
    12,
  );
  pearl.addColorStop(0, "#fffce9");
  pearl.addColorStop(0.42, light ? "#ffbc5d" : "#ffca88");
  pearl.addColorStop(1, light ? "#c3490a" : "#ff8240");
  dot(ctx, 165, -27, 12, pearl);
}

function layer(width: number, height: number) {
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  return canvas.getContext("2d")!;
}

// Reduce the 2x master in half-size steps to avoid moiré on the Braille grid.
export function createWordmark(out: Context, frame: string) {
  const art = layer(1260, 460);
  const levels = [layer(630, 230), layer(315, 115)];
  const day = flameDots(frame, true),
    night = flameDots(frame, false);
  return (phase: number, light: boolean) => {
    art.clearRect(0, 0, 1260, 460);
    art.save();
    art.setTransform(2, 0, 0, 2, -570, -70);
    const pulse = 0.5 + 0.5 * cos(2 * phase - 0.6);
    drawFlame(art, light, light ? day : night, phase, pulse);
    drawLetters(art, light, phase, pulse);
    art.restore();
    let source = art.canvas;
    const { width, height } = out.canvas;
    for (const next of levels) {
      const target = next.canvas;
      if (width > target.width * 1.2) break;
      next.clearRect(0, 0, target.width, target.height);
      next.drawImage(source, 0, 0, target.width, target.height);
      source = target;
    }
    out.clearRect(0, 0, width, height);
    out.imageSmoothingQuality = "high";
    out.drawImage(source, 0, 0, width, height);
  };
}

function trailLayout(width: number, height: number, light: boolean) {
  const small = width <= 680;
  const top = height * (small ? 0.25 : 0.29);
  const amplitude = small ? 32 : height * 0.148;
  const extent = width * (small ? 0.18 : 0.366);
  const color = light ? "181,70,8" : "255,167,83";
  const tint = light ? "210,92,20" : "255,202,135";
  const fade = 0.91 * (light ? 0.84 : 1);
  return { top, amplitude, extent, color, tint, fade };
}

function placeParticles(
  ctx: Context,
  width: number,
  layout: ReturnType<typeof trailLayout>,
) {
  const { top, extent, color, tint, fade } = layout;
  let seed = 979;
  function random() {
    seed = (Math.imul(1664525, seed) + 1013904223) >>> 0;
    return seed / 4294967296;
  }
  const scatter = () => random() + random() + random() + random() - 2;
  const waves = [0, 1].map((side) => {
    const point = (u: number) => (side ? width - u * extent : u * extent);
    const stroke = ctx.createLinearGradient(point(0), 0, point(1), 0);
    stroke.addColorStop(0, `rgba(${color},${0.075 * fade})`);
    stroke.addColorStop(0.65, `rgba(${color},${0.03 * fade})`);
    stroke.addColorStop(1, `rgba(${color},0)`);
    const particles = [];
    for (let row = -23; row <= 23; row++) {
      const t = row / 17;
      for (let i = 0; i <= extent; i += 4.1) {
        const u = i / extent,
          chance = random();
        const density = (1 - u ** 1.7) * Math.exp(-t * t * 2.5);
        if (chance > density * 0.87 + 0.08) continue;
        particles.push({
          u,
          t,
          density,
          x: point(u) + scatter() * t * t * 9,
          dy: scatter() * t * t * 11,
          brightness: random() * 0.16,
          ink: chance > 0.5 ? tint : color,
        });
      }
    }
    return { side, point, stroke, particles };
  });
  const sparks = Array.from({ length: Math.ceil(width * 0.35) }, () => ({
    x: random() * width,
    y: top + scatter() * 120,
    r: random() ** 4,
  }));
  return { waves, sparks };
}

// Seed the field once per size so only the phase changes between frames.
export function createTrails(
  ctx: Context,
  width: number,
  height: number,
  light: boolean,
) {
  const layout = trailLayout(width, height, light);
  const { top, amplitude, extent, fade, tint } = layout;
  const { waves, sparks } = placeParticles(ctx, width, layout);
  return (phase: number) => {
    ctx.clearRect(0, 0, width, height);
    for (const { side, point, stroke, particles } of waves) {
      const angle = side * 2.3 + phase;
      const slope = side ? -1 : 1;
      const curve = (u: number, v: number) =>
        top +
        amplitude *
          (slope *
            (0.84 * cos(u * 4.2 + 0.4 + 0.22 * sin(angle)) +
              0.21 * sin(8 * u - 0.35 * sin(angle))) +
            v * (0.84 + 0.6 * sin(u * 6 + side * 3 + 0.38 * sin(phase))));
      glow(
        ctx,
        light,
        point(0.16),
        curve(0.16, 0),
        extent * 0.88,
        95,
        copper,
        0.16 * fade,
      );
      ctx.strokeStyle = stroke;
      ctx.lineWidth = 0.68;
      for (let j = -9; j <= 9; j++) {
        ctx.beginPath();
        for (let k = 0; k <= 96; k++) {
          const u = k / 96;
          ctx.lineTo(
            point(u),
            curve(u, j / 27 + 0.18 * sin(u * 6 + j * 0.04 + phase)),
          );
        }
        ctx.stroke();
      }
      for (const { u, t, density, x, dy, brightness, ink } of particles) {
        const alpha =
          fade *
          density *
          (0.6 + 0.32 * cos(t * 4 - u * 8 + angle) + brightness);
        dot(
          ctx,
          x,
          curve(u, t) + dy,
          0.48 + 1.04 * density,
          `rgba(${ink},${alpha})`,
        );
      }
    }
    sparks.forEach(({ x, y, r }, i) => {
      const angle = phase + i * 2.35;
      const edge = Math.min(1, Math.abs(x / width - 0.5) * 3.2);
      const gain = (0.15 + 0.42 * r) * (0.7 + 0.3 * sin(2 * angle)) * edge;
      const dx = x + 5 * cos(angle),
        dy = y + 10 * sin(angle);
      if (r > 0.8) glow(ctx, light, dx, dy, 8, 8, copper, gain * 0.48);
      dot(ctx, dx, dy, 0.4 + r * 1.16, `rgba(${tint},${gain})`);
    });
  };
}
