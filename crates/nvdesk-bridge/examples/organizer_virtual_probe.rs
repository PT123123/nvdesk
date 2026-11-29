//! Virtual-arrange diagnostic: runs arrange_virtual with a minimal spec and
//! prints the resulting panels/items so layout regressions are visible.

#![cfg(windows)]

use nvdesk_bridge::organizer::{arrange_virtual, GroupKind, GroupSpec, OrganizerOptions};

fn main() {
    let groups = vec![
        GroupSpec {
            title: "文件夹".into(),
            kind: GroupKind::Dirs,
            extensions: Vec::new(),
            include: Vec::new(),
            enabled: true,
            color: None,
            monitor: None,
        },
        GroupSpec {
            title: "其他".into(),
            kind: GroupKind::Other,
            extensions: Vec::new(),
            include: Vec::new(),
            enabled: true,
            color: None,
            monitor: None,
        },
    ];
    let options = OrganizerOptions {
        scale: 1.0,
        fill_alpha: 52,
        ignored: Vec::new(),
        overrides: Vec::new(),
    };
    match arrange_virtual(0, &groups, &options) {
        Ok(output) => {
            println!(
                "report: total={} moved={} panels={} unplaced={}",
                output.report.total, output.report.moved, output.report.panels, output.report.unplaced
            );
            for panel in &output.panels {
                let first = panel.slots_client.first().copied().unwrap_or_default();
                let last = panel.slots_client.last().copied().unwrap_or_default();
                println!(
                    "panel {:?} rect={:?} cell={:?} slots={} items={} slot0={:?} slotN={:?} idx0={:?}",
                    panel.title,
                    panel.rect_screen,
                    panel.cell,
                    panel.slots_client.len(),
                    output.virtual_items.get(&panel.title).map(|i| i.len()).unwrap_or(0),
                    first,
                    last,
                    panel.indices.first(),
                );
            }
        }
        Err(error) => println!("arrange_virtual failed: {error:#}"),
    }
}
