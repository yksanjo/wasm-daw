// Web Worker: renders ("bounces") the whole mix offline with its own copy of
// the Rust engine, then encodes a 24-bit stereo WAV. The live engine on the
// audio thread is never touched, so playback can't glitch during an export.
import { initSync, WasmEngine } from "../wasm/daw_engine_wasm.js";
import type { CompressorSettings } from "./protocol";

export interface BounceTrack {
  left: Float32Array;
  right?: Float32Array;
  /** Timeline frame of the first sample. */
  start: number;
  /** Linear gain (0 = silent). */
  volume: number;
  eq: { freq: number; gainDb: number; q: number }[];
  comp: CompressorSettings;
}

export type BounceRequest = { id: number; sampleRate: number; tracks: BounceTrack[] };

export type BounceReply =
  | {
      id: number;
      wav: ArrayBuffer;
      frames: number;
      /** Peak of the mix before any protection, in dBFS. */
      peakDb: number;
      /** Gain applied to avoid clipping (0, or negative dB). */
      protectionDb: number;
      ms: number;
    }
  | { id: number; error: string };

type ToWorker = { type: "init"; module: WebAssembly.Module } | ({ type: "bounce" } & BounceRequest);

/** Peaks above full scale are brought down to this (dBFS). */
const CEILING_DB = -0.3;

self.onmessage = (e: MessageEvent<ToWorker>) => {
  const m = e.data;
  if (m.type === "init") {
    initSync({ module: m.module });
    return;
  }
  try {
    const t0 = performance.now();
    const engine = new WasmEngine(m.sampleRate);
    for (const t of m.tracks) {
      const i = engine.add_track(t.left, t.right ?? null, t.start);
      if (i < 0) throw new Error("engine rejected a track");
      engine.set_volume(i, t.volume);
      t.eq.forEach((b, band) => engine.set_eq_band(i, band, b.freq, b.gainDb, b.q));
      const c = t.comp;
      engine.set_compressor(i, c.enabled, c.thresholdDb, c.ratio, c.attackMs, c.releaseMs, c.makeupDb);
    }
    const out = engine.bounce();
    engine.free();
    const frames = out.length / 2;
    const left = out.subarray(0, frames);
    const right = out.subarray(frames);

    let peak = 0;
    for (let i = 0; i < out.length; i++) {
      const a = Math.abs(out[i]);
      if (a > peak) peak = a;
    }
    const peakDb = 20 * Math.log10(peak || 1e-12);
    // Only touch the level if the mix would clip; otherwise it's bit-for-bit
    // what you hear (plus dither).
    const protectionDb = peak > 1 ? CEILING_DB - peakDb : 0;
    const wav = encodeWav24(left, right, m.sampleRate, 10 ** (protectionDb / 20));
    const reply: BounceReply = { id: m.id, wav, frames, peakDb, protectionDb, ms: performance.now() - t0 };
    postMessage(reply, { transfer: [wav] });
  } catch (err) {
    postMessage({ id: m.id, error: String(err) } satisfies BounceReply);
  }
};

/** Stereo 24-bit PCM WAV with TPDF dither. */
function encodeWav24(left: Float32Array, right: Float32Array, sampleRate: number, gain: number): ArrayBuffer {
  const frames = left.length;
  const dataBytes = frames * 6;
  const buf = new ArrayBuffer(44 + dataBytes);
  const v = new DataView(buf);
  const ascii = (at: number, s: string) => {
    for (let i = 0; i < s.length; i++) v.setUint8(at + i, s.charCodeAt(i));
  };
  ascii(0, "RIFF");
  v.setUint32(4, 36 + dataBytes, true);
  ascii(8, "WAVE");
  ascii(12, "fmt ");
  v.setUint32(16, 16, true); // fmt chunk size
  v.setUint16(20, 1, true); // PCM
  v.setUint16(22, 2, true); // channels
  v.setUint32(24, sampleRate, true);
  v.setUint32(28, sampleRate * 6, true); // byte rate
  v.setUint16(32, 6, true); // block align
  v.setUint16(34, 24, true); // bits per sample
  ascii(36, "data");
  v.setUint32(40, dataBytes, true);

  const bytes = new Uint8Array(buf);
  const FULL = 8388607; // 2^23 - 1
  let seed = 0x9e3779b9;
  const rand = () => {
    // xorshift32 → [0, 1)
    seed ^= seed << 13;
    seed ^= seed >>> 17;
    seed ^= seed << 5;
    return (seed >>> 0) / 4294967296;
  };
  let o = 44;
  for (let i = 0; i < frames; i++) {
    for (const ch of [left, right]) {
      // TPDF dither: ±1 LSB triangular noise decorrelates rounding error.
      let s = Math.round(ch[i] * gain * FULL + rand() - rand());
      if (s > FULL) s = FULL;
      else if (s < -FULL - 1) s = -FULL - 1;
      bytes[o] = s & 0xff;
      bytes[o + 1] = (s >> 8) & 0xff;
      bytes[o + 2] = (s >> 16) & 0xff;
      o += 3;
    }
  }
  return buf;
}
