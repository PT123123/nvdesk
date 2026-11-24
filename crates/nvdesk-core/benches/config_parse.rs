//! HCL configuration parsing benchmarks.
//!
//! Measures the cost of parsing a realistic full config vs. a minimal one,
//! covering the hcl-rs deserialization + validation + default-filling path.

use criterion::{criterion_group, criterion_main, Criterion};
use nvdesk_core::config;
use std::path::Path;

fn full_config() -> String {
    let pictures = Path::new("C:\\Users\\user\\Pictures");
    config::default_hcl(pictures)
}

fn minimal_config() -> &'static str {
    r#"renderer = "image"
image = { sources = [{ type = "directory", path = "C:\\Wallpapers" }] }
"#
}

fn bench_full_config(c: &mut Criterion) {
    let content = full_config();
    c.bench_function("config_parse/full_default_hcl", |b| {
        b.iter(|| {
            let _ = config::parse_from_str_with_warnings(&content, Path::new("test.hcl"))
                .expect("valid config");
        });
    });
}

fn bench_minimal_config(c: &mut Criterion) {
    let content = minimal_config();
    c.bench_function("config_parse/minimal", |b| {
        b.iter(|| {
            let _ = config::parse_from_str_with_warnings(content, Path::new("test.hcl"))
                .expect("valid config");
        });
    });
}

fn bench_default_hcl_generation(c: &mut Criterion) {
    c.bench_function("config_parse/default_hcl_string", |b| {
        b.iter(|| {
            let _ = config::default_hcl(Path::new("C:\\Users\\user\\Pictures"));
        });
    });
}

criterion_group!(
    benches,
    bench_full_config,
    bench_minimal_config,
    bench_default_hcl_generation
);
criterion_main!(benches);
