//! Real-machine probe for the icon grid tidy:
//!
//! * `cargo run -p nvdesk-bridge --example icons_probe` — tidy ×2
//!   (second pass proves idempotency) then restore the pre-tidy layout.
//! * `cargo run -p nvdesk-bridge --example icons_probe -- restore` — only
//!   restore the newest snapshot.
//! * `cargo run -p nvdesk-bridge --example icons_probe -- peek` — read-only
//!   look at spacing/positions.

#![cfg(windows)]

fn main() {
    let mode = std::env::args().nth(1);

    if mode.as_deref() == Some("restore") {
        match nvdesk_bridge::icons::restore_icons() {
            Ok(n) => println!("[probe] restored {n} icons"),
            Err(e) => eprintln!("[probe] restore failed: {e:#}"),
        }
        return;
    }

    tracing_subscriber::fmt()
        .with_target(false)
        .with_max_level(tracing::Level::INFO)
        .init();

    println!(
        "[probe] icons visible: {}",
        nvdesk_bridge::icons::icons_visible()
    );
    match nvdesk_bridge::icons::peek_metrics() {
        Ok((cx, cy, w, h)) => println!("[probe] spacing={cx}x{cy} client={w}x{h}"),
        Err(error) => eprintln!("[probe] metrics failed: {error:#}"),
    }
    match nvdesk_bridge::icons::peek_positions(5) {
        Ok(positions) => println!("[probe] first 5: {positions:?}"),
        Err(error) => eprintln!("[probe] peek failed: {error:#}"),
    }

    if mode.as_deref() == Some("peek") {
        return;
    }
    // "tidy": tidy passes only (no restore) — leaves the desktop gridded.
    let tidy_only = mode.as_deref() == Some("tidy");

    match nvdesk_bridge::icons::tidy_icons() {
        Ok(report) => println!(
            "[probe] tidy: total={} moved={} grid={:?} (snapshot saved)",
            report.total, report.moved, report.grid
        ),
        Err(error) => {
            eprintln!("[probe] tidy failed: {error:#}");
            return;
        }
    }

    std::thread::sleep(std::time::Duration::from_millis(1500));

    // A second tidy should be a no-op (everything already on its lattice slot).
    match nvdesk_bridge::icons::tidy_icons() {
        Ok(report) => println!(
            "[probe] tidy#2 (idempotency): moved={} (expect 0)",
            report.moved
        ),
        Err(error) => eprintln!("[probe] tidy#2 failed: {error:#}"),
    }

    std::thread::sleep(std::time::Duration::from_millis(1500));

    if tidy_only {
        println!("[probe] done (tidy-only, no restore)");
        return;
    }

    match nvdesk_bridge::icons::restore_icons() {
        Ok(restored) => println!("[probe] restore: {restored} icons put back"),
        Err(error) => eprintln!("[probe] restore FAILED — run it again manually: {error:#}"),
    }
    println!("[probe] done");
}
