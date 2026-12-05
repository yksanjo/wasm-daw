//! Real-time budget check: 16 tracks, every track with all 4 EQ bands and the
//! compressor active, rendered in 128-frame blocks.
//!
//! Opt-in (slow in debug builds, and timing is only meaningful in release):
//!   cargo test --release -p daw-engine --test perf -- --ignored --nocapture

use daw_engine::{Command, CompressorParams, Engine, EqBand, Track, MAX_TRACKS};
use std::time::Instant;

const SR: f32 = 48_000.0;
const BLOCK: usize = 128;

fn engine(with_fx: bool) -> Engine {
    let mut e = Engine::new(SR);
    let len = SR as usize * 20;
    for t in 0..MAX_TRACKS {
        let f = 0.01 + t as f32 * 0.003;
        let l: Vec<f32> = (0..len).map(|i| (i as f32 * f).sin() * 0.5).collect();
        let r: Vec<f32> = (0..len).map(|i| (i as f32 * f * 1.01).cos() * 0.5).collect();
        e.add_track(Track::stereo(l, r).unwrap()).unwrap();
        if with_fx {
            for (band, freq) in [100.0, 400.0, 2500.0, 8000.0].into_iter().enumerate() {
                let params = EqBand { freq, gain_db: 3.0, q: 1.0 };
                e.apply(Command::SetEqBand { track: t, band, params }).unwrap();
            }
            let params = CompressorParams { enabled: true, threshold_db: -20.0, ..Default::default() };
            e.apply(Command::SetCompressor { track: t, params }).unwrap();
        }
    }
    e.apply(Command::Play).unwrap();
    e
}

/// Average microseconds per block over ~10 s of audio.
fn time_blocks(e: &mut Engine) -> f64 {
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    for _ in 0..200 {
        e.process(&mut l, &mut r); // warm up
    }
    let blocks = (SR as usize * 10) / BLOCK;
    let start = Instant::now();
    for _ in 0..blocks {
        e.process(&mut l, &mut r);
    }
    std::hint::black_box(&l);
    start.elapsed().as_secs_f64() * 1e6 / blocks as f64
}

#[test]
#[ignore = "timing; run with --release -- --ignored"]
fn sixteen_tracks_with_full_fx_fit_the_budget() {
    let budget_us = BLOCK as f64 / SR as f64 * 1e6; // 2667 µs
    let dry = time_blocks(&mut engine(false));
    let wet = time_blocks(&mut engine(true));
    println!(
        "per {BLOCK}-frame block: dry {dry:.1} µs, full fx {wet:.1} µs \
         ({:.1}% of the {budget_us:.0} µs budget)",
        wet / budget_us * 100.0
    );
    if !cfg!(debug_assertions) {
        assert!(wet < budget_us * 0.25, "fx use {:.1}% of the budget", wet / budget_us * 100.0);
    }
}

#[test]
#[ignore = "timing; run with --release -- --ignored"]
fn pitch_correction_of_a_three_minute_take() {
    let n = SR as usize * 180;
    let x: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f32 / SR;
            let f = 220.0 * (1.0 + 0.01 * (t * 5.0).sin()); // vibrato
            (core::f32::consts::TAU * f * t).sin() * 0.3
        })
        .collect();
    let start = Instant::now();
    let y = daw_engine::correct_pitch(&[&x], SR, &Default::default());
    let secs = start.elapsed().as_secs_f64();
    println!("pitch-corrected 180 s of mono audio in {secs:.2} s");
    assert_eq!(y[0].len(), n);
}
