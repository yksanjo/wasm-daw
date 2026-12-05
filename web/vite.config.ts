import { defineConfig } from "vite";

export default defineConfig({
  // The AudioWorklet is bundled as a worker script; it must stay an ES module
  // because the wasm-bindgen glue uses `import.meta`.
  worker: { format: "es" },
  build: { target: "es2022" },
});
