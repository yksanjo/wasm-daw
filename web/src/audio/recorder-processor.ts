// AudioWorkletProcessor that captures its input (the microphone) into
// preallocated chunks and hands full chunks to the main thread.
//
// Real-time rules: no allocation in process(). All chunk buffers are created
// up front; a full chunk is *transferred* to the main thread, which copies it
// and transfers the buffer back ("recycle"). If the pool ever runs dry
// (main thread stalled for seconds), frames are counted as dropped instead
// of allocating.
import {
  CHUNK_FRAMES,
  POOL_SIZE,
  RECORDER_NAME,
  type FromRecorder,
  type ToRecorder,
} from "./recorder-protocol";

declare const currentFrame: number;
declare function registerProcessor(name: string, ctor: unknown): void;
declare class AudioWorkletProcessor {
  readonly port: MessagePort;
  constructor(options?: unknown);
}

class RecorderProcessor extends AudioWorkletProcessor {
  private readonly pool: Float32Array<ArrayBuffer>[] = [];
  private chunk: Float32Array<ArrayBuffer> | null = null;
  private fill = 0;
  private chunkStart = 0; // context frame of chunk[0]
  private recording = false;
  private dropped = 0;

  constructor(options: unknown) {
    super(options);
    for (let i = 0; i < POOL_SIZE; i++) this.pool.push(new Float32Array(CHUNK_FRAMES));
    this.port.onmessage = (e: MessageEvent<ToRecorder>) => {
      const msg = e.data;
      if (msg.type === "start") {
        this.recording = true;
        this.dropped = 0;
      } else if (msg.type === "stop") {
        if (this.recording) {
          this.recording = false;
          this.flush();
          this.post({ type: "stopped", dropped: this.dropped });
        }
      } else if (msg.type === "recycle") {
        this.pool.push(msg.buffer);
      }
    };
  }

  private post(msg: FromRecorder, transfer: Transferable[] = []) {
    this.port.postMessage(msg, transfer);
  }

  private flush() {
    if (this.chunk && this.fill > 0) {
      const data = this.chunk;
      this.post({ type: "chunk", data, frames: this.fill, contextFrame: this.chunkStart }, [data.buffer]);
    } else if (this.chunk) {
      this.pool.push(this.chunk);
    }
    this.chunk = null;
    this.fill = 0;
  }

  process(inputs: Float32Array[][]): boolean {
    if (!this.recording) return true;
    // Mono capture: the mic's first channel. No input yet (stream starting)
    // still advances time, as silence, so the take stays aligned.
    const input = inputs[0]?.[0];
    const frames = input?.length ?? 128;
    let i = 0;
    while (i < frames) {
      if (!this.chunk) {
        const next = this.pool.pop();
        if (!next) {
          this.dropped += frames - i;
          return true;
        }
        this.chunk = next;
        this.fill = 0;
        this.chunkStart = currentFrame + i;
      }
      const n = Math.min(frames - i, CHUNK_FRAMES - this.fill);
      // Plain loop: subarray() would allocate a view object per block.
      const c = this.chunk;
      if (input) for (let k = 0; k < n; k++) c[this.fill + k] = input[i + k];
      else c.fill(0, this.fill, this.fill + n);
      this.fill += n;
      i += n;
      if (this.fill === CHUNK_FRAMES) this.flush();
    }
    return true;
  }
}

registerProcessor(RECORDER_NAME, RecorderProcessor);
