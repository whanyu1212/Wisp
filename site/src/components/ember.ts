import { createTrails, createWordmark } from "./ember-art";

function sizeArtwork(
  mark: CanvasRenderingContext2D,
  trail: CanvasRenderingContext2D,
) {
  const width = mark.canvas.offsetWidth;
  const w = trail.canvas.offsetWidth,
    h = trail.canvas.offsetHeight;
  if (!width || !w || !h) return null;
  mark.canvas.width = Math.round(width * devicePixelRatio);
  mark.canvas.height = Math.round((mark.canvas.width * 230) / 630);
  const ratio = Math.min(devicePixelRatio, 2);
  trail.canvas.width = Math.round(w * ratio);
  trail.canvas.height = Math.round(h * ratio);
  trail.setTransform(ratio, 0, 0, ratio, 0, 0);
  return { width: w, height: h };
}

function animateEmber(
  mark: CanvasRenderingContext2D,
  trail: CanvasRenderingContext2D,
  toggle: HTMLButtonElement,
) {
  const drawMark = createWordmark(mark, mark.canvas.dataset.frame!);
  const motion = matchMedia("(prefers-reduced-motion: reduce)");
  let paused = motion.matches;
  let visible = false;
  let phase = 0;
  let last = 0;
  let request: number | undefined;
  let light: boolean;
  let drawTrails: ((phase: number) => void) | undefined;

  function draw() {
    if (!drawTrails) return;
    drawMark(phase, light);
    drawTrails(phase);
  }

  function refresh() {
    const size = sizeArtwork(mark, trail);
    if (!size) return;
    light = getComputedStyle(document.documentElement).colorScheme === "light";
    drawTrails = createTrails(trail, size.width, size.height, light);
    draw();
    mark.canvas.classList.add("ready");
  }

  function tick(now: number) {
    // The full sweep takes eight seconds, sampled at about 20 fps.
    const elapsed = now - last;
    if (elapsed >= 48) {
      phase =
        (phase + (2 * Math.PI * Math.min(elapsed, 100)) / 8000) % (2 * Math.PI);
      last = now;
      draw();
    }
    request = requestAnimationFrame(tick);
  }

  function sync() {
    if (request !== undefined) cancelAnimationFrame(request);
    if (visible && !paused && !document.hidden) {
      last = performance.now();
      request = requestAnimationFrame(tick);
    }
    toggle.textContent = paused ? "Play" : "Pause";
    toggle.setAttribute(
      "aria-label",
      paused ? "Play animation" : "Pause animation",
    );
    toggle.setAttribute("aria-pressed", String(paused));
  }
  refresh();
  sync();
  toggle.hidden = false;
  toggle.addEventListener("click", () => {
    paused = !paused;
    sync();
  });
  motion.addEventListener("change", (event) => {
    paused = event.matches;
    sync();
  });
  document.addEventListener("visibilitychange", sync);
  document.addEventListener("wisp-theme", refresh);
  const resize = new ResizeObserver(refresh);
  resize.observe(trail.canvas);
  resize.observe(mark.canvas);
  new IntersectionObserver(([entry]) => {
    visible = entry.isIntersecting;
    sync();
  }).observe(trail.canvas);
}

const mark = document
  .querySelector<HTMLCanvasElement>(".ember-mark")
  ?.getContext("2d");
const trail = document
  .querySelector<HTMLCanvasElement>(".ember-trail")
  ?.getContext("2d");
const toggle = document.querySelector<HTMLButtonElement>(".stage-toggle");
if (mark && trail && toggle) animateEmber(mark, trail, toggle);
