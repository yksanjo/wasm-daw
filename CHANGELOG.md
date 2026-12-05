# Changelog

All notable changes to wasm-daw, newest first.

## 2026-12-05

- WAV export: bounce the whole mix to a 24-bit stereo WAV, rendered offline by a second engine in a Web Worker, with TPDF dither and a -0.3 dBFS peak ceiling. Chrome and Edge get a save-as dialog.
- Hard-tune pitch correction: instant-snap retune with note hysteresis and gap bridging, with Natural, Tight and Hard presets and a Hold control.
- Per-track effects: volume fader, 4-band EQ, compressor with a gain-reduction meter, and pitch correction (YIN + PSOLA) rendered offline after the take, with restore-original. An EQ band at 0 dB and a bypassed compressor cost nothing.

## 2026-12-04

- First commit: a DAW that opens in a browser tab. Rust audio engine compiled to WebAssembly and driven from an AudioWorklet: waveform lanes on a timeline, click to seek, and mic recording into new tracks with latency compensation. No install, no account.
