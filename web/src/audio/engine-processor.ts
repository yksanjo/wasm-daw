// The AudioWorkletProcessor: hosts the Rust engine on the audio thread.
//
// The Wasm module is compiled on the main thread and arrives through
// processorOptions, so nothing is fetched or compiled on the audio thread.
// The polyfill must be the first import.
import "./text-codec-polyfill";
import { initSync, WasmEngine } from "../wasm/daw_engine_wasm.js";
import {
  PLAYHEAD_HZ,
  PROCESSOR_NAME,
  type EngineCommand,
  type FromWorklet,
  type ToWorklet,
} from "./protocol";

// AudioWorkletGlobalScope globals (not part of lib.dom).
declare const sampleRate: number;
declare const currentFrame: number;
declare function registerProcessor(name: string, ctor: unknown): void;
declare class AudioWorkletProcessor {
  readonly port: MessagePort;
  constructor(options?: AudioWorkletNodeOptions);
}

class EngineProcessor extends AudioWorkletProcessor {
  private readonly engine: WasmEngine;
  private readonly memory: WebAssembly.Memory;
  private readonly queue: EngineCommand[] = [];
  private readonly reportEvery: number;
  private sinceReport = 0;
  private lastPlaying = false;
  private lastFrame = 0;
  // Views into Wasm memory; rebuilt only if memory grows or the block size changes.
  private left = new Float32Array(0);
  private right = new Float32Array(0);
  private viewBuffer: ArrayBuffer | null = null;

  constructor(options: AudioWorkletNodeOptions) {
    super(options);
    const { module } = options.processorOptions as { module: WebAssembly.Module };
    this.memory = initSync({ module }).memory;
    this.engine = new WasmEngine(sampleRate);
    this.reportEvery = Math.round(sampleRate / PLAYHEAD_HZ);
    this.port.onmessage = (e: MessageEvent<ToWorklet>) => this.onMessage(e.data);
    this.post({ type: "ready", sampleRate, maxBlock: this.engine.max_block() });
  }

  private post(msg: FromWorklet) {
    this.port.postMessage(msg);
  }

  private onMessage(msg: ToWorklet) {
    if (msg.type === "addTrack") {
      // Allocates (one copy into Wasm memory): done here, between render
      // callbacks, never inside process().
      const index = this.engine.add_track(msg.left, msg.right ?? null, msg.start);
      const { requestId } = msg;
      if (index >= 0) {
        this.post({ type: "trackAdded", requestId, index, frames: msg.left.length });
      } else {
        const message = index === -1 ? "track limit reached" : "channels differ in length";
        this.post({ type: "trackError", requestId, message });
      }
      return;
    }
    if (msg.type === "replaceAudio") {
      // Allocates and frees the old buffers: also kept out of process().
      const ok = this.engine.replace_track(msg.track, msg.left, msg.right ?? null) === 0;
      this.post({ type: "audioReplaced", requestId: msg.requestId, ok });
      return;
    }
    this.queue.push(msg); // applied at the start of the next block
  }

  private apply(cmd: EngineCommand) {
    const e = this.engine;
    switch (cmd.type) {
      case "play": return e.play();
      case "pause": return e.pause();
      case "stop": return e.stop();
      case "seek": return e.seek(cmd.frame);
      case "setLoop": e.set_loop(cmd.start, cmd.end); return;
      case "setLoopEnabled": return e.set_loop_enabled(cmd.enabled);
      case "setVolume": e.set_volume(cmd.track, cmd.value); return;
      case "setPan": e.set_pan(cmd.track, cmd.value); return;
      case "setMute": e.set_mute(cmd.track, cmd.muted); return;
      case "setSolo": e.set_solo(cmd.track, cmd.soloed); return;
      case "setEqBand": e.set_eq_band(cmd.track, cmd.band, cmd.freq, cmd.gainDb, cmd.q); return;
      case "setCompressor": {
        const p = cmd.params;
        e.set_compressor(cmd.track, p.enabled, p.thresholdDb, p.ratio, p.attackMs, p.releaseMs, p.makeupDb);
        return;
      }
    }
  }

  process(_inputs: Float32Array[][], outputs: Float32Array[][]): boolean {
    for (let i = 0; i < this.queue.length; i++) this.apply(this.queue[i]);
    this.queue.length = 0;

    const out = outputs[0];
    const frames = out[0].length;
    this.engine.process(frames);

    if (this.viewBuffer !== this.memory.buffer || this.left.length !== frames) {
      this.viewBuffer = this.memory.buffer;
      this.left = new Float32Array(this.viewBuffer, this.engine.left_ptr(), frames);
      this.right = new Float32Array(this.viewBuffer, this.engine.right_ptr(), frames);
    }
    out[0].set(this.left);
    if (out.length > 1) out[1].set(this.right);

    // Playhead to the UI: at most PLAYHEAD_HZ times a second, immediately on
    // play/pause changes, and not at all while idle (stopped and not moved,
    // e.g. by a seek while paused).
    this.sinceReport += frames;
    const playing = this.engine.is_playing();
    const frame = this.engine.position();
    const changed = playing !== this.lastPlaying;
    if (changed || (this.sinceReport >= this.reportEvery && frame !== this.lastFrame)) {
      this.sinceReport = 0;
      this.lastPlaying = playing;
      this.lastFrame = frame;
      let gainReduction: number[] | undefined;
      if (playing) {
        gainReduction = [];
        for (let i = 0, n = this.engine.track_count(); i < n; i++) {
          gainReduction.push(this.engine.gain_reduction_db(i));
        }
      }
      this.post({ type: "playhead", frame, playing, contextFrame: currentFrame + frames, gainReduction });
    }
    return true;
  }
}

registerProcessor(PROCESSOR_NAME, EngineProcessor);
