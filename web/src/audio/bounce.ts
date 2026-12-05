// Main-thread client for the bounce (export) worker, plus saving the file.
import type { BounceReply, BounceTrack } from "./bounce-worker";

export type { BounceTrack };
export type BounceResult = Extract<BounceReply, { wav: ArrayBuffer }>;

let worker: Worker | null = null;
let nextId = 1;
const pending = new Map<number, { resolve: (r: BounceResult) => void; reject: (e: Error) => void }>();

/** Start the worker with the already-compiled engine module (no refetch). */
export function initBounceWorker(module: WebAssembly.Module) {
  if (worker) return;
  worker = new Worker(new URL("./bounce-worker.ts", import.meta.url), { type: "module" });
  worker.postMessage({ type: "init", module });
  worker.onmessage = (e: MessageEvent<BounceReply>) => {
    const r = e.data;
    const p = pending.get(r.id);
    if (!p) return;
    pending.delete(r.id);
    if ("error" in r) p.reject(new Error(r.error));
    else p.resolve(r);
  };
  worker.onerror = (e) => {
    for (const p of pending.values()) p.reject(new Error(e.message || "export worker crashed"));
    pending.clear();
  };
}

/** Render the mix to a WAV. Track buffers are transferred (pass copies). */
export function bounce(sampleRate: number, tracks: BounceTrack[]): Promise<BounceResult> {
  if (!worker) return Promise.reject(new Error("export worker not started"));
  const id = nextId++;
  const transfer = tracks.flatMap((t) => (t.right ? [t.left.buffer, t.right.buffer] : [t.left.buffer]));
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    worker!.postMessage({ type: "bounce", id, sampleRate, tracks }, { transfer: transfer as ArrayBuffer[] });
  });
}

type Writable = { write(d: Blob): Promise<void>; close(): Promise<void>; abort(): Promise<void> };
type SavePicker = (opts: {
  suggestedName: string;
  types: { description: string; accept: Record<string, string[]> }[];
}) => Promise<{ name: string; createWritable(): Promise<Writable> }>;

/** Where an export goes: a file the user picked, or the Downloads folder. */
export interface SaveTarget {
  /** File name, or null if the browser decides (Downloads). */
  name: string | null;
  save(wav: ArrayBuffer): Promise<void>;
  /** Discard the (still empty) file if rendering failed. */
  cancel(): void;
}

/**
 * Ask where to save, *before* rendering: browsers only allow the "Save as"
 * dialog right after a click. Where supported (Chrome, Edge) you pick the
 * folder and name; elsewhere the file goes to Downloads. Resolves null if
 * the user cancelled.
 */
export async function chooseSaveTarget(suggestedName: string): Promise<SaveTarget | null> {
  const picker = (window as unknown as { showSaveFilePicker?: SavePicker }).showSaveFilePicker;
  if (picker) {
    try {
      const handle = await picker({
        suggestedName,
        types: [{ description: "WAV audio", accept: { "audio/wav": [".wav"] } }],
      });
      // Open the file now, while the click still counts as user activation.
      const w = await handle.createWritable();
      return {
        name: handle.name,
        save: async (wav) => {
          await w.write(new Blob([wav], { type: "audio/wav" }));
          await w.close();
        },
        cancel: () => void w.abort().catch(() => {}),
      };
    } catch (e) {
      if (e instanceof DOMException && e.name === "AbortError") return null;
      // Other failures (e.g. blocked in an iframe): fall back to a download.
    }
  }
  return {
    name: null,
    save: async (wav) => {
      const url = URL.createObjectURL(new Blob([wav], { type: "audio/wav" }));
      const a = document.createElement("a");
      a.href = url;
      a.download = suggestedName;
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 10_000);
    },
    cancel: () => {},
  };
}
