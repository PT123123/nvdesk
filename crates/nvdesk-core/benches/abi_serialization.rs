//! ABI command construction and parsing benchmarks.
//!
//! Measures the cost of building NvCmd messages (the fixed-size pipe protocol)
//! including UTF-16 path packing, value packing, and round-trip decoding.

use criterion::{criterion_group, criterion_main, Criterion};
use nvdesk_bridge::abi::*;

fn bench_cmd_new(c: &mut Criterion) {
    c.bench_function("abi/new_set_media", |b| {
        b.iter(|| {
            let cmd = NvCmd::new(NV_SET_MEDIA);
            criterion::black_box(&cmd);
        });
    });
}

fn bench_cmd_with_path_ascii(c: &mut Criterion) {
    c.bench_function("abi/with_path_ascii", |b| {
        b.iter(|| {
            let cmd = NvCmd::new(NV_SET_MEDIA).with_path("C:\\Wallpapers\\nature\\sunset.jpg");
            criterion::black_box(&cmd);
        });
    });
}

fn bench_cmd_with_path_unicode(c: &mut Criterion) {
    c.bench_function("abi/with_path_unicode", |b| {
        b.iter(|| {
            let cmd = NvCmd::new(NV_SET_MEDIA).with_path("C:\\壁纸\\自然\\日落.jpg");
            criterion::black_box(&cmd);
        });
    });
}

fn bench_cmd_with_path_long(c: &mut Criterion) {
    // Proctop table rows use the full 2048-unit path buffer.
    let long = "x".repeat(1500);
    c.bench_function("abi/with_path_long_1500", |b| {
        b.iter(|| {
            let cmd = NvCmd::new(NV_TEXT_FEED).with_path(&long);
            criterion::black_box(&cmd);
        });
    });
}

fn bench_cmd_with_values(c: &mut Criterion) {
    let values: Vec<u16> = (0..1000).map(|i| (i % 1001) as u16).collect();
    c.bench_function("abi/with_values_1000", |b| {
        b.iter(|| {
            let cmd = NvCmd::new(NV_GRAPH_FEED).with_values(&values);
            criterion::black_box(&cmd);
        });
    });
}

fn bench_cmd_with_words(c: &mut Criterion) {
    let words: Vec<u32> = vec![
        150,    // processes
        2500,   // threads
        80000,  // handles
        120,    // cpu permille
        8000,   // mem used MB
        16000,  // mem total MB
        45,     // gpu permille
        982,    // disk KB/s
        120,    // net in
        80,     // net out
    ];
    c.bench_function("abi/with_words_proctop_stats", |b| {
        b.iter(|| {
            let cmd = NvCmd::new(NV_PROCTOP_STAT).with_words(&words);
            criterion::black_box(&cmd);
        });
    });
}

fn bench_cmd_roundtrip(c: &mut Criterion) {
    let original = NvCmd::new(NV_TEXT_FEED)
        .with_path("C:\\组件\\天气.txt")
        .with_a([3, 1, 0, 100]);
    c.bench_function("abi/path_roundtrip", |b| {
        b.iter(|| {
            let decoded = original.path_str();
            criterion::black_box(&decoded);
        });
    });
}

fn bench_describe_stats(c: &mut Criterion) {
    let mut stats = NvStats::default();
    stats.topology = NV_TOPOLOGY_LAYERED;
    stats.hooked = 1;
    stats.fps = 60;
    stats.frames = 12345;
    stats.dropped = 2;
    stats.priv_mb = 45;
    stats.cpu_permille = 35;
    stats.media_kind = NV_MEDIA_VIDEO;
    stats.paused = NV_PAUSE_FULLSCREEN | NV_PAUSE_LOCK;
    stats.decoder[0..6].copy_from_slice(&[0x4D, 0x00, 0x50, 0x00, 0x47, 0x00]); // "MPG"

    c.bench_function("abi/describe_stats", |b| {
        b.iter(|| {
            let text = describe_stats(&stats);
            criterion::black_box(&text);
        });
    });
}

criterion_group!(
    benches,
    bench_cmd_new,
    bench_cmd_with_path_ascii,
    bench_cmd_with_path_unicode,
    bench_cmd_with_path_long,
    bench_cmd_with_values,
    bench_cmd_with_words,
    bench_cmd_roundtrip,
    bench_describe_stats,
);
criterion_main!(benches);
