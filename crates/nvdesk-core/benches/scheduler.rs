//! Scheduler construction benchmark.
//!
//! `Scheduler::new` builds two `tokio::time::Interval`s and runs on every
//! config reload. The tick loop itself is pure tokio machinery (the daemon's
//! contribution is just the two periods), so only construction is measured.

use criterion::{criterion_group, criterion_main, Criterion};
use nvdesk_core::scheduler::Scheduler;
use std::time::Duration;

fn bench_scheduler_new(c: &mut Criterion) {
    // interval_at requires a Tokio runtime context; build it once outside the
    // measured region so the bench only pays for the two Interval allocations.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("tokio runtime");
    c.bench_function("scheduler/new", |b| {
        b.iter(|| {
            let _ = rt.block_on(async {
                Scheduler::new(Duration::from_secs(300), Duration::from_secs(3600))
            });
        });
    });
}

criterion_group!(benches, bench_scheduler_new);
criterion_main!(benches);
