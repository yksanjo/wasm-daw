// Main-thread handle for the engine worklet.
import wasmUrl from "../wasm/daw_engine_wasm_bg.wasm?url";
import processorUrl from "./engine-processor.ts?worker&url";
import { PROCESSOR_NAME, type FromWorklet, type ToWorklet } from "./protocol";

type Listener = (msg: FromWorklet) => void;

export class EngineNode {
  readonly node: AudioWorkletNode;
  /** The compiled engine module, also used on the main thread (resampling). */
  readonly module: WebAssembly.Module;
  private listeners = new Set<Listener>();

  private constructor(node: AudioWorkletNode, module: WebAssembly.Module) {
    this.node = node;
    this.module = module;
    node.port.onmessage = (e: MessageEvent<FromWorklet>) => {
      for (const l of this.listeners) l(e.data);
    };
  }

  /** Compile the Wasm here (main thread), then hand the compiled module to
   *  the worklet through processorOptions. Works while the context is still
   *  suspended; messages queue on the port until the processor runs. */
  static async create(ctx: AudioContext): Promise<EngineNode> {
    const [module] = await Promise.all([
      compileWasm(wasmUrl),
      ctx.audioWorklet.addModule(processorUrl),
    ]);
    const node = new AudioWorkletNode(ctx, PROCESSOR_NAME, {
      numberOfInputs: 0,
      numberOfOutputs: 1,
      outputChannelCount: [2],
      processorOptions: { module },
    });
    node.onprocessorerror = () => console.error("engine worklet crashed");
    return new EngineNode(node, module);
  }

  send(msg: ToWorklet, transfer: Transferable[] = []) {
    this.node.port.postMessage(msg, transfer);
  }

  on(listener: Listener): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Resolve with the next message matching `pred`. */
  next<T extends FromWorklet>(pred: (m: FromWorklet) => m is T): Promise<T> {
    return new Promise((resolve) => {
      const off = this.on((m) => {
        if (pred(m)) {
          off();
          resolve(m);
        }
      });
    });
  }
}

async function compileWasm(url: string): Promise<WebAssembly.Module> {
  try {
    return await WebAssembly.compileStreaming(fetch(url));
  } catch {
    // Some servers send the wrong MIME type; fall back to a buffered compile.
    const bytes = await (await fetch(url)).arrayBuffer();
    return WebAssembly.compile(bytes);
  }
}
