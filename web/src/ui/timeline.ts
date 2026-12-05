// Canvas timeline: time ruler, one waveform lane per track, a moving
// playhead, hover readout, and click/drag to seek.
//
// Waveforms and the ruler are drawn once into an offscreen layer (redrawn
// only when tracks or the size change). Each animation frame just copies
// that layer and draws the playhead on top.

import { PEAK_BUCKET } from "../audio/loader";

export const RULER_H = 28;
export const LANE_H = 76;

export interface Lane {
  name: string;
  status: "loading" | "ready" | "error" | "recording";
  /** Interleaved min/max per PEAK_BUCKET frames (may be longer than needed
   *  while recording; only `frames` worth is drawn). */
  peaks?: Float32Array;
  frames?: number;
  /** Timeline frame of the first sample (recorded takes); default 0. */
  start?: number;
  error?: string;
}

export const RECORD_COLOR = "#ef4444";

const COLORS = ["#4f8cff", "#34d399", "#f59e0b", "#e879f9", "#22d3ee", "#f87171", "#a3e635", "#fb923c"];
export const laneColor = (i: number) => COLORS[i % COLORS.length];

/** Shown when nothing is loaded yet, so the ruler still makes sense. */
const EMPTY_SECONDS = 10;

export class Timeline {
  private readonly canvas: HTMLCanvasElement;
  private readonly g: CanvasRenderingContext2D;
  private readonly layer = document.createElement("canvas");
  private readonly sampleRate: number;
  private readonly onSeek: (frame: number) => void;

  private lanes: Lane[] = [];
  private durationFrames = 0;
  private width = 0; // CSS px
  private height = 0;
  private dpr = 1;
  private dirty = true;

  // Last playhead report from the worklet, used to interpolate between the
  // ~30 reports per second for smooth 60 fps motion.
  private reported = { frame: 0, playing: false, at: 0 };
  private hoverX: number | null = null;
  private dragging = false;

  constructor(canvas: HTMLCanvasElement, sampleRate: number, onSeek: (frame: number) => void) {
    this.canvas = canvas;
    this.g = canvas.getContext("2d")!;
    this.sampleRate = sampleRate;
    this.onSeek = onSeek;

    new ResizeObserver(() => this.resize()).observe(canvas.parentElement!);
    canvas.addEventListener("pointerdown", (e) => {
      if (e.button !== 0 || this.durationFrames === 0 || this.locked) return;
      this.dragging = true;
      canvas.setPointerCapture(e.pointerId);
      this.seekTo(e.offsetX);
    });
    canvas.addEventListener("pointermove", (e) => {
      this.hoverX = e.offsetX;
      if (this.dragging) this.seekTo(e.offsetX);
    });
    const endDrag = () => (this.dragging = false);
    canvas.addEventListener("pointerup", endDrag);
    canvas.addEventListener("pointercancel", endDrag);
    canvas.addEventListener("pointerleave", () => (this.hoverX = null));

    const tick = () => {
      this.draw();
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  }

  setLanes(lanes: Lane[], durationFrames: number) {
    this.lanes = lanes;
    this.durationFrames = durationFrames;
    this.resize();
  }

  /** Redraw waveforms (e.g. a take growing while recording). */
  invalidate(durationFrames = this.durationFrames) {
    this.durationFrames = durationFrames;
    this.dirty = true;
  }

  /** Disable seeking (while recording). */
  locked = false;

  /** Called for every playhead message from the worklet. */
  setPlayhead(frame: number, playing: boolean) {
    this.reported = { frame, playing, at: performance.now() };
  }

  /** Best estimate of the frame being heard right now. */
  currentFrame(): number {
    const r = this.reported;
    if (!r.playing) return r.frame;
    // Extrapolate, but never more than ~3 report periods past the last one,
    // so a stalled worklet can't make the playhead run away.
    const ahead = Math.min(((performance.now() - r.at) / 1000) * this.sampleRate, this.sampleRate / 10);
    return r.frame + ahead;
  }

  // ------------------------------------------------------------- geometry

  private get viewFrames() {
    return this.durationFrames > 0 ? this.durationFrames : EMPTY_SECONDS * this.sampleRate;
  }

  private xToFrame(x: number) {
    return Math.round(Math.min(Math.max(x / this.width, 0), 1) * this.viewFrames);
  }

  private frameToX(frame: number) {
    return (frame / this.viewFrames) * this.width;
  }

  private seekTo(x: number) {
    const frame = Math.min(this.xToFrame(x), this.durationFrames);
    this.onSeek(frame);
    // Move the playhead immediately instead of waiting for the next report.
    this.reported = { ...this.reported, frame, at: performance.now() };
  }

  private resize() {
    const parent = this.canvas.parentElement!;
    this.width = Math.max(1, parent.clientWidth);
    this.height = RULER_H + Math.max(1, this.lanes.length) * LANE_H;
    this.dpr = window.devicePixelRatio || 1;
    for (const c of [this.canvas, this.layer]) {
      c.width = Math.round(this.width * this.dpr);
      c.height = Math.round(this.height * this.dpr);
    }
    this.canvas.style.height = `${this.height}px`;
    this.dirty = true;
  }

  // -------------------------------------------------------------- drawing

  private drawLayer() {
    const g = this.layer.getContext("2d")!;
    const { width: w, height: h, dpr } = this;
    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    g.clearRect(0, 0, w, h);

    // Lane backgrounds and separators.
    this.lanes.forEach((_, i) => {
      const y = RULER_H + i * LANE_H;
      g.fillStyle = i % 2 ? "#15181d" : "#181b21";
      g.fillRect(0, y, w, LANE_H);
      g.fillStyle = "#272c36";
      g.fillRect(0, y + LANE_H - 1, w, 1);
    });

    this.drawRuler(g);
    this.lanes.forEach((lane, i) => this.drawLane(g, lane, i));
    this.dirty = false;
  }

  private drawRuler(g: CanvasRenderingContext2D) {
    const { width: w, height: h } = this;
    g.fillStyle = "#101216";
    g.fillRect(0, 0, w, RULER_H);
    g.fillStyle = "#272c36";
    g.fillRect(0, RULER_H - 1, w, 1);

    const seconds = this.viewFrames / this.sampleRate;
    const steps = [0.1, 0.25, 0.5, 1, 2, 5, 10, 15, 30, 60, 120, 300, 600];
    const step = steps.find((s) => (s / seconds) * w >= 70) ?? 600;
    g.font = "11px ui-monospace, SFMono-Regular, Menlo, monospace";
    g.textBaseline = "middle";
    for (let t = 0; t <= seconds + 1e-9; t += step) {
      const x = Math.round((t / seconds) * w) + 0.5;
      g.fillStyle = "#3a4150";
      g.fillRect(x - 0.5, RULER_H - 8, 1, 7);
      g.fillStyle = "rgb(255 255 255 / 0.04)"; // faint grid line through the lanes
      g.fillRect(x - 0.5, RULER_H, 1, h - RULER_H);
      if (x < w - 30) {
        g.fillStyle = "#8b93a5";
        g.fillText(rulerLabel(t, step), x + 4, RULER_H / 2 - 2);
      }
    }
  }

  private drawLane(g: CanvasRenderingContext2D, lane: Lane, i: number) {
    const top = RULER_H + i * LANE_H;
    const mid = top + LANE_H / 2;
    const amp = LANE_H / 2 - 8;

    const drawable = lane.status === "ready" || lane.status === "recording";
    if (!drawable || !lane.peaks || !lane.frames) {
      g.font = "12px ui-sans-serif, system-ui, sans-serif";
      g.textBaseline = "middle";
      const text =
        lane.status === "error" ? (lane.error ?? "error")
        : lane.status === "recording" ? "● recording…"
        : "decoding…";
      g.fillStyle = lane.status === "loading" ? "#8b93a5" : "#f87171";
      g.fillText(text, 12, mid);
      return;
    }

    const color = lane.status === "recording" ? RECORD_COLOR : laneColor(i);
    const start = lane.start ?? 0;
    const startX = this.frameToX(start);
    const endX = this.frameToX(start + lane.frames);
    // Clip region: a subtle tinted block showing where the audio is.
    g.fillStyle = hexAlpha(color, lane.status === "recording" ? 0.16 : 0.08);
    g.fillRect(startX, top + 4, endX - startX, LANE_H - 9);
    g.fillStyle = hexAlpha(color, 0.6);
    g.fillRect(startX, top + 4, 1, LANE_H - 9); // clip start edge

    // One column per device pixel; each merges all buckets under it.
    const p = lane.peaks;
    const buckets = Math.min(p.length / 2, Math.ceil(lane.frames / PEAK_BUCKET));
    const c0 = Math.floor(startX * this.dpr);
    const cols = Math.ceil(endX * this.dpr);
    const framesPerCol = this.viewFrames / (this.width * this.dpr);
    g.fillStyle = color;
    for (let c = c0; c < cols; c++) {
      // Frame within the clip at this column.
      const f0 = c * framesPerCol - start;
      const f1 = (c + 1) * framesPerCol - start;
      if (f1 <= 0) continue;
      const b0 = Math.max(0, Math.floor(f0 / PEAK_BUCKET));
      const b1 = Math.min(buckets, Math.max(b0 + 1, Math.floor(f1 / PEAK_BUCKET)));
      let lo = 0, hi = 0;
      for (let b = b0; b < b1; b++) {
        if (p[2 * b] < lo) lo = p[2 * b];
        if (p[2 * b + 1] > hi) hi = p[2 * b + 1];
      }
      const y0 = mid - Math.min(hi, 1) * amp;
      const y1 = mid - Math.max(lo, -1) * amp;
      g.fillRect(c / this.dpr, y0, 1 / this.dpr, Math.max(y1 - y0, 1 / this.dpr));
    }
  }

  private draw() {
    if (this.dirty) this.drawLayer();
    const g = this.g;
    const { width: w, height: h, dpr } = this;
    g.setTransform(1, 0, 0, 1, 0, 0);
    g.clearRect(0, 0, this.canvas.width, this.canvas.height);
    g.drawImage(this.layer, 0, 0);
    g.setTransform(dpr, 0, 0, dpr, 0, 0);

    // Hover readout.
    if (this.hoverX !== null && !this.dragging) {
      const x = Math.round(this.hoverX) + 0.5;
      g.fillStyle = "rgb(255 255 255 / 0.25)";
      g.fillRect(x - 0.5, RULER_H, 1, h - RULER_H);
      const label = formatTime(this.xToFrame(this.hoverX) / this.sampleRate);
      drawTag(g, label, x, "#2a303b", "#e7e9ee", w);
    }

    // Playhead.
    const frame = Math.min(this.currentFrame(), this.viewFrames);
    const x = Math.round(this.frameToX(frame)) + 0.5;
    g.fillStyle = "#ffffff";
    g.fillRect(x - 0.5, 0, 1.5, h);
    g.beginPath();
    g.moveTo(x - 6, 0);
    g.lineTo(x + 6, 0);
    g.lineTo(x, 8);
    g.closePath();
    g.fill();
  }
}

// ---------------------------------------------------------------- helpers

export function formatTime(seconds: number): string {
  const m = Math.floor(seconds / 60);
  const s = seconds - m * 60;
  return `${m}:${s.toFixed(3).padStart(6, "0")}`;
}

function rulerLabel(t: number, step: number): string {
  const m = Math.floor(t / 60);
  const s = t - m * 60;
  const digits = step < 1 ? (step < 0.5 ? 2 : 1) : 0;
  return m > 0 ? `${m}:${s.toFixed(digits).padStart(digits ? 3 + digits : 2, "0")}` : `${s.toFixed(digits)}s`;
}

function drawTag(g: CanvasRenderingContext2D, text: string, x: number, bg: string, fg: string, w: number) {
  g.font = "11px ui-monospace, SFMono-Regular, Menlo, monospace";
  const tw = g.measureText(text).width + 10;
  const left = Math.min(Math.max(x - tw / 2, 0), w - tw);
  g.fillStyle = bg;
  g.fillRect(left, 4, tw, RULER_H - 10);
  g.fillStyle = fg;
  g.textBaseline = "middle";
  g.fillText(text, left + 5, 4 + (RULER_H - 10) / 2);
}

function hexAlpha(hex: string, a: number): string {
  const n = parseInt(hex.slice(1), 16);
  return `rgb(${n >> 16} ${(n >> 8) & 255} ${n & 255} / ${a})`;
}
