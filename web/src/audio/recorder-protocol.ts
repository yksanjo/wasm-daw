// Messages between the main thread and the recorder AudioWorklet.

export const RECORDER_NAME = "daw-recorder";

/** Frames per capture chunk (~85 ms at 48 kHz). */
export const CHUNK_FRAMES = 4096;

/** Preallocated chunks. The main thread returns each one after copying it,
 *  so a few are enough; 32 tolerates a ~2.7 s main-thread stall. */
export const POOL_SIZE = 32;

export type ToRecorder =
  | { type: "start" }
  | { type: "stop" }
  /** A chunk buffer handed back for reuse (transferred). */
  | { type: "recycle"; buffer: Float32Array<ArrayBuffer> };

export type FromRecorder =
  /** Mono samples (transferred); `contextFrame` is the AudioContext frame of
   *  data[0]. Only the first `frames` samples are valid. */
  | { type: "chunk"; data: Float32Array<ArrayBuffer>; frames: number; contextFrame: number }
  /** Sent after the final (partial) chunk. `dropped` counts frames lost
   *  because the pool ran dry (should be 0). */
  | { type: "stopped"; dropped: number };
