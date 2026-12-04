//! `png` crate vs the fast-path PNG decoder.
//!
//! ```sh
//! cargo bench --bench png_decode -- path/to/dir
//! ```
//!
//! For every `.png` in the directory: checks both decoders produce identical RGBA8, and reports
//! median decode times plus the time to only inflate the IDAT stream (a lower bound).

use rayquad::texture::{bench_decode_png_fast, bench_decode_png_general};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const ITERATIONS: usize = 21;

fn median<T>(mut f: impl FnMut() -> T) -> Duration {
    std::hint::black_box(f());
    let mut times: Vec<Duration> = (0..ITERATIONS)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(f());
            start.elapsed()
        })
        .collect();
    times.sort();
    times[ITERATIONS / 2]
}

/// Inflates the concatenated IDAT data only (no unfiltering, no output image).
fn inflate_only(bytes: &[u8], out_len: usize) -> usize {
    let mut idat = Vec::new();
    let mut rest = &bytes[8..];
    while rest.len() >= 12 {
        let len = u32::from_be_bytes(rest[0..4].try_into().unwrap()) as usize;
        if &rest[4..8] == b"IDAT" {
            idat.extend_from_slice(&rest[8..8 + len]);
        }
        rest = &rest[12 + len..];
    }
    let mut out = vec![0u8; out_len];
    let mut d = fdeflate::Decompressor::new();
    d.ignore_adler32();
    d.read(&idat, &mut out, 0, true).unwrap().1
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn main() {
    let dir = std::env::args()
        .skip(1)
        .find(|arg| !arg.starts_with("--"))
        .map(PathBuf::from)
        .expect("usage: cargo bench --bench png_decode -- <dir>");
    let mut pngs: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "png"))
        .collect();
    pngs.sort();

    println!(
        "{:<34} {:>10} {:>9} {:>9} {:>9} {:>8}",
        "file", "dims", "png ms", "fast ms", "infl ms", "speedup"
    );
    let (mut t_png, mut t_fast, mut t_infl) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut skipped = 0;
    for path in &pngs {
        let bytes = std::fs::read(path).unwrap();
        let general = bench_decode_png_general(&bytes);
        let Some(fast) = bench_decode_png_fast(&bytes) else {
            skipped += 1;
            continue;
        };
        assert!(general == fast, "pixel mismatch: {}", path.display());

        // Filtered size upper bound: RGBA rows + filter byte.
        let filtered_len = (general.0 as usize * 4 + 1) * general.1 as usize;
        let tp = median(|| bench_decode_png_general(&bytes));
        let tf = median(|| bench_decode_png_fast(&bytes));
        let ti = median(|| inflate_only(&bytes, filtered_len));
        t_png += tp;
        t_fast += tf;
        t_infl += ti;
        println!(
            "{:<34} {:>10} {:>9.2} {:>9.2} {:>9.2} {:>7.2}x",
            path.file_name().unwrap().to_string_lossy(),
            format!("{}x{}", general.0, general.1),
            ms(tp),
            ms(tf),
            ms(ti),
            tp.as_secs_f64() / tf.as_secs_f64()
        );
    }
    println!(
        "TOTAL png {:.1} ms, fast {:.1} ms, inflate-only {:.1} ms, speedup {:.2}x ({} skipped: not fast-path)",
        ms(t_png),
        ms(t_fast),
        ms(t_infl),
        t_png.as_secs_f64() / t_fast.as_secs_f64(),
        skipped
    );
}
