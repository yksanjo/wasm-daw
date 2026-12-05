// Tracks on a canvas timeline (waveforms, playhead, click/drag to seek), plus
// recording from the microphone into new tracks. Audio runs in the Rust
// engine inside an AudioWorklet.
import "./style.css";
import { EngineNode } from "./audio/engine-node";
import { computePeaks, decodeFile, initMainThreadWasm, PEAK_BUCKET } from "./audio/loader";
import { MAX_TRACKS, type FromWorklet } from "./audio/protocol";
import { Recorder } from "./audio/recorder";
import { formatTime, laneColor, RECORD_COLOR, Timeline, type Lane } from "./ui/timeline";

interface TrackRow extends Lane {
  id: number;
  /** Engine track index, once loaded. */
  index?: number;
  channels?: number;
  resampledFrom?: number;
  recorded?: boolean;
}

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
    const row: TrackRow = { id: nextId++, name: file.name, status: "loading" };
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
      return el;
    }),
  );
  $("arrange").hidden = rows.length === 0;
  timeline.setLanes(rows, durationFrames);
  $("duration").textContent = formatTime(durationFrames / ctx.sampleRate);
  for (const id of ["play", "stop"]) $<HTMLButtonElement>(id).disabled = !hasTracks() && !rec;

  const recBtn = $<HTMLButtonElement>("record");
  recBtn.classList.toggle("active", !!rec);
  recBtn.textContent = rec ? "■ Stop rec" : "● Rec";
  updateLatencyText();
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

// ------------------------------------------------------------------ wiring

$("play").onclick = togglePlay;
$("stop").onclick = stop;
$("record").onclick = toggleRecord;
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
  if (e.target instanceof HTMLInputElement || e.repeat) return;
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
