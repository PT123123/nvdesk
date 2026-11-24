//! Image pipeline benchmarks: cache-key hashing and format detection.
//!
//! The pipeline itself (`prepare_for_output`) does disk I/O + full decode,
//! which is not a stable microbenchmark target. Instead we measure the two
//! hot CPU paths that run on every prefetch:
//!   1. streaming blake3 cache-key computation (reads the file)
//!   2. extension → OutputFormat mapping (runs before every hash)

use criterion::{criterion_group, criterion_main, Criterion};
use image::{ImageBuffer, Rgba};
use nvdesk_core::config::{ImageConfig, NvdeskConfig, OutputFormat, RendererMode, UpdaterConfig};
use nvdesk_core::cache::CacheManager;
use std::fs;
use std::path::Path;
use std::time::Duration;

fn test_config(base: &Path) -> NvdeskConfig {
    NvdeskConfig {
        image: ImageConfig {
            timer: Duration::from_secs(300),
            remote_update_timer: Duration::from_secs(3600),
            sources: Vec::new(),
            format: OutputFormat::Jpg,
            jpeg_quality: 90,
        },
        updater: UpdaterConfig {
            enabled: false,
            check_interval: Duration::from_secs(6 * 3600),
            feed_url: "https://example.com".to_string(),
        },
        rss_feeds: Vec::new(),
        cache_dir: base.join("cache"),
        state_file: base.join("state.json"),
        log_level: "info".to_string(),
        max_cache_bytes: 1024 * 1024,
        max_cache_age: Duration::from_secs(24 * 60 * 60),
        renderer: RendererMode::Image,
        shader: None,
        video: Default::default(),
        lyrics: Default::default(),
        clock: Default::default(),
        weather: Default::default(),
        organizer: Default::default(),
        note: Default::default(),
        sysmon: Default::default(),
        calendar: Default::default(),
        network: Default::default(),
        disk: Default::default(),
        uptime: Default::default(),
        countdown: Default::default(),
        battery: Default::default(),
        stocks: Default::default(),
        proctop: Default::default(),
        proxy: None,
        tray_double_click: nvdesk_core::config::TrayDoubleClickAction::Next,
    }
}

/// Creates a synthetic source image of the given pixel size on disk.
fn make_source(path: &Path, width: u32, height: u32) {
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(width, height, Rgba([128, 64, 32, 255]));
    image::DynamicImage::ImageRgba8(img)
        .save_with_format(path, image::ImageFormat::Png)
        .unwrap();
}

/// Streaming blake3 hash (mirrors build_cache_key in image_pipeline.rs).
fn stream_hash(path: &Path) -> String {
    let file = fs::File::open(path).unwrap();
    let mut reader = std::io::BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut reader, &mut hasher).unwrap();
    hasher.finalize().to_hex().to_string()
}

fn bench_extension_mapping(c: &mut Criterion) {
    let paths = [
        "photo.jpg", "photo.jpeg", "photo.png", "photo.webp", "photo.bmp",
        "photo.gif", "no_extension", "UPPER.JPG",
    ];
    c.bench_function("image_pipeline/extension_mapping_8paths", |b| {
        b.iter(|| {
            let mut count = 0usize;
            for p in &paths {
                if path_ext_matches(p, OutputFormat::Jpg) {
                    count += 1;
                }
            }
            criterion::black_box(count);
        });
    });
}

fn path_ext_matches(path: &str, format: OutputFormat) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("jpg") | Some("jpeg") => format == OutputFormat::Jpg,
        Some("png") => format == OutputFormat::Png,
        _ => false,
    }
}

fn bench_hash_small(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("small.png");
    make_source(&src, 640, 360);

    c.bench_function("image_pipeline/stream_hash_640x360", |b| {
        b.iter(|| {
            let key = stream_hash(&src);
            criterion::black_box(key);
        });
    });
}

fn bench_hash_medium(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("medium.png");
    make_source(&src, 1920, 1080);

    c.bench_function("image_pipeline/stream_hash_1920x1080", |b| {
        b.iter(|| {
            let key = stream_hash(&src);
            criterion::black_box(key);
        });
    });
}

fn bench_hash_large(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("large.png");
    make_source(&src, 3840, 2160);

    c.bench_function("image_pipeline/stream_hash_3840x2160", |b| {
        b.iter(|| {
            let key = stream_hash(&src);
            criterion::black_box(key);
        });
    });
}

fn bench_cache_manager_new(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path());

    c.bench_function("image_pipeline/cache_manager_new", |b| {
        b.iter(|| {
            let _ = CacheManager::new(&config).unwrap();
        });
    });
}

/// Decodes a small PNG from memory (the thumbnail path).
fn bench_decode_thumbnail(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("thumb.png");
    // 256px long edge matches the wallpaper picker's thumbnail size.
    make_source(&src, 256, 144);
    let bytes = fs::read(&src).unwrap();

    c.bench_function("image_pipeline/decode_png_256x144", |b| {
        b.iter(|| {
            let cursor = std::io::Cursor::new(&bytes);
            let reader = image::ImageReader::new(cursor)
                .with_guessed_format()
                .unwrap();
            let _ = reader.decode().unwrap();
        });
    });
}

criterion_group!(
    benches,
    bench_extension_mapping,
    bench_hash_small,
    bench_hash_medium,
    bench_hash_large,
    bench_cache_manager_new,
    bench_decode_thumbnail,
);
criterion_main!(benches);
