# wasm-daw

A minimal browser DAW. All audio processing runs in a Rust engine compiled to
WebAssembly and driven from an `AudioWorklet`.

> Status: **step 4 of 5** is done. Dropped files appear as waveform lanes
> on a canvas timeline with a moving playhead and click/drag seeking, and
> they play back sample-aligned through the Rust engine in an AudioWorklet.
> The collaboration crate (`crates/collab`, iroh) is built and tested
> natively. **Recording** also works: press ● Rec (or R) to record the
> microphone into a new track while the others play. Next: volume, pan,
> mute, solo and loop controls (step 5).

## Layout

```
Cargo.toml              Cargo workspace
crates/engine/          pure-Rust audio engine (zero dependencies, no web/wasm)
  src/engine.rs         Engine + Command enum, process(), click-free start/stop
  src/mixer.rs          sums tracks: volume, pan, mute, solo
  src/track.rs          stereo f32 samples + smoothed per-channel gains
  src/transport.rs      sample-accurate playhead, seek, loop region
  src/pan.rs            equal-power pan law
  src/smoother.rs       linear parameter ramps (de-clicking)
  src/peaks.rs          min/max waveform overview for drawing
  src/resample.rs       offline windowed-sinc sample-rate conversion (load time)
  tests/no_alloc.rs     proves process()/apply() never touch the allocator
crates/collab/          peer-to-peer session sharing over iroh (no engine dependency)
  src/model.rs          shared session CRDT: tracks, volume/pan/mute, loop, transport
  src/proto.rs          signed gossip messages
  src/net.rs            Collab: iroh-gossip for edits, iroh-blobs for audio files
  tests/two_peers.rs    two real peers on loopback: catch-up, edits, file transfer
crates/engine-wasm/     thin wasm-bindgen wrapper (WasmEngine), built with wasm-pack
.cargo/config.toml      enables WebAssembly SIMD (+simd128) for wasm builds
web/                    Vite + TypeScript frontend
  src/audio/engine-processor.ts   AudioWorkletProcessor hosting the Wasm engine
  src/audio/engine-node.ts        main thread: compile Wasm, create the worklet node
  src/audio/protocol.ts           typed UI <-> worklet messages
  src/audio/text-codec-polyfill.ts  TextDecoder/Encoder for the worklet scope
  src/audio/recorder-processor.ts AudioWorkletProcessor capturing the mic (no allocation)
  src/audio/recorder.ts           main thread: getUserMedia, take assembly, latency compensation
  src/audio/loader.ts             decodeAudioData + sample-rate guard (main thread)
  src/ui/timeline.ts              canvas: ruler, waveform lanes, playhead, seek
  src/main.ts                     drop zone, track headers, transport
  src/wasm/                       wasm-pack output (generated, git-ignored)
scripts/make-test-audio.py        generates verification WAVs into test-audio/
```

## Loading files

```
drop / choose files ─► file.arrayBuffer() ─► ctx.decodeAudioData()         (main thread)
   ─► first two channels .slice()  ─► [rate ≠ ctx rate? Rust resample()]   (main thread, Wasm)
   ─► port.postMessage({addTrack, left, right}, [transfer buffers])        (moved, not copied)
   ─► worklet onmessage: engine.add_track(left, right)                     (one copy into Wasm
                                                                             memory, preallocated)
   ─► {trackAdded} ─► UI
```

- **Sample rates.** Browsers' `decodeAudioData` already converts to the
  AudioContext's rate, so in a browser the Rust resampler is a guard that
  normally doesn't trigger. It's the real path for native hosts.
  `daw_engine::resample` is a 32-tap Blackman-windowed sinc with an
  oversampled kernel table, automatic anti-alias cutoff when downsampling,
  and exact timing preservation (tested: < −70 dB error, > 60 dB alias
  rejection, impulses land on the exact sample). It never runs on the audio
  thread.
- **Real time.** Adding a track allocates in the worklet's *message
  handler*, never in `process()`. Known limitation: a very long file copied
  into Wasm memory during playback can cause a brief dropout on that block,
  because the copy runs on the audio thread. Chunked uploads would fix that
  if it ever matters.
- Files load one at a time (bounded memory). Files with more than 2 channels
  use the first two. Undecodable files show an error in their row. Playback
  stops by itself at the end of the longest track.

## Recording

```
mic ─► MediaStreamSource ─► recorder worklet ─► 4096-frame chunks (pool of 32, preallocated)
                                 │  transferred ─► main thread copies, returns the buffer
                                 └─ each chunk tagged with its AudioContext frame (currentFrame)
engine worklet ─► playhead reports carry {timeline frame, AudioContext frame}
on stop: take start = timeline frame at the take's first context frame
                      − (baseLatency + outputLatency + mic latency + manual offset)
         ─► addTrack({left: take, start}) ─► engine track with a start offset
```

- **Sample-accurate placement.** Both worklets share the AudioContext's
  frame counter, so the recorder's chunks map exactly onto the engine's
  timeline. Latency compensation then shifts the take earlier by the time
  it took the backing track to reach your ears plus the time your voice took
  to reach the engine. If takes still sound late or early on your setup,
  adjust the **ms** box (saved in the browser).
- **Engine change:** tracks have a start offset (`Track::with_start`).
  Rendering is sample-exact at any block size (unit-tested), and a
  wrapper test checks that a take placed at frame 1000 cancels a backing
  track containing its inverse.
- **Real time.** The recorder worklet never allocates: chunks come from a
  preallocated pool, and the main thread returns each buffer after copying
  it. If the main thread stalls for seconds and the pool runs dry, frames
  are counted and reported instead of allocating.
- The mic is captured mono, with the browser's echo cancellation, noise
  suppression and auto gain off (they're meant for calls and colour music).
  Use headphones: the mic isn't monitored, and speakers would bleed into
  the take. Seeking is disabled while recording; playback keeps going past
  the end of the other tracks until you stop.

## Audio pipeline

```
main thread                                  audio thread (AudioWorklet)
───────────                                  ───────────────────────────
WebAssembly.compileStreaming(.wasm) ──┐
                                      └─ processorOptions.module ─► initSync({ module })
                                                                     new WasmEngine(sampleRate)
UI ── port.postMessage({type:"setVolume"…}) ─► queue ─► applied at start of next process()
                                                         engine.process(128)
                                                         out[ch].set(Float32Array view of Wasm memory)
UI ◄── {type:"playhead", frame} (≤ 30/s) ─────────────── every sampleRate/30 frames
```

- **Zero-copy output.** `WasmEngine` owns two preallocated output buffers.
  JS calls `process(frames)` and copies the result into the worklet outputs
  through `Float32Array` views at `left_ptr()`/`right_ptr()`. Passing slices
  through wasm-bindgen instead would call the Wasm allocator on every block.
  The views are rebuilt only if Wasm memory grows.
- **Two kinds of messages.** Real-time commands (transport, mixer) are queued
  and applied at the start of the next block. Setup messages that allocate
  (`addTrack`) run in the worklet's message handler, between render
  callbacks.
- **Worklet scope quirks.** `AudioWorkletGlobalScope` may lack
  `TextDecoder`, which the wasm-bindgen glue creates when it loads. A tiny
  polyfill is imported first. Vite bundles the processor with
  `?worker&url` as an ES module (`worker.format: "es"`).
- **SIMD.** With `+simd128`, the mixer's steady-state loops auto-vectorize
  (the release `.wasm` contains `f32x4` instructions; check with
  `wasm-dis … | grep f32x4`).

## Run it

One shot (builds the engine, starts the server, opens the browser):

```sh
cd ~/wasm-daw/web && npm start
```

Or step by step:

```sh
cd web
npm install
npm run wasm        # wasm-pack build → web/src/wasm  (re-run after Rust changes)
npm run dev         # open the printed URL (http://localhost:5173)
```

Click anywhere to enable audio (browsers require a gesture), then drop audio
files on the page or use **Choose files…**. **Space** toggles play/pause.

### Verify step 4

Load the files from `scripts/make-test-audio.py` (see below), or any songs.

| Try | Expected |
|-----|----------|
| Load 2–4 files | One coloured lane per file, with its waveform drawn to scale against the ruler; shorter files end early |
| Press Play (or Space) | The white playhead glides smoothly; the time readout matches the ruler |
| Click or drag on the timeline | The playhead jumps there; with `clicks-120bpm.wav`, clicking exactly on a click mark plays the click immediately |
| Seek while paused, then Play | Playback starts from the seek point; Enter (Stop) rewinds to 0 |
| Hover over the timeline | A thin line and a time tag show where a click would seek |

The worklet reports the playhead ≤ 30×/s (and not at all while paused). The
timeline interpolates between reports so the line moves at display rate.
Waveform overviews (min/max per 256 frames) are computed in Rust at load
time, before the samples are handed to the worklet.

### Verify recording

| Try | Expected |
|-----|----------|
| Load a backing track, put on headphones, press **● Rec** (or R) | The browser asks for the mic once; playback starts from the playhead and a red lane grows as you sing |
| Press **■ Stop rec**, Space, or R again | Recording stops and playback pauses; the take becomes a normal coloured lane, "mic · length · at position" |
| Play it back | Your vocal sits in time with the backing track |
| Clap along to `clicks-120bpm.wav` while recording, then zoom in on the waveform | The take's claps line up with the click marks; if they're consistently late, raise the ms offset |
| Deny the mic permission | A red message explains how to allow it; nothing else breaks |

Automated check (done in Chrome during development): with the engine
output looped into the recorder and compensation forced to 0, every
click in a 3 s take landed on exactly the expected sample, across 36
chunks.

### Verify step 3

```sh
python3 scripts/make-test-audio.py    # → test-audio/*.wav
```

| Try | Expected |
|-----|----------|
| Load `clicks-120bpm.wav` plus any song | Both play together from 0; Stop rewinds; playback stops by itself at the end |
| **Null test:** load `noise-a.wav` alone, press Play | Loud noise; the level meter sits around −18 dBFS |
| …then add `noise-a-inverted.wav` (same noise, inverted, mono) and press Play | **Total silence.** They cancel exactly only if both tracks start on the same frame with identical gain; a one-sample offset would be loud |
| Load `tone-440hz-44k1.wav` (a 44.1 kHz file) | Length shows 0:03.000 and it sounds at the correct pitch (no chipmunk effect) |
| Drop a non-audio file | Its row says "can't decode this file", and other tracks are unaffected |

The null-test files are 32-bit float WAVs on purpose. Browsers decode
16-bit PCM asymmetrically (positive samples ÷ 32767, negative ÷ 32768), so
16-bit `+x`/`−x` leave a −90 dB residual even when perfectly aligned.

Rust tests:

```sh
cargo test -p daw-engine        # includes resampler tests
cargo test -p daw-engine-wasm   # includes a sample-aligned null test of the wrapper
```

## Collaboration (iroh)

The engine stays free of networking. Collaboration runs on the **main thread**
in a separate Wasm module, because an AudioWorklet can't open network
connections:

```
 peer A (browser)                                   peer B (browser)
 UI ─edit─► collab.wasm ══ iroh-gossip (relay) ══► collab.wasm ─Change─► UI ─cmd─► worklet engine
                 ║                                     ▲
                 ╚══ iroh-blobs: original audio file ══╝  (by BLAKE3 hash)
```

- **Session model** (`model.rs`): tracks are add-only, with ids
  `(author, n)`. Volume, pan, mute, the loop region and the transport are
  last-writer-wins registers with Lamport stamps. Replicas converge regardless
  of message order, and new neighbours exchange full snapshots.
- **Transport is shared state, not commands**: `{playing, anchor_seconds,
  anchor_wall_ms}`. Each peer computes the playhead from its wall clock, so a
  late joiner starts at the right position automatically.
- **Solo is not shared.** It's a personal monitoring tool, so it stays local.
- **Audio files** go over iroh-blobs as the *original encoded file*: smaller
  than PCM, and each peer decodes it at its own sample rate. They're fetched
  from the owner or any neighbour that has the file, and verified while
  streaming.
- Positions are in seconds, because peers may run at different sample rates.

```sh
cargo test -p daw-collab     # unit tests + two real iroh peers on loopback
```

## Engine design

- **`Engine::process(&mut self, out_left, out_right)`** overwrites one block
  of output. Hosts call it every 128-frame AudioWorklet quantum, but any block
  size works.
- **`Engine::apply(Command)`** takes small `Copy` commands (`Play`, `Pause`,
  `Stop`, `Seek(frame)`, `SetLoopRegion`, `SetLoopEnabled`, `SetVolume`,
  `SetPan`, `SetMute`, `SetSolo`). The host applies queued commands at the
  start of each block.
- **Real-time safety**: `process` and `apply` never allocate, lock, or log.
  Track storage is preallocated (`MAX_TRACKS = 16`), and errors are a `Copy`
  enum. `tests/no_alloc.rs` enforces this with a counting global allocator.
- **Smoothing**: volume, pan, mute, and solo changes ramp each track's
  per-channel gain linearly over 5 ms (`DEFAULT_SMOOTHING_MS`). Play and stop
  use a 5 ms master fade, so the transport never clicks.
- **Pan law**: equal-power (`L = cos θ`, `R = sin θ`, `θ = (pan+1)·π/4`), so
  centre is −3 dB per side. On stereo tracks it works as a constant-power
  balance control.
- **Looping**: the loop region is half-open, `[start, end)`. Blocks are split
  at the loop boundary, so wraps are sample-accurate even when a short loop
  wraps several times inside one block. Seeking past the loop end plays on
  without wrapping.
- **Volume** is linear gain, clamped to `0..=2` (+6 dB).
- Samples must already be at the engine's sample rate. Resampling happens at
  load time (step 3).

## Setup

| Tool | Needed for | Install |
|------|-----------|---------|
| Rust (stable, ≥ 1.75) | everything | https://rustup.rs |
| `wasm32-unknown-unknown` target | step 2+ | `rustup target add wasm32-unknown-unknown` |
| wasm-pack | step 2+ | `cargo install wasm-pack` |
| Node.js ≥ 18 | step 2+ | https://nodejs.org |

## Effects (EQ, compressor, pitch correction)

Click **FX** on a track to open its effects panel. Speed and zero added
latency are the design rules:

| Effect | Where it runs | Latency | Cost |
|---|---|---|---|
| 4-band EQ (`eq.rs`, `biquad.rs`): low shelf, 2 bells, high shelf | audio thread, per track | none (IIR) | a band at 0 dB is skipped |
| Compressor (`compressor.rs`): feedforward, soft knee, stereo-linked | audio thread, per track | none (no look-ahead) | gain maths every 16 samples; off = free |
| Pitch correction (`pitch.rs`): YIN detection + PSOLA shift | Web Worker, after the take | none at playback | 0 during playback |

Order per track: EQ → compressor → volume/pan. Parameter changes glide, so
moving a knob doesn't click. Pitch correction always starts from the
original audio (kept on the main thread), so re-applying never compounds
and **Restore original** is exact.

Measured: 16 tracks with all EQ bands and the compressor on use **4.8% of
the real-time budget in the browser** (129 µs per 128-frame block vs
2667 µs). Pitch-correcting a 3-minute take takes ~0.8 s (native).

```sh
cargo test --release -p daw-engine --test perf -- --ignored --nocapture
```

## Export (bounce)

**⤓ Export WAV** renders the whole song, from 0:00 to the end of the last
track, to a 24-bit stereo WAV at the session's sample rate. The file
includes every track's volume, EQ, compressor and pitch correction, so it
matches what you hear. It's rendered by a separate copy of the engine in
a Web Worker (`bounce-worker.ts`, `Engine::bounce`), faster than real
time, so the audio thread is never touched. Chrome and Edge show a
"Save as" dialog; other browsers save to Downloads. If the mix would clip,
it's lowered to a −0.3 dBFS peak and the status line says by how much.

## Run the engine tests

```sh
cargo test -p daw-engine
cargo clippy --all-targets   # should print no warnings
```

## Dependencies

The engine has **no** dependencies.

`daw-engine-wasm`: only `wasm-bindgen` (the JS ↔ Wasm bridge).

`web/` (dev only, nothing ships at runtime): `vite` (dev server and bundler;
handles the worklet + Wasm assets) and `typescript`.

`daw-collab`:

| Crate | Why |
|-------|-----|
| `iroh` (tls-ring) | endpoints, NAT traversal/relays, QUIC; builds for wasm32 |
| `iroh-gossip` | session edits: topic membership + broadcast |
| `iroh-blobs` (no default features, in-memory store) | content-addressed audio file transfer |
| `iroh-base`, `iroh-tickets` | keys/signatures, `session…` tickets |
| `serde`, `postcard` | wire format |
| `tokio` (sync only), `n0-future`, `bytes`, `anyhow` | channels, runtime-agnostic tasks, buffers, errors |

Building `daw-collab` for wasm needs a clang that can target wasm, for
`ring`. On macOS: `brew install llvm`, then set
`CC_wasm32_unknown_unknown=$(brew --prefix llvm)/bin/clang`.
