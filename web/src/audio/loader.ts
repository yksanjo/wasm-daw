// Decode dropped files on the main thread and bring them to the engine's
// sample rate.
import { initSync, peaks, resample } from "../wasm/daw_engine_wasm.js";

/** Frames per waveform-overview bucket (~5 ms at 48 kHz). */
export const PEAK_BUCKET = 256;

let wasmReady = false;

/** The engine module also runs on the main thread, for offline work like
 *  resampling. It's the same compiled module as the worklet's, with its own
 *  instance. */
export function initMainThreadWasm(module: WebAssembly.Module) {
  if (!wasmReady) {
    initSync({ module });
    wasmReady = true;
  }
}

/** Waveform overview (Rust), for audio that didn't come from a file. */
export function computePeaks(left: Float32Array, right?: Float32Array): Float32Array {
  return peaks(left, right ?? null, PEAK_BUCKET);
}

export interface DecodedTrack {
  name: string;
  left: Float32Array<ArrayBuffer>;
  /** Undefined for mono. */
  right?: Float32Array<ArrayBuffer>;
  /** Channel count of the decoded file (only the first two are used). */
  channels: number;
  frames: number;
  /** Set if the Rust resampler converted the audio. */
  resampledFrom?: number;
  /** Waveform overview: interleaved min/max per PEAK_BUCKET frames. */
  peaks: Float32Array;
}

/** wasm-bindgen copies results out of Wasm memory into a fresh, plain
 *  ArrayBuffer (transferable), but its typings say ArrayBufferLike. */
const toOwned = (a: Float32Array) => a as Float32Array<ArrayBuffer>;

export async function decodeFile(ctx: BaseAudioContext, file: File): Promise<DecodedTrack> {
  if (!wasmReady) throw new Error("engine not initialised");
  const buffer = await ctx.decodeAudioData(await file.arrayBuffer());

  // Copies (slice), so the buffers can be transferred to the worklet.
  let left = buffer.getChannelData(0).slice();
  let right = buffer.numberOfChannels > 1 ? buffer.getChannelData(1).slice() : undefined;

  // Browsers' decodeAudioData already converts to the context's rate, so
  // this normally doesn't trigger. It guarantees the engine invariant (all
  // tracks at one rate) regardless, using the engine's own windowed-sinc
  // resampler, on the main thread and never on the audio thread.
  let resampledFrom: number | undefined;
  if (buffer.sampleRate !== ctx.sampleRate) {
    resampledFrom = buffer.sampleRate;
    left = toOwned(resample(left, buffer.sampleRate, ctx.sampleRate));
    if (right) right = toOwned(resample(right, buffer.sampleRate, ctx.sampleRate));
  }

  // Computed (in Rust) before the sample buffers are transferred away.
  const overview = peaks(left, right ?? null, PEAK_BUCKET);

  return {
    name: file.name,
    peaks: overview,
    left,
    right,
    channels: buffer.numberOfChannels,
    frames: left.length,
    resampledFrom,
  };
}
