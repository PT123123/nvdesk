//! proctop sampler benchmarks.
//!
//! `ProcTopSampler::sample()` needs two snapshots at least 0.2s apart to diff
//! CPU/I/O counters, so the full sample benchmark warms a baseline then sleeps
//! before each measured call (that is why it is limited to a few seconds of
//! measurement time). The pure-formatting paths have no such constraint.

use criterion::{criterion_group, criterion_main, Criterion};
use nvdesk::proc_snapshot::{category_of, format_proctop, ProcTopSampler};
use std::time::Duration;

fn bench_category_of_known(c: &mut Criterion) {
    c.bench_function("proctop/category_of_known_images", |b| {
        b.iter(|| {
            for name in [
                "explorer.exe",
                "svchost.exe",
                "dwm.exe",
                "system",
                "memory compression",
                "chrome.exe",
            ] {
                criterion::black_box(category_of(name));
            }
        });
    });
}

fn bench_format_proctop(c: &mut Criterion) {
    c.bench_function("proctop/format_proctop", |b| {
        b.iter(|| {
            let _ = format_proctop();
        });
    });
}

/// One full process enumeration + diff. Includes a 0.3s sleep so the sample
/// does real work (the sampler ignores ticks closer than 0.2s).
fn bench_full_sample(c: &mut Criterion) {
    let mut group = c.benchmark_group("proctop_full");
    group.measurement_time(Duration::from_secs(6));
    group.bench_function("sample_64_rows", |b| {
        let mut sampler = ProcTopSampler::new();
        // Establish the baseline outside the measured region.
        let _ = sampler.sample(64);
        b.iter(|| {
            std::thread::sleep(Duration::from_millis(300));
            let _ = sampler.sample(64);
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_category_of_known,
    bench_format_proctop,
    bench_full_sample,
);
criterion_main!(benches);
