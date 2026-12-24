//! Writes the TEAL-406 burst corpus: full and revision-2 frames side by side.
//! `cargo run --release --manifest-path sdk-rs/Cargo.toml -p safe-cex-engine --example scxf_delta_corpus -- <out.bin> <speed> [frames] [torture|small]`
//! `hosts/scxf-native/js/delta-bench.mjs` and `examples/decode_bench.rs` read it.
mod corpus;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [out, speed, rest @ ..] = args.as_slice() else {
        panic!("usage: scxf_delta_corpus <out.bin> <speed> [frames] [torture|small]");
    };
    let speed: usize = speed.parse().expect("speed");
    let frames: usize = rest.first().map_or(300, |n| n.parse().expect("frames"));
    let load = match rest.get(1).map(String::as_str) {
        Some("small") => corpus::SMALL,
        _ => corpus::TORTURE,
    };
    let corpus = corpus::corpus(load, speed, frames);
    let bytes = corpus::write(&corpus);
    std::fs::write(out, &bytes).expect("write corpus");
    println!(
        "wrote {frames} frames at {speed}x ({} bytes) to {out}",
        bytes.len()
    );
}
