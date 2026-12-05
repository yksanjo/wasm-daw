// Tracks on a canvas timeline (waveforms, playhead, click/drag to seek), plus
// recording from the microphone into new tracks. Audio runs in the Rust
// engine inside an AudioWorklet.
import "./style.css";
import { EngineNode } from "./audio/engine-node";
import { computePeaks, decodeFile, initMainThreadWasm, PEAK_BUCKET } from "./audio/loader";
import { bounce, chooseSaveTarget, initBounceWorker, type BounceTrack } from "./audio/bounce";
import { correctPitch, initPitchWorker } from "./audio/pitch";
import { MAX_TRACKS, type CompressorSettings, type FromWorklet } from "./audio/protocol";
import { Recorder } from "./audio/recorder";
import { formatTime, laneColor, RECORD_COLOR, Timeline, type Lane } from "./ui/timeline";

interface TrackRow extends Lane {
  id: number;
  /** Engine track index, once loaded. */
  index?: number;
  channels?: number;
  resampledFrom?: number;
  recorded?: boolean;
  /** Fader position in dB (VOLUME_MIN_DB = silent). */
  volumeDb?: number;
  /** Main-thread copy of the original audio (pitch correction always starts
   *  from it, so re-applying never compounds, and Restore is exact). */
  source?: { left: Float32Array<ArrayBuffer>; right?: Float32Array<ArrayBuffer> };
  /** Main-thread copy of the pitch-corrected audio, while applied (export
   *  renders from it, so the file matches what you hear). */
  corrected?: { left: Float32Array<ArrayBuffer>; right?: Float32Array<ArrayBuffer> };
  fx: FxState;
}

interface EqBandState { freq: number; gainDb: number; q: number }
interface PitchState {
  root: number;
  scale: number;
  amount: number;
  retuneMs: number;
  /** Semitones of hysteresis before changing note. */
  noteHold: number;
  applied: boolean;
  busy: boolean;
  message: string;
}
interface FxState { eq: EqBandState[]; comp: CompressorSettings; pitch: PitchState }

/** Must match daw_engine::EQ_DEFAULTS. */
const EQ_BANDS = [
  { name: "Low", kind: "shelf", freq: 100, q: 0.7 },
  { name: "Low-mid", kind: "bell", freq: 400, q: 1 },
  { name: "High-mid", kind: "bell", freq: 2500, q: 1 },
  { name: "High", kind: "shelf", freq: 8000, q: 0.7 },
] as const;
/** Pitch-correction presets, from transparent to hard robotic tuning. */
const PITCH_PRESETS = [
  { name: "Natural", hint: "gentle, keeps vibrato", amount: 0.8, retuneMs: 60, noteHold: 0.1 },
  { name: "Tight", hint: "fast, polished pop", amount: 1, retuneMs: 12, noteHold: 0.1 },
  { name: "Hard", hint: "instant snap, stair-step jumps, robotic", amount: 1, retuneMs: 0, noteHold: 0.15 },
] as const;

// Speed slider is squared so the fast (robotic) end gets most of the travel.
const SPEED_MAX_MS = 200;
const speedToSlider = (ms: number) => Math.sqrt(ms / SPEED_MAX_MS) * 100;
const sliderToSpeed = (v: number) => Math.round(SPEED_MAX_MS * (v / 100) ** 2);
const fmtSpeed = (ms: number) => (ms === 0 ? "0 ms · robot" : `${ms} ms`);

const NOTE_NAMES = ["C", "C♯", "D", "E♭", "E", "F", "F♯", "G", "A♭", "A", "B♭", "B"];

const defaultFx = (): FxState => ({
  eq: EQ_BANDS.map((b) => ({ freq: b.freq, gainDb: 0, q: b.q })),
  comp: { enabled: false, thresholdDb: -18, ratio: 4, attackMs: 5, releaseMs: 120, makeupDb: 0 },
  pitch: { root: 0, scale: 0, amount: 1, retuneMs: 20, noteHold: 0.1, applied: false, busy: false, message: "" },
});

const fxActive = (fx: FxState) =>
  fx.eq.some((b) => b.gainDb !== 0) || fx.comp.enabled || fx.pitch.applied;

/** Fader range. +6 dB ≈ the engine's MAX_VOLUME (2.0); the bottom is -inf. */
const VOLUME_MIN_DB = -60;
const VOLUME_MAX_DB = 6;
const dbToGain = (db: number) => (db <= VOLUME_MIN_DB ? 0 : 10 ** (db / 20));
const formatDb = (db: number) =>
  db <= VOLUME_MIN_DB ? "-∞ dB" : `${db > 0 ? "+" : ""}${db.toFixed(1)} dB`;

/** Timeline position `frame` at AudioContext frame `contextFrame`. */
type ClockMap = { frame: number; contextFrame: number };

const $ = <T extends HTMLElement = HTMLElement>(id: string) =>
  document.getElementById(id) as T;

let ctx: AudioContext;
let engine: EngineNode;
let analyser: AnalyserNode;
let timeline: Timeline;
let recorder: Recorder | null = null;
const rows: TrackRow[] = [];
let nextId = 1;
let nextRequest = 1;
/** Track whose effects are shown in the FX panel. */
let selectedId: number | null = null;
let takeCount = 0;
let durationFrames = 0;
let playing = false;
let loadQueue: Promise<void> = Promise.resolve();

/** State of the take being recorded. */
let rec: null | {
  row: TrackRow;
  /** Engine clock mapping captured while recording (set by the first
   *  playhead report after playback is running). */
  map: ClockMap | null;
  firstContextFrame: number | null;
  /** Live waveform: grows as chunks arrive. */
  peaks: Float32Array;
  peakCount: number;
} = null;

const recordSettings = {
  /** User-adjustable extra offset, for devices that misreport latency. */
  offsetMs: Number(localStorage.getItem("daw.recOffsetMs") ?? 0) || 0,
  /** Dev/test override of the whole compensation, in frames. */
  fixedCompensationFrames: null as number | null,
};

// ------------------------------------------------------------------ setup

async function init() {
  ctx = new AudioContext({ latencyHint: "interactive" });
  engine = await EngineNode.create(ctx);
  initMainThreadWasm(engine.module);
  initPitchWorker(engine.module);
  initBounceWorker(engine.module);

  analyser = ctx.createAnalyser();
  analyser.fftSize = 2048;
  engine.node.connect(analyser).connect(ctx.destination);
  engine.on(onMessage);

  timeline = new Timeline($<HTMLCanvasElement>("timeline"), ctx.sampleRate, (frame) =>
    engine.send({ type: "seek", frame }),
  );

  // Browsers start audio suspended until the user interacts with the page.
  const resume = () => ctx.state !== "running" && ctx.resume();
  addEventListener("pointerdown", resume);
  addEventListener("keydown", resume);
  ctx.onstatechange = updateStatus;
  updateStatus();
  render();
  requestAnimationFrame(frameLoop);
  $<HTMLButtonElement>("record").disabled = false;

  // Dev-only handle for debugging and automated checks (stripped from builds).
  if (import.meta.env.DEV) {
    Object.assign(window, {
      __daw: {
        ctx, engine, analyser, rows, timeline, levelDb, recordSettings,
        getRecorder: async () => (recorder ??= await createRecorder()),
        compensationFrames,
      },
    });
  }
}

/** Current output RMS level in dBFS (-Infinity for digital silence). */
function levelDb(): number {
  const buf = new Float32Array(analyser.fftSize);
  analyser.getFloatTimeDomainData(buf);
  let sum = 0;
  for (const s of buf) sum += s * s;
  return 10 * Math.log10(sum / buf.length);
}

function updateStatus() {
  const el = $("status");
  if (ctx.state === "running") {
    el.textContent = `engine running · ${ctx.sampleRate} Hz`;
    el.className = "status ok";
  } else {
    el.textContent = "click anywhere to enable audio";
    el.className = "status warn";
  }
}

function flash(message: string) {
  const el = $("rec-message");
  el.textContent = message;
  el.hidden = !message;
}

// ---------------------------------------------------------------- loading

function addFiles(files: Iterable<File>) {
  for (const file of files) {
    const row: TrackRow = { id: nextId++, name: file.name, status: "loading", fx: defaultFx() };
    rows.push(row);
    // One file at a time keeps peak memory bounded.
    loadQueue = loadQueue.then(() => loadOne(row, file));
  }
  render();
}

async function loadOne(row: TrackRow, file: File) {
  try {
    checkTrackLimit();
    const t = await decodeFile(ctx, file);
    await commitTrack(row, t.left, t.right, 0);
    Object.assign(row, { channels: t.channels, resampledFrom: t.resampledFrom, peaks: t.peaks });
  } catch (e) {
    row.status = "error";
    row.error = errorText(e);
  }
  render();
}

function checkTrackLimit() {
  if (rows.filter((r) => r.status === "ready").length >= MAX_TRACKS) {
    throw new Error(`track limit (${MAX_TRACKS}) reached`);
  }
}

/** Hand samples to the engine (transferred) and mark the row ready. */
async function commitTrack(
  row: TrackRow,
  left: Float32Array<ArrayBuffer>,
  right: Float32Array<ArrayBuffer> | undefined,
  start: number,
) {
  const frames = left.length;
  // Keep an untouched copy for pitch correction before the buffers move.
  row.source = { left: left.slice(), right: right?.slice() };
  const reply = engine.next(
    (m): m is Extract<FromWorklet, { type: "trackAdded" | "trackError" }> =>
      (m.type === "trackAdded" || m.type === "trackError") && m.requestId === row.id,
  );
  const transfer = right ? [left.buffer, right.buffer] : [left.buffer];
  engine.send({ type: "addTrack", requestId: row.id, left, right, start }, transfer);
  const m = await reply;
  if (m.type === "trackError") throw new Error(m.message);
  Object.assign(row, { status: "ready", index: m.index, frames, start } satisfies Partial<TrackRow>);
  durationFrames = Math.max(durationFrames, start + frames);
}

function errorText(e: unknown): string {
  if (e instanceof DOMException && e.name === "EncodingError") {
    return "can't decode (unsupported format?)";
  }
  if (e instanceof DOMException && (e.name === "NotAllowedError" || e.name === "SecurityError")) {
    return "microphone access was blocked; allow it in the address bar and try again";
  }
  if (e instanceof DOMException && e.name === "NotFoundError") {
    return "no microphone found";
  }
  return e instanceof Error ? e.message : String(e);
}

// -------------------------------------------------------------- recording

async function createRecorder(): Promise<Recorder> {
  const r = await Recorder.create(ctx);
  r.onChunk = onRecordedChunk;
  return r;
}

/** Frames to shift a take earlier so it lines up with what the performer
 *  heard: output latency (engine → speakers) + input latency (mic → engine)
 *  + the user's manual offset. */
function compensationFrames(): number {
  if (recordSettings.fixedCompensationFrames !== null) return recordSettings.fixedCompensationFrames;
  return Math.round((autoLatencySeconds() + recordSettings.offsetMs / 1000) * ctx.sampleRate);
}

function autoLatencySeconds(): number {
  return ctx.baseLatency + (ctx.outputLatency || 0) + (recorder?.inputLatencySeconds ?? 0);
}

async function startRecording() {
  if (rec) return;
  flash("");
  try {
    if (ctx.state !== "running") await ctx.resume();
    checkTrackLimit();
    recorder ??= await createRecorder();
    // Dev/tests may have set another source; otherwise use the microphone.
    if (!recorder.hasSource) await recorder.useMicrophone();
  } catch (e) {
    flash(errorText(e));
    return;
  }

  takeCount++;
  const row: TrackRow = {
    id: nextId++,
    name: `Take ${takeCount}`,
    status: "recording",
    recorded: true,
    start: Math.round(timeline.currentFrame()),
    frames: 0,
    peaks: new Float32Array(2048),
    fx: defaultFx(),
  };
  rows.push(row);
  rec = { row, map: null, firstContextFrame: null, peaks: row.peaks!, peakCount: 0 };
  timeline.locked = true;
  recorder.start();
  if (!playing) engine.send({ type: "play" });
  render();
}

function onRecordedChunk(data: Float32Array, frames: number, contextFrame: number) {
  if (!rec) return;
  rec.firstContextFrame ??= contextFrame;
  // Live waveform: min/max per PEAK_BUCKET (chunks are a multiple of it,
  // except the final partial one).
  for (let i = 0; i < frames; i += PEAK_BUCKET) {
    let lo = 0, hi = 0;
    for (let k = i; k < Math.min(i + PEAK_BUCKET, frames); k++) {
      const s = data[k];
      if (s < lo) lo = s;
      if (s > hi) hi = s;
    }
    if (2 * rec.peakCount + 2 > rec.peaks.length) {
      const bigger = new Float32Array(rec.peaks.length * 2);
      bigger.set(rec.peaks);
      rec.peaks = rec.row.peaks = bigger;
    }
    rec.peaks[2 * rec.peakCount] = lo;
    rec.peaks[2 * rec.peakCount + 1] = hi;
    rec.peakCount++;
  }
  const row = rec.row;
  row.frames = contextFrame + frames - rec.firstContextFrame;
  if (rec.map) row.start = rec.map.frame + (rec.firstContextFrame - rec.map.contextFrame);
  timeline.invalidate(Math.max(durationFrames, row.start! + row.frames));
  updateHeaderInfo(row);
}

/** Stop recording; `then` is what the transport does ("pause" or "stop"). */
async function stopRecording(then: "pause" | "stop") {
  if (!rec || !recorder) return;
  const { row, map } = rec;
  rec = null;
  timeline.locked = false;
  engine.send({ type: then });
  const take = await recorder.stop();

  try {
    if (take.samples.length === 0 || !map) throw new Error("nothing recorded (too short)");
    // Timeline frame where the take's first sample was *heard*, minus the
    // round-trip latency, so it lands where the performer meant it.
    let start = map.frame + (take.contextFrame - map.contextFrame) - compensationFrames();
    let samples = take.samples;
    if (start < 0) {
      samples = samples.slice(-start);
      start = 0;
    }
    row.status = "loading";
    row.peaks = computePeaks(samples);
    row.channels = 1;
    render();
    await commitTrack(row, samples, undefined, start);
    if (take.dropped > 0) flash(`warning: ${take.dropped} frames were dropped while recording`);
  } catch (e) {
    rows.splice(rows.indexOf(row), 1);
    flash(errorText(e));
  }
  render();
}

const toggleRecord = () => (rec ? stopRecording("pause") : startRecording());

// --------------------------------------------------------------- transport

function onMessage(msg: FromWorklet) {
  if (msg.type !== "playhead") return;
  updateGainReduction(msg.gainReduction);
  timeline.setPlayhead(msg.frame, msg.playing);
  if (msg.playing !== playing) {
    playing = msg.playing;
    $("play").textContent = playing ? "❚❚ Pause" : "▶ Play";
  }
  if (rec && playing && !rec.map) rec.map = { frame: msg.frame, contextFrame: msg.contextFrame };
  // The engine plays silence past the end; the UI decides to stop there
  // (but keeps going while recording, so a take can run past the end).
  if (!rec && playing && durationFrames > 0 && msg.frame >= durationFrames) {
    engine.send({ type: "stop" });
  }
}

const hasTracks = () => rows.some((r) => r.status === "ready");
const togglePlay = () => {
  if (rec) return void stopRecording("pause");
  engine.send({ type: playing ? "pause" : "play" });
};
const stop = () => (rec ? stopRecording("stop") : engine.send({ type: "stop" }));

// --------------------------------------------------------------------- UI

function render() {
  const headers = $("lane-headers");
  headers.replaceChildren(
    ...rows.map((r, i) => {
      const el = document.createElement("div");
      el.className = `lane-header ${r.status}`;
      el.style.setProperty("--lane", r.status === "recording" ? RECORD_COLOR : laneColor(i));
      el.dataset.id = String(r.id);
      const name = document.createElement("div");
      name.className = "name";
      name.textContent = name.title = r.name;
      const info = document.createElement("div");
      info.className = "info";
      info.textContent = infoText(r);
      el.append(name, info);
      el.classList.toggle("selected", r.id === selectedId);
      if (r.status === "ready" && r.index !== undefined) {
        const controls = volumeControl(r);
        const fxBtn = document.createElement("button");
        fxBtn.className = "fx-btn";
        fxBtn.classList.toggle("on", fxActive(r.fx));
        fxBtn.textContent = "FX";
        fxBtn.title = "EQ, compressor, pitch correction";
        fxBtn.onclick = () => selectTrack(selectedId === r.id ? null : r.id);
        controls.append(fxBtn);
        el.append(controls);
      }
      return el;
    }),
  );
  $("arrange").hidden = rows.length === 0;
  timeline.setLanes(rows, durationFrames);
  $("duration").textContent = formatTime(durationFrames / ctx.sampleRate);
  for (const id of ["play", "stop"]) $<HTMLButtonElement>(id).disabled = !hasTracks() && !rec;
  const exportBtn = $<HTMLButtonElement>("export");
  exportBtn.disabled = !hasTracks() || !!rec || exporting || rows.some((r) => r.fx.pitch.busy);
  exportBtn.textContent = exporting ? "Exporting…" : "⤓ Export WAV";

  const recBtn = $<HTMLButtonElement>("record");
  recBtn.classList.toggle("active", !!rec);
  recBtn.textContent = rec ? "■ Stop rec" : "● Rec";
  updateLatencyText();
}

/** Per-track volume fader (dB). Double-click resets to 0 dB. */
function volumeControl(r: TrackRow): HTMLElement {
  const wrap = document.createElement("div");
  wrap.className = "volume";
  const slider = document.createElement("input");
  slider.type = "range";
  slider.min = String(VOLUME_MIN_DB);
  slider.max = String(VOLUME_MAX_DB);
  slider.step = "0.5";
  slider.value = String(r.volumeDb ?? 0);
  slider.title = "Volume (double-click to reset)";
  slider.setAttribute("aria-label", `${r.name} volume`);
  const readout = document.createElement("span");
  readout.className = "db";
  readout.textContent = formatDb(r.volumeDb ?? 0);

  const set = (db: number) => {
    r.volumeDb = db;
    slider.value = String(db);
    readout.textContent = formatDb(db);
    engine.send({ type: "setVolume", track: r.index!, value: dbToGain(db) });
  };
  slider.oninput = () => set(Number(slider.value));
  slider.ondblclick = () => set(0);
  wrap.append(slider, readout);
  return wrap;
}

// ---------------------------------------------------------------- FX panel

function selectTrack(id: number | null) {
  selectedId = id;
  render();
  renderInspector();
}

const selectedRow = () => rows.find((r) => r.id === selectedId && r.status === "ready");

/** Re-render just the FX buttons (cheap; doesn't touch the panel). */
function refreshFxButtons() {
  for (const r of rows) {
    const b = document.querySelector(`.lane-header[data-id="${r.id}"] .fx-btn`);
    b?.classList.toggle("on", fxActive(r.fx));
  }
}

function sendEq(r: TrackRow, band: number) {
  const b = r.fx.eq[band];
  engine.send({ type: "setEqBand", track: r.index!, band, freq: b.freq, gainDb: b.gainDb, q: b.q });
  refreshFxButtons();
}

function sendComp(r: TrackRow) {
  engine.send({ type: "setCompressor", track: r.index!, params: { ...r.fx.comp } });
  refreshFxButtons();
}

/** A labelled slider. `toSlider`/`fromSlider` map values (e.g. log frequency). */
function knob(opts: {
  label: string;
  min: number;
  max: number;
  step: number;
  value: number;
  format: (v: number) => string;
  onInput: (v: number) => void;
  reset?: number;
  toSlider?: (v: number) => number;
  fromSlider?: (s: number) => number;
}): HTMLElement {
  const to = opts.toSlider ?? ((v) => v);
  const from = opts.fromSlider ?? ((v) => v);
  const wrap = document.createElement("label");
  wrap.className = "knob";
  const name = document.createElement("span");
  name.textContent = opts.label;
  const input = document.createElement("input");
  input.type = "range";
  input.min = String(opts.min);
  input.max = String(opts.max);
  input.step = String(opts.step);
  input.value = String(to(opts.value));
  const readout = document.createElement("span");
  readout.className = "readout";
  readout.textContent = opts.format(opts.value);
  const set = (v: number) => {
    readout.textContent = opts.format(v);
    opts.onInput(v);
  };
  input.oninput = () => set(from(Number(input.value)));
  if (opts.reset !== undefined) {
    input.title = "Double-click to reset";
    input.ondblclick = () => {
      input.value = String(to(opts.reset!));
      set(opts.reset!);
    };
  }
  wrap.append(name, input, readout);
  return wrap;
}

const fmtHz = (f: number) => (f >= 1000 ? `${(f / 1000).toFixed(f >= 10_000 ? 1 : 2)} kHz` : `${Math.round(f)} Hz`);
const fmtDb = (d: number) => `${d > 0 ? "+" : ""}${d.toFixed(1)} dB`;
// Log frequency slider: 0..1000 ↔ 20 Hz..20 kHz.
const freqToSlider = (f: number) => (1000 * Math.log(f / 20)) / Math.log(1000);
const sliderToFreq = (s: number) => 20 * Math.pow(1000, s / 1000);

function section(title: string, ...children: (HTMLElement | string)[]): HTMLElement {
  const el = document.createElement("div");
  el.className = "fx";
  const h = document.createElement("h3");
  h.append(title);
  el.append(h, ...children);
  return el;
}

function renderInspector() {
  const panel = $("inspector");
  const r = selectedRow();
  panel.hidden = !r;
  if (!r) return;
  $("insp-title").textContent = r.name;
  const body = $("insp-body");

  // EQ
  const eqBands = document.createElement("div");
  eqBands.className = "eq-bands";
  EQ_BANDS.forEach((def, i) => {
    const b = r.fx.eq[i];
    const col = document.createElement("div");
    col.className = "eq-band";
    const head = document.createElement("div");
    head.className = "band-name";
    head.textContent = def.name;
    col.append(
      head,
      knob({
        label: "Gain", min: -18, max: 18, step: 0.5, value: b.gainDb, reset: 0, format: fmtDb,
        onInput: (v) => { b.gainDb = v; sendEq(r, i); },
      }),
      knob({
        label: "Freq", min: 0, max: 1000, step: 1, value: b.freq, reset: def.freq, format: fmtHz,
        toSlider: freqToSlider, fromSlider: sliderToFreq,
        onInput: (v) => { b.freq = v; sendEq(r, i); },
      }),
    );
    if (def.kind === "bell") {
      col.append(knob({
        label: "Q", min: 0.3, max: 8, step: 0.1, value: b.q, reset: def.q, format: (v) => v.toFixed(1),
        onInput: (v) => { b.q = v; sendEq(r, i); },
      }));
    }
    eqBands.append(col);
  });
  const eqReset = document.createElement("button");
  eqReset.className = "small";
  eqReset.textContent = "Flat";
  eqReset.onclick = () => {
    r.fx.eq = defaultFx().eq;
    r.fx.eq.forEach((_, i) => sendEq(r, i));
    renderInspector();
  };
  const eq = section("EQ", eqBands);
  eq.querySelector("h3")!.append(eqReset);

  // Compressor
  const c = r.fx.comp;
  const on = document.createElement("input");
  on.type = "checkbox";
  on.checked = c.enabled;
  on.onchange = () => { c.enabled = on.checked; sendComp(r); updateGainReduction(); };
  const onLabel = document.createElement("label");
  onLabel.className = "toggle";
  onLabel.append(on, " On");
  const meter = document.createElement("div");
  meter.className = "gr";
  meter.innerHTML = `<span>Gain reduction</span><div class="gr-meter"><div id="gr-fill"></div></div><span id="gr-text" class="readout">0.0 dB</span>`;
  const comp = section(
    "Compressor",
    knob({ label: "Threshold", min: -60, max: 0, step: 0.5, value: c.thresholdDb, reset: -18, format: fmtDb,
      onInput: (v) => { c.thresholdDb = v; sendComp(r); } }),
    knob({ label: "Ratio", min: 1, max: 20, step: 0.1, value: c.ratio, reset: 4, format: (v) => `${v.toFixed(1)}:1`,
      onInput: (v) => { c.ratio = v; sendComp(r); } }),
    knob({ label: "Attack", min: 0.1, max: 100, step: 0.1, value: c.attackMs, reset: 5, format: (v) => `${v.toFixed(1)} ms`,
      onInput: (v) => { c.attackMs = v; sendComp(r); } }),
    knob({ label: "Release", min: 10, max: 1000, step: 1, value: c.releaseMs, reset: 120, format: (v) => `${Math.round(v)} ms`,
      onInput: (v) => { c.releaseMs = v; sendComp(r); } }),
    knob({ label: "Makeup", min: 0, max: 24, step: 0.5, value: c.makeupDb, reset: 0, format: fmtDb,
      onInput: (v) => { c.makeupDb = v; sendComp(r); } }),
    meter,
  );
  comp.querySelector("h3")!.append(onLabel);

  // Pitch correction
  const p = r.fx.pitch;
  const pick = (label: string, options: string[], value: number, onChange: (v: number) => void) => {
    const wrap = document.createElement("label");
    wrap.className = "knob";
    const sel = document.createElement("select");
    options.forEach((o, i) => sel.add(new Option(o, String(i), false, i === value)));
    sel.onchange = () => onChange(Number(sel.value));
    const name = document.createElement("span");
    name.textContent = label;
    wrap.append(name, sel);
    return wrap;
  };
  const apply = document.createElement("button");
  apply.className = "primary small";
  apply.textContent = p.applied ? "Re-apply" : "Apply";
  apply.disabled = p.busy;
  apply.onclick = () => applyPitch(r);
  const restore = document.createElement("button");
  restore.className = "small";
  restore.textContent = "Restore original";
  restore.disabled = p.busy || !p.applied;
  restore.onclick = () => restorePitch(r);
  const status = document.createElement("span");
  status.className = "pitch-status";
  status.textContent = p.busy ? "correcting…" : p.message;
  const actions = document.createElement("div");
  actions.className = "actions";
  actions.append(apply, restore, status);
  const presets = document.createElement("div");
  presets.className = "presets";
  const presetButtons = PITCH_PRESETS.map((pr) => {
    const b = document.createElement("button");
    b.className = "small preset";
    b.textContent = pr.name;
    b.title = pr.hint;
    b.onclick = () => {
      Object.assign(p, { amount: pr.amount, retuneMs: pr.retuneMs, noteHold: pr.noteHold });
      renderInspector();
    };
    presets.append(b);
    return { b, pr };
  });
  const markCustom = () => {
    for (const { b, pr } of presetButtons) {
      b.classList.toggle("active", pr.amount === p.amount && pr.retuneMs === p.retuneMs && pr.noteHold === p.noteHold);
    }
  };
  markCustom();
  const pitch = section(
    "Pitch correction",
    pick("Key", NOTE_NAMES, p.root, (v) => (p.root = v)),
    pick("Scale", ["Chromatic", "Major", "Minor"], p.scale, (v) => (p.scale = v)),
    presets,
    knob({ label: "Amount", min: 0, max: 100, step: 1, value: p.amount * 100, reset: 100,
      format: (v) => `${Math.round(v)}%`, onInput: (v) => { p.amount = v / 100; markCustom(); } }),
    knob({ label: "Speed", min: 0, max: 100, step: 0.5, value: p.retuneMs, reset: 20, format: fmtSpeed,
      toSlider: speedToSlider, fromSlider: sliderToSpeed,
      onInput: (v) => { p.retuneMs = v; markCustom(); } }),
    knob({ label: "Hold", min: 0, max: 50, step: 1, value: p.noteHold * 100, reset: 10,
      format: (v) => `${Math.round(v)}¢`, onInput: (v) => { p.noteHold = v / 100; markCustom(); } }),
    actions,
  );
  const note = document.createElement("p");
  note.className = "fx-note";
  note.textContent =
    "Hard = instant snapping for the robotic auto-tune sound; sing slides between notes to hear the stair steps. " +
    "Set the key/scale to your song. Processed after recording: no latency or CPU during playback.";
  pitch.append(note);

  body.replaceChildren(eq, comp, pitch);
  updateGainReduction();
}

let lastGainReduction: number[] = [];
function updateGainReduction(values?: number[]) {
  if (values) lastGainReduction = values;
  const r = selectedRow();
  const fill = document.getElementById("gr-fill");
  const text = document.getElementById("gr-text");
  if (!r || !fill || !text) return;
  const gr = r.fx.comp.enabled && playing ? (lastGainReduction[r.index!] ?? 0) : 0;
  fill.style.width = `${Math.min(100, (-gr / 24) * 100)}%`;
  text.textContent = `${gr.toFixed(1)} dB`;
}

/** Send new audio for a row to the engine (buffers are transferred). */
async function replaceAudio(r: TrackRow, left: Float32Array<ArrayBuffer>, right?: Float32Array<ArrayBuffer>) {
  const requestId = nextRequest++;
  const peaks = computePeaks(left, right); // before the buffers move
  const reply = engine.next(
    (m): m is Extract<FromWorklet, { type: "audioReplaced" }> =>
      m.type === "audioReplaced" && m.requestId === requestId,
  );
  engine.send({ type: "replaceAudio", requestId, track: r.index!, left, right },
    right ? [left.buffer, right.buffer] : [left.buffer]);
  if (!(await reply).ok) throw new Error("engine rejected the audio");
  r.peaks = peaks;
}

async function applyPitch(r: TrackRow) {
  const p = r.fx.pitch;
  if (p.busy || !r.source) return;
  p.busy = true;
  renderInspector();
  try {
    const res = await correctPitch({
      left: r.source.left.slice(),
      right: r.source.right?.slice(),
      sampleRate: ctx.sampleRate,
      root: p.root,
      scale: p.scale,
      amount: p.amount,
      retuneMs: p.retuneMs,
      noteHold: p.noteHold,
    });
    const corrected = { left: res.left.slice(), right: res.right?.slice() };
    await replaceAudio(r, res.left, res.right);
    r.corrected = corrected;
    p.applied = true;
    const scale = p.scale === 0 ? "chromatic" : `${NOTE_NAMES[p.root]} ${p.scale === 1 ? "major" : "minor"}`;
    const style = PITCH_PRESETS.find((pr) => pr.retuneMs === p.retuneMs && pr.amount === p.amount)?.name ?? "custom";
    p.message = `✓ ${style} · ${scale} · ${(res.ms / 1000).toFixed(2)} s`;
  } catch (e) {
    p.message = `failed: ${errorText(e)}`;
  }
  p.busy = false;
  render();
  if (selectedId === r.id) renderInspector();
}

async function restorePitch(r: TrackRow) {
  const p = r.fx.pitch;
  if (p.busy || !r.source) return;
  p.busy = true;
  renderInspector();
  try {
    await replaceAudio(r, r.source.left.slice(), r.source.right?.slice());
    r.corrected = undefined;
    p.applied = false;
    p.message = "original restored";
  } catch (e) {
    p.message = `failed: ${errorText(e)}`;
  }
  p.busy = false;
  render();
  if (selectedId === r.id) renderInspector();
}

function updateHeaderInfo(r: TrackRow) {
  const el = document.querySelector(`.lane-header[data-id="${r.id}"] .info`);
  if (el) el.textContent = infoText(r);
}

function infoText(r: TrackRow): string {
  const sr = ctx.sampleRate;
  if (r.status === "loading") return r.recorded ? "saving…" : "decoding…";
  if (r.status === "error") return r.error ?? "error";
  if (r.status === "recording") return `● rec ${formatTime((r.frames ?? 0) / sr)}`;
  const ch = r.channels === 1 ? "mono" : r.channels === 2 ? "stereo" : `${r.channels} ch → stereo`;
  const len = formatTime(r.frames! / sr);
  if (r.recorded) return `mic · ${len} · at ${formatTime((r.start ?? 0) / sr)}`;
  return r.resampledFrom ? `${ch} · ${len} · from ${r.resampledFrom / 1000} kHz` : `${ch} · ${len}`;
}

function updateLatencyText() {
  $("latency-auto").textContent = `${Math.round(autoLatencySeconds() * 1000)} ms`;
}

const levelBuf = new Float32Array(2048);
function frameLoop() {
  // Time readout follows the (interpolated) playhead the timeline shows.
  const end = rec ? Infinity : durationFrames || Infinity;
  const frame = Math.min(timeline.currentFrame(), end);
  $("time").textContent = formatTime(frame / ctx.sampleRate);

  analyser.getFloatTimeDomainData(levelBuf);
  let sum = 0;
  for (const s of levelBuf) sum += s * s;
  const db = 20 * Math.log10(Math.sqrt(sum / levelBuf.length) || 1e-9);
  $("meter-fill").style.width = `${Math.max(0, Math.min(100, ((db + 60) * 100) / 60))}%`;
  requestAnimationFrame(frameLoop);
}

// ------------------------------------------------------------------ export

let exporting = false;

function exportMessage(text: string, kind: "ok" | "err" | "" = "") {
  const el = $("export-message");
  el.textContent = text;
  el.className = `export-message ${kind}`;
  el.hidden = !text;
}

/** Bounce the mix (everything you hear: volume, EQ, compressor, pitch
 *  correction) to a 24-bit WAV, in a worker, and save it. */
async function exportMix() {
  if (exporting || !hasTracks() || rec || rows.some((r) => r.fx.pitch.busy)) return;
  const d = new Date();
  const pad = (n: number) => String(n).padStart(2, "0");
  const name = `mix-${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}-${pad(d.getHours())}${pad(d.getMinutes())}.wav`;
  // Ask where to save first: the dialog is only allowed right after a click.
  const target = await chooseSaveTarget(name);
  if (!target) return; // cancelled
  exporting = true;
  exportMessage("Rendering mix…");
  render();
  try {
    const tracks: BounceTrack[] = [];
    for (const r of rows) {
      if (r.status !== "ready" || !r.source) continue;
      const audio = r.fx.pitch.applied && r.corrected ? r.corrected : r.source;
      tracks.push({
        left: audio.left.slice(),
        right: audio.right?.slice(),
        start: r.start ?? 0,
        volume: dbToGain(r.volumeDb ?? 0),
        eq: r.fx.eq.map((b) => ({ ...b })),
        comp: { ...r.fx.comp },
      });
    }
    const res = await bounce(ctx.sampleRate, tracks);
    await target.save(res.wav);
    const secs = res.frames / ctx.sampleRate;
    const where = target.name ? `Saved ${target.name}` : `Downloaded ${name} (check your Downloads folder)`;
    const level = res.protectionDb < 0
      ? ` · mix peaked at +${res.peakDb.toFixed(1)} dB, lowered ${(-res.protectionDb).toFixed(1)} dB so it doesn't clip`
      : ` · peak ${res.peakDb.toFixed(1)} dBFS`;
    exportMessage(`✓ ${where} · ${formatTime(secs)} · 24-bit WAV · rendered in ${res.ms < 1000 ? `${Math.max(1, Math.round(res.ms))} ms` : `${(res.ms / 1000).toFixed(1)} s`}${level}`, "ok");
  } catch (e) {
    target.cancel();
    exportMessage(`Export failed: ${errorText(e)}`, "err");
  }
  exporting = false;
  render();
}

// ------------------------------------------------------------------ wiring

$("play").onclick = togglePlay;
$("insp-close").onclick = () => selectTrack(null);
$("stop").onclick = stop;
$("record").onclick = toggleRecord;
$("export").onclick = () => void exportMix();
$("choose").onclick = () => $<HTMLInputElement>("file-input").click();
$<HTMLInputElement>("file-input").onchange = (e) => {
  const input = e.target as HTMLInputElement;
  if (input.files) addFiles(input.files);
  input.value = "";
};
const offsetInput = $<HTMLInputElement>("latency-offset");
offsetInput.value = String(recordSettings.offsetMs);
offsetInput.onchange = () => {
  recordSettings.offsetMs = Number(offsetInput.value) || 0;
  localStorage.setItem("daw.recOffsetMs", String(recordSettings.offsetMs));
};

addEventListener("keydown", (e) => {
  // Text fields and menus get their own keys; a focused fader, checkbox or
  // button still lets Space/Enter/R through.
  const t = e.target;
  const typing = t instanceof HTMLInputElement && t.type !== "range" && t.type !== "checkbox";
  if (typing || t instanceof HTMLSelectElement || e.repeat) return;
  if (e.code === "KeyR") {
    e.preventDefault();
    toggleRecord();
  } else if (e.code === "Space" && (hasTracks() || rec)) {
    e.preventDefault(); // don't also "click" a focused button
    togglePlay();
  } else if ((e.code === "Enter" || e.code === "NumpadEnter") && (hasTracks() || rec)) {
    e.preventDefault();
    stop();
  }
});

// Whole-window drag & drop.
let dragDepth = 0;
addEventListener("dragenter", (e) => {
  if (!e.dataTransfer?.types.includes("Files")) return;
  dragDepth++;
  $("drop-overlay").hidden = false;
});
addEventListener("dragleave", () => {
  if (--dragDepth <= 0) {
    dragDepth = 0;
    $("drop-overlay").hidden = true;
  }
});
addEventListener("dragover", (e) => e.preventDefault());
addEventListener("drop", (e) => {
  e.preventDefault();
  dragDepth = 0;
  $("drop-overlay").hidden = true;
  if (e.dataTransfer?.files.length) addFiles(e.dataTransfer.files);
});

init().catch((e) => {
  console.error(e);
  $("status").textContent = `engine failed: ${errorText(e)}`;
  $("status").className = "status err";
});
