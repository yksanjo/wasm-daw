//! Enforces the real-time rule: `Engine::process` and `Engine::apply` must
//! never touch the allocator. A counting global allocator is armed only while
//! the audio-thread code runs.
//!
//! This file deliberately contains a single test so no other test thread can
//! allocate while the counter is armed.

use daw_engine::{Command, CompressorParams, Engine, EqBand, Track};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingAlloc;

static ARMED: AtomicBool = AtomicBool::new(false);
static EVENTS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ARMED.load(Ordering::Relaxed) {
            EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ARMED.load(Ordering::Relaxed) {
            EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ARMED.load(Ordering::Relaxed) {
            EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn process_and_apply_never_allocate() {
    let mut engine = Engine::new(48_000.0);
    for k in 0..4 {
        let len = 48_000 + k * 1000;
        let left: Vec<f32> = (0..len).map(|i| (i as f32 * 0.01).sin()).collect();
        let right: Vec<f32> = (0..len).map(|i| (i as f32 * 0.013).cos()).collect();
        engine.add_track(Track::stereo(left, right).unwrap()).unwrap();
    }
    let mut out_l = vec![0.0f32; 128];
    let mut out_r = vec![0.0f32; 128];

    ARMED.store(true, Ordering::SeqCst);
    let _ = engine.apply(Command::SetLoopRegion { start: 1000, end: 9000 });
    let _ = engine.apply(Command::SetLoopEnabled(true));
    let _ = engine.apply(Command::Play);
    for i in 0..2000usize {
        let t = i % 4;
        let _ = engine.apply(Command::SetVolume { track: t, value: (i % 10) as f32 / 10.0 });
        let _ = engine.apply(Command::SetPan { track: t, value: ((i % 21) as f32 - 10.0) / 10.0 });
        let _ = engine.apply(Command::SetMute { track: t, muted: i % 7 == 0 });
        let _ = engine.apply(Command::SetSolo { track: t, soloed: i % 11 == 0 });
        let _ = engine.apply(Command::SetVolume { track: 99, value: 1.0 }); // error path
        // Effects: EQ gains glide on and off, compressor toggles.
        let gain_db = if i % 300 < 150 { ((i % 25) as f32) - 12.0 } else { 0.0 };
        let _ = engine.apply(Command::SetEqBand {
            track: t,
            band: i % 4,
            params: EqBand { freq: 100.0 + (i % 50) as f32 * 150.0, gain_db, q: 1.0 },
        });
        let _ = engine.apply(Command::SetCompressor {
            track: t,
            params: CompressorParams {
                enabled: i % 200 < 120,
                threshold_db: -30.0,
                ratio: 4.0,
                ..Default::default()
            },
        });
        if i % 97 == 0 {
            let _ = engine.apply(Command::Seek((i * 37) as u64));
        }
        if i % 500 == 250 {
            let _ = engine.apply(Command::Pause);
        }
        if i % 500 == 260 {
            let _ = engine.apply(Command::Play);
        }
        engine.process(&mut out_l, &mut out_r);
    }
    let _ = engine.apply(Command::Stop);
    engine.process(&mut out_l, &mut out_r);
    ARMED.store(false, Ordering::SeqCst);

    assert_eq!(EVENTS.load(Ordering::SeqCst), 0, "allocator used on the audio path");
}
