// Web Worker: offline pitch correction (YIN + PSOLA in Rust). Runs off both
// the main thread and the audio thread, so neither the UI nor playback
// stalls while a take is processed.
import { initSync, pitch_correct } from "../wasm/daw_engine_wasm.js";

export type PitchRequest = {
  id: number;
  left: Float32Array;
  right?: Float32Array;
  sampleRate: number;
  /** 0 = C … 11 = B */
  root: number;
  /** 0 = chromatic, 1 = major, 2 = minor */
  scale: number;
  amount: number;
  /** 0 = instant snap (hard, robotic auto-tune). */
  retuneMs: number;
  /** Hysteresis in semitones before switching notes. */
  noteHold: number;
};

export type PitchReply =
  | { id: number; left: Float32Array<ArrayBuffer>; right?: Float32Array<ArrayBuffer>; ms: number }
  | { id: number; error: string };

type ToWorker = { type: "init"; module: WebAssembly.Module } | ({ type: "correct" } & PitchRequest);

self.onmessage = (e: MessageEvent<ToWorker>) => {
  const m = e.data;
  if (m.type === "init") {
    initSync({ module: m.module });
    return;
  }
  try {
    const t0 = performance.now();
    const out = pitch_correct(m.left, m.right ?? null, m.sampleRate, m.root, m.scale, m.amount, m.retuneMs, m.noteHold);
    const n = m.left.length;
    const left = out.slice(0, n) as Float32Array<ArrayBuffer>;
    const right = m.right ? (out.slice(n) as Float32Array<ArrayBuffer>) : undefined;
    const reply: PitchReply = { id: m.id, left, right, ms: performance.now() - t0 };
    postMessage(reply, { transfer: right ? [left.buffer, right.buffer] : [left.buffer] });
  } catch (err) {
    postMessage({ id: m.id, error: String(err) } satisfies PitchReply);
  }
};
