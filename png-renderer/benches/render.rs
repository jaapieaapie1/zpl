//! Renders each sample label a couple of thousand times and reports latency statistics for
//! drawing (`render`), PNG encoding (`encode`) and the whole parse-to-PNG pipeline.
//!
//! Run with `cargo bench -p png-renderer`. Set `BENCH_ITERS` to change the number of
//! measured renders per label (default 2000) and `BENCH_LABEL` to run one label only. With
//! `PNG_DIGEST=1` it instead prints a hash of the rendered pixels of every sample and compat
//! case at each resolution, to check that a change leaves the image identical; the hash is
//! of the decoded RGB pixels, so the PNG encoding itself may change.

use std::hash::{Hash, Hasher};
use std::hint::black_box;
use std::time::{Duration, Instant};

use png_renderer::PngRenderer;
use zpl_parser::Parser;
use zpl_state_manager::{Page, StateManager};

const LABELS: &[(&str, &str)] = &[
    ("jelle", include_str!("../../jelle.zpl")),
    ("labelary", include_str!("../../labelary.zpl")),
    ("test", include_str!("../../test.zpl")),
];

const WARMUP: usize = 50;

fn main() {
    if std::env::var_os("PNG_DIGEST").is_some() {
        return digest();
    }
    let iters: usize = std::env::var("BENCH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    let only = std::env::var("BENCH_LABEL").ok();

    println!("{iters} renders per label, {WARMUP} warmup\n");
    println!(
        "{:<10} {:<9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>10} {:>8}",
        "label", "stage", "mean", "median", "p99", "min", "max", "renders/s", "bytes"
    );

    for &(name, zpl) in LABELS {
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        let page = prepare(zpl, 8).swap_remove(0);
        let image = render(&page);
        let bytes = png_renderer::encode_png(&image).unwrap().len();

        let samples = measure(iters, || {
            black_box(render(black_box(&page)));
        });
        report(name, "render", &samples, bytes);

        let samples = measure(iters, || {
            black_box(png_renderer::encode_png(black_box(&image)).unwrap());
        });
        report(name, "encode", &samples, bytes);

        let samples = measure(iters, || {
            let page = prepare(black_box(zpl), 8).swap_remove(0);
            black_box(png_renderer::encode_png(&render(&page)).unwrap());
        });
        report(name, "pipeline", &samples, bytes);
    }
}

fn prepare(zpl: &str, dpmm: u32) -> Vec<Page> {
    let mut state = StateManager::new();
    state.set_dpmm(dpmm);
    state.process_pages(Parser::with_dpmm(zpl, dpmm).parse().unwrap_or_default())
}

fn render(page: &Page) -> image::RgbImage {
    PngRenderer::for_page(&page.setup, false).render(&page.instructions)
}

fn digest() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let mut files: Vec<_> = std::fs::read_dir(format!("{root}/compat/cases"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "zpl"))
        .collect();
    for f in ["jelle.zpl", "labelary.zpl", "test.zpl"] {
        files.push(format!("{root}/{f}").into());
    }
    files.sort();
    let mut all = std::collections::hash_map::DefaultHasher::new();
    for file in files {
        let zpl = String::from_utf8_lossy(&std::fs::read(&file).unwrap()).into_owned();
        for dpmm in [6, 8, 12, 24] {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for page in prepare(&zpl, dpmm) {
                let png = png_renderer::encode_png(&render(&page)).unwrap();
                let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
                (decoded.dimensions(), decoded.as_raw()).hash(&mut h);
            }
            let d = h.finish();
            d.hash(&mut all);
            println!("{d:016x} {} {dpmm}", file.file_name().unwrap().to_string_lossy());
        }
    }
    println!("{:016x} ALL", all.finish());
}

fn measure(iters: usize, mut f: impl FnMut()) -> Vec<Duration> {
    for _ in 0..WARMUP {
        f();
    }
    let mut samples: Vec<Duration> = (0..iters)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect();
    samples.sort_unstable();
    samples
}

fn report(name: &str, stage: &str, samples: &[Duration], bytes: usize) {
    let total: Duration = samples.iter().sum();
    let mean = total / samples.len() as u32;
    let pct = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
    println!(
        "{:<10} {:<9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>10.0} {:>8}",
        name,
        stage,
        fmt(mean),
        fmt(pct(0.5)),
        fmt(pct(0.99)),
        fmt(samples[0]),
        fmt(samples[samples.len() - 1]),
        samples.len() as f64 / total.as_secs_f64(),
        bytes,
    );
}

fn fmt(d: Duration) -> String {
    format!("{:.1}µs", d.as_secs_f64() * 1e6)
}
