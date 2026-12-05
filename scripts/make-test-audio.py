#!/usr/bin/env python3
"""Generate WAV files for verifying multi-track playback (stdlib only).

    python3 scripts/make-test-audio.py        # writes ./test-audio/

Null test: load noise-a.wav and noise-a-inverted.wav together. They contain
the same noise with opposite polarity (one stereo, one mono), so they cancel
to digital silence *only* if the engine plays them sample-aligned with equal
gain. A single-sample offset would be clearly audible.
"""
import math, os, random, struct, wave

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "test-audio")


def write(name, rate, channels, frames, float32=False):
    """frames: list of per-frame tuples of floats in [-1, 1]."""
    os.makedirs(OUT, exist_ok=True)
    path = os.path.join(OUT, name)
    if float32:
        # 32-bit float WAV (format 3). The `wave` module only writes integer
        # PCM, so write the header by hand. Float samples decode bit-exactly;
        # 16-bit PCM doesn't for a null test, because browsers scale positive
        # values by 1/32767 and negative values by 1/32768, so +x and -x
        # don't cancel exactly.
        data = b"".join(struct.pack(f"<{channels}f", *f) for f in frames)
        header = struct.pack("<4sI4s4sIHHIIHH4sI", b"RIFF", 36 + len(data), b"WAVE", b"fmt ", 16,
                             3, channels, rate, rate * channels * 4, channels * 4, 32, b"data", len(data))
        with open(path, "wb") as f:
            f.write(header + data)
    else:
        with wave.open(path, "wb") as w:
            w.setnchannels(channels)
            w.setsampwidth(2)
            w.setframerate(rate)
            w.writeframes(b"".join(
                struct.pack(f"<{channels}h", *(int(round(s * 32767)) for s in f)) for f in frames))
    kind = "32-bit float" if float32 else "16-bit"
    print(f"  {name:28} {rate} Hz, {'mono' if channels == 1 else 'stereo'}, {kind}, {len(frames) / rate:.2f} s")


def main():
    rng = random.Random(42)
    noise = [rng.uniform(-0.3, 0.3) for _ in range(48_000 * 4)]
    write("noise-a.wav", 48_000, 2, [(s, s) for s in noise], float32=True)
    write("noise-a-inverted.wav", 48_000, 1, [(-s,) for s in noise], float32=True)
    write("tone-440hz-44k1.wav", 44_100, 1,
          [(0.3 * math.sin(2 * math.pi * 440 * i / 44_100),) for i in range(44_100 * 3)])
    # Click every 0.5 s (120 bpm), left channel louder: easy to judge sync by ear.
    click = [0.0] * (48_000 * 4)
    for beat in range(8):
        for i in range(240):
            click[beat * 24_000 + i] = 0.8 * math.exp(-i / 40) * math.sin(2 * math.pi * 2000 * i / 48_000)
    write("clicks-120bpm.wav", 48_000, 2, [(c, c * 0.5) for c in click])


if __name__ == "__main__":
    print(f"writing to {os.path.normpath(OUT)}")
    main()
