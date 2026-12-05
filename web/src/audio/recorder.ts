// Main-thread side of recording: microphone access, the recorder worklet,
// chunk assembly, and latency compensation.
import processorUrl from "./recorder-processor.ts?worker&url";
import { RECORDER_NAME, type FromRecorder, type ToRecorder } from "./recorder-protocol";

export interface Take {
  /** Mono samples at the context's rate. */
  samples: Float32Array<ArrayBuffer>;
  /** AudioContext frame of samples[0]. */
  contextFrame: number;
  /** Frames lost to pool exhaustion (should be 0). */
  dropped: number;
}

/** Where a recording's audio comes from. */
export type InputSource = { node: AudioNode; latencySeconds: number; label: string };

export class Recorder {
  readonly node: AudioWorkletNode;
  private readonly ctx: AudioContext;
  private source: InputSource | null = null;
  private chunks: { data: Float32Array; frames: number; contextFrame: number }[] = [];
  private onStopped: ((dropped: number) => void) | null = null;
  /** Called for every captured chunk (for live waveforms). */
  onChunk: (data: Float32Array, frames: number, contextFrame: number) => void = () => {};

  private constructor(ctx: AudioContext, node: AudioWorkletNode) {
    this.ctx = ctx;
    this.node = node;
    node.port.onmessage = (e: MessageEvent<FromRecorder>) => this.onMessage(e.data);
  }

  static async create(ctx: AudioContext): Promise<Recorder> {
    await ctx.audioWorklet.addModule(processorUrl);
    const node = new AudioWorkletNode(ctx, RECORDER_NAME, {
      numberOfInputs: 1,
      numberOfOutputs: 0,
      channelCount: 1,
      channelCountMode: "explicit",
    });
    return new Recorder(ctx, node);
  }

  /** Ask for the microphone (once) and connect it. Processing that's meant
   *  for calls (echo cancellation, noise suppression, auto gain) is turned
   *  off: it colours music recordings. */
  async useMicrophone(): Promise<InputSource> {
    if (this.source) return this.source;
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        echoCancellation: false,
        noiseSuppression: false,
        autoGainControl: false,
        channelCount: 1,
      },
    });
    const track = stream.getAudioTracks()[0];
    // Chrome reports the capture latency; other browsers may not.
    const settings = track.getSettings() as MediaTrackSettings & { latency?: number };
    return this.setSource({
      node: this.ctx.createMediaStreamSource(stream),
      latencySeconds: settings.latency ?? 0,
      label: track.label || "microphone",
    });
  }

  /** Use any node as the input (tests, or a loopback check). */
  setSource(source: InputSource): InputSource {
    this.source?.node.disconnect(this.node);
    source.node.connect(this.node);
    this.source = source;
    return source;
  }

  get hasSource() {
    return this.source !== null;
  }

  get inputLatencySeconds() {
    return this.source?.latencySeconds ?? 0;
  }

  start() {
    this.chunks = [];
    this.send({ type: "start" });
  }

  /** Stop and assemble the take. Chunks are placed by their context frame,
   *  so any gap (dropped frames) stays a gap and later audio stays aligned. */
  stop(): Promise<Take> {
    return new Promise((resolve) => {
      this.onStopped = (dropped) => {
        const chunks = this.chunks;
        this.chunks = [];
        if (chunks.length === 0) {
          resolve({ samples: new Float32Array(0), contextFrame: 0, dropped });
          return;
        }
        const first = chunks[0].contextFrame;
        const last = chunks[chunks.length - 1];
        const samples = new Float32Array(last.contextFrame + last.frames - first);
        for (const c of chunks) samples.set(c.data.subarray(0, c.frames), c.contextFrame - first);
        resolve({ samples, contextFrame: first, dropped });
      };
      this.send({ type: "stop" });
    });
  }

  private onMessage(msg: FromRecorder) {
    if (msg.type === "chunk") {
      // Copy, then return the buffer to the worklet's pool.
      const data = msg.data.slice(0, msg.frames);
      this.chunks.push({ data, frames: msg.frames, contextFrame: msg.contextFrame });
      this.send({ type: "recycle", buffer: msg.data }, [msg.data.buffer]);
      this.onChunk(data, msg.frames, msg.contextFrame);
    } else if (msg.type === "stopped") {
      this.onStopped?.(msg.dropped);
      this.onStopped = null;
    }
  }

  private send(msg: ToRecorder, transfer: Transferable[] = []) {
    this.node.port.postMessage(msg, transfer);
  }
}
