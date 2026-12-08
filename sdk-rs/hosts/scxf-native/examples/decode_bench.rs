//! Native decode time per frame: `cargo run --release --example decode_bench -- <frames.bin>`,
//! where the file holds u32-LE-length-prefixed SCXF frames (js/bench-frames.mjs writes one).
use std::time::Instant;

use safe_cex_scxf_native::Session;

fn main() {
    let path = std::env::args().nth(1).expect("frames file");
    let bytes = std::fs::read(path).expect("read frames");
    let mut frames = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("length")) as usize;
        frames.push(&bytes[at + 4..at + 4 + len]);
        at += 4 + len;
    }
    let mut samples = Vec::new();
    for _ in 0..9 {
        // A fresh session per round: every frame misses, as in a moving market.
        let mut session = Session::new();
        let started = Instant::now();
        let mut text = 0usize;
        for frame in &frames {
            session.decode(frame).expect("frame");
            text += session.arena().len();
        }
        samples.push((
            started.elapsed().as_secs_f64() * 1e3 / frames.len() as f64,
            text,
        ));
    }
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (ms, text) = samples[samples.len() / 2];
    println!(
        "{} frames, {:.4} ms per frame (median of 9), {} JSON bytes per frame",
        frames.len(),
        ms,
        text / frames.len()
    );
}
