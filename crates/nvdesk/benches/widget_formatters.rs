//! Desktop widget text-formatter benchmarks.
//!
//! These functions run on every refresh tick of their widget, so the cost per
//! call is what matters (the daemon calls them a few times per second at most,
//! but the calendar grid and disk enumeration touch more allocations).

use criterion::{criterion_group, criterion_main, Criterion};
use nvdesk::widget_formatters::*;
use windows_sys::Win32::Foundation::SYSTEMTIME;

fn today() -> SYSTEMTIME {
    // 2026-11-24 (Tuesday) — the date the benches were written; any date works.
    SYSTEMTIME {
        wYear: 2026,
        wMonth: 11,
        wDayOfWeek: 2,
        wDay: 24,
        wHour: 12,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    }
}

fn bench_calendar_date_line(c: &mut Criterion) {
    let st = today();
    c.bench_function("widget/calendar_date_line", |b| {
        b.iter(|| {
            let _ = calendar_date_line(&st);
        });
    });
}

fn bench_calendar_month_grid(c: &mut Criterion) {
    let st = today();
    c.bench_function("widget/calendar_month_grid", |b| {
        b.iter(|| {
            let _ = calendar_month_grid(&st);
        });
    });
}

fn bench_countdown_line_future(c: &mut Criterion) {
    let st = today();
    c.bench_function("widget/countdown_line_future", |b| {
        b.iter(|| {
            let _ = countdown_line("2027-01-01 元旦", &st);
        });
    });
}

fn bench_countdown_line_invalid(c: &mut Criterion) {
    let st = today();
    c.bench_function("widget/countdown_line_invalid", |b| {
        b.iter(|| {
            let _ = countdown_line("not-a-date", &st);
        });
    });
}

fn bench_format_uptime(c: &mut Criterion) {
    c.bench_function("widget/format_uptime_9days", |b| {
        b.iter(|| {
            let _ = format_uptime(9 * 86_400_000 + 3 * 3_600_000 + 42_000);
        });
    });
}

fn bench_network_line(c: &mut Criterion) {
    let curr = (15_234_567_890, 9_876_543_210);
    let prev = (15_234_000_000, 9_876_000_000);
    c.bench_function("widget/network_line", |b| {
        b.iter(|| {
            let _ = network_line(curr, prev, 2.0);
        });
    });
}

/// disk_lines enumerates A:..Z: each call (cheap GetDriveTypeW per letter).
fn bench_disk_lines_all(c: &mut Criterion) {
    c.bench_function("widget/disk_lines_all_drives", |b| {
        b.iter(|| {
            let _ = disk_lines("");
        });
    });
}

fn bench_battery_line(c: &mut Criterion) {
    c.bench_function("widget/battery_line", |b| {
        b.iter(|| {
            let _ = battery_line();
        });
    });
}

fn bench_days_from_civil(c: &mut Criterion) {
    c.bench_function("widget/days_from_civil", |b| {
        b.iter(|| {
            let year = criterion::black_box(2027i32);
            let month = criterion::black_box(1u32);
            let day = criterion::black_box(1u32);
            let _ = days_from_civil(year, month, day);
        });
    });
}

criterion_group!(
    benches,
    bench_calendar_date_line,
    bench_calendar_month_grid,
    bench_countdown_line_future,
    bench_countdown_line_invalid,
    bench_format_uptime,
    bench_network_line,
    bench_disk_lines_all,
    bench_battery_line,
    bench_days_from_civil,
);
criterion_main!(benches);
