// Main-thread client for the pitch-correction worker.
import type { PitchReply, PitchRequest } from "./pitch-worker";

export type PitchJob = Omit<PitchRequest, "id">;
export type PitchResult = { left: Float32Array<ArrayBuffer>; right?: Float32Array<ArrayBuffer>; ms: number };

let worker: Worker | null = null;
let nextId = 1;
const pending = new Map<number, { resolve: (r: PitchResult) => void; reject: (e: Error) => void }>();

/** Start the worker with the already-compiled engine module (no refetch). */
export function initPitchWorker(module: WebAssembly.Module) {
  if (worker) return;
  worker = new Worker(new URL("./pitch-worker.ts", import.meta.url), { type: "module" });
  worker.postMessage({ type: "init", module });
  worker.onmessage = (e: MessageEvent<PitchReply>) => {
    const r = e.data;
    const p = pending.get(r.id);
    if (!p) return;
    pending.delete(r.id);
    if ("error" in r) p.reject(new Error(r.error));
    else p.resolve(r);
  };
  worker.onerror = (e) => {
    for (const p of pending.values()) p.reject(new Error(e.message || "pitch worker crashed"));
    pending.clear();
  };
}

/** Correct a copy of the audio. The input arrays are transferred (pass copies). */
export function correctPitch(job: PitchJob): Promise<PitchResult> {
  if (!worker) return Promise.reject(new Error("pitch worker not started"));
  const id = nextId++;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    const transfer = job.right ? [job.left.buffer, job.right.buffer] : [job.left.buffer];
    worker!.postMessage({ type: "correct", id, ...job }, { transfer: transfer as ArrayBuffer[] });
  });
}
