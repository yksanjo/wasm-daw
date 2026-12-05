// Messages between the main thread and the engine AudioWorklet.

/** Real-time commands: queued and applied at the start of the next block. */
export type EngineCommand =
  | { type: "play" }
  | { type: "pause" }
  | { type: "stop" }
  | { type: "seek"; frame: number }
  | { type: "setLoop"; start: number; end: number }
  | { type: "setLoopEnabled"; enabled: boolean }
  | { type: "setVolume"; track: number; value: number }
  | { type: "setPan"; track: number; value: number }
  | { type: "setMute"; track: number; muted: boolean }
  | { type: "setSolo"; track: number; soloed: boolean };

/** Setup messages: they allocate, so they're handled in the worklet's
 *  message handler, never inside the render callback. Sample buffers are
 *  *transferred* (not copied) to the worklet. */
export type SetupMessage = {
  type: "addTrack";
  requestId: number;
  /** Already at the AudioContext's sample rate. */
  left: Float32Array;
  /** Omitted for mono. */
  right?: Float32Array;
  /** Timeline frame of the first sample (0 for imported files). */
  start: number;
};

export type ToWorklet = EngineCommand | SetupMessage;

export type FromWorklet =
  | { type: "ready"; sampleRate: number; maxBlock: number }
  /** `frame` is the timeline position at AudioContext frame `contextFrame`
   *  (both measured at the end of the reported block). While playing without
   *  seeks or loop wraps, timeline = frame + (ctxFrame - contextFrame). */
  | { type: "playhead"; frame: number; playing: boolean; contextFrame: number }
  | { type: "trackAdded"; requestId: number; index: number; frames: number }
  | { type: "trackError"; requestId: number; message: string };

/** Upper bound on playhead messages per second. */
export const PLAYHEAD_HZ = 30;

export const PROCESSOR_NAME = "daw-engine";

/** Must match `daw_engine::MAX_TRACKS`. */
export const MAX_TRACKS = 16;
