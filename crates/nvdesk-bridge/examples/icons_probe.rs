//! Real-machine probe for the icon grid tidy:
//!
//! * `cargo run -p nvdesk-bridge --example icons_probe` — tidy ×2
//!   (second pass proves idempotency) then restore the pre-tidy layout.
//! * `cargo run -p nvdesk-bridge --example icons_probe -- restore` — only
//!   restore the newest snapshot.
//! * `cargo run -p nvdesk-bridge --example icons_probe -- peek` — read-only
//!   dump of every icon's index/label/position plus spacing + lattice.
//! * `cargo run -p nvdesk-bridge --example icons_probe -- organize` — run the
//!   organizer once (no restore) and print the panel rects.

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

    if mode.as_deref() == Some("peek") {
        match nvdesk_bridge::icons::snapshot_icons() {
            Ok(snap) => {
                println!(
                    "[probe] spacing={:?} lattice={:?} client={:?} origin={:?} icons={}",
                    snap.spacing,
                    snap.lattice,
                    snap.client,
                    snap.client_origin_screen,
                    snap.icons.len()
                );
                for icon in &snap.icons {
                    println!(
                        "[probe] #{} ({},{}) {:?}",
                        icon.index, icon.x, icon.y, icon.label
                    );
                }
            }
            Err(error) => eprintln!("[probe] snapshot failed: {error:#}"),
        }
        return;
    }

    if mode.as_deref() == Some("organize") {
        // The daemon feeds the user's editable cards; this probe just needs a
        // representative pair so the layout path is exercised.
        use nvdesk_bridge::organizer::{GroupKind, GroupSpec, OrganizerOptions};
        let groups = vec![
            GroupSpec {
                title: "文件夹".into(),
                kind: GroupKind::Dirs,
                extensions: vec![],
                include: vec![],
                color: None,
                enabled: true,
                monitor: None,
            },
            GroupSpec {
                title: "其他".into(),
                kind: GroupKind::Other,
                extensions: vec![],
                include: vec![],
                color: None,
                enabled: true,
                monitor: None,
            },
        ];
        match nvdesk_bridge::organizer::arrange(0, &groups, &OrganizerOptions::default()) {
            Ok(output) => {
                println!(
                    "[probe] arrange: total={} moved={} panels={} unplaced={}",
                    output.report.total,
                    output.report.moved,
                    output.report.panels,
                    output.report.unplaced
                );
                for panel in &output.panels {
                    println!(
                        "[probe] panel {:?} rect={:?} items={} title_ok={}",
                        panel.title,
                        panel.rect_screen,
                        panel.indices.len(),
                        panel.show_title
                    );
                }
            }
            Err(error) => eprintln!("[probe] arrange failed: {error:#}"),
        }
        return;
    }

    if mode.as_deref() == Some("style") {
        match nvdesk_bridge::icons::peek_style() {
            Ok(style) => println!(
                "[probe] list style=0x{style:08X} autoarrange={}",
                style & 0x100 != 0
            ),
            Err(error) => eprintln!("[probe] style failed: {error:#}"),
        }
        return;
    }

    // `move <index> <x> <y>`: place one icon, read back immediately, then
    // after 2s — proves whether Explorer honours the position or re-flows it.
    if mode.as_deref() == Some("move") {
        let args: Vec<i32> = std::env::args()
            .skip(2)
            .take(3)
            .filter_map(|arg| arg.parse().ok())
            .collect();
        if args.len() != 3 {
            eprintln!("[probe] usage: icons_probe move <index> <x> <y>");
            return;
        }
        let (index, x, y) = (args[0], args[1], args[2]);
        match nvdesk_bridge::icons::IconMover::open() {
            Ok(mover) => match mover.move_icon(index, x, y) {
                Ok(after) => println!("[probe] move #{index} -> ({x},{y}) readback={after:?}"),
                Err(error) => eprintln!("[probe] move failed: {error:#}"),
            },
            Err(error) => eprintln!("[probe] mover failed: {error:#}"),
        }
        std::thread::sleep(std::time::Duration::from_millis(2000));
        if let Ok(snap) = nvdesk_bridge::icons::snapshot_icons() {
            if let Some(icon) = snap.icons.iter().find(|icon| icon.index == index) {
                println!(
                    "[probe] after 2s: #{} ({},{}) {:?}",
                    icon.index, icon.x, icon.y, icon.label
                );
            }
        }
        return;
    }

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
