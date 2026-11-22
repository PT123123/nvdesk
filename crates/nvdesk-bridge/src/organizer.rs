//! Desktop organizer v0.5 (桌面格子) — Lattice-style REAL-icon arrangement.
//!
//! Fences/腾讯桌面整理 model: the icons stay REAL (Explorer owns all
//! interaction — right-click, drag, rename, delete); the organizer only
//! (a) classifies labels into categories, (b) computes lattice-aligned slot
//! positions inside translucent panels, (c) moves icons there via the same
//! cross-process ListView machinery as `icons::tidy_icons`, and (d) reports
//! the panel rects so the shell can paint panel backgrounds on a wallpaper-
//! level window (see `boxbg`).
//!
//! The 25H2 probe (examples/wallpaper_probe.rs) proved a top-level
//! HWND_BOTTOM GDI window composes below the icon layer on the layered
//! Progman — the panels sit visually behind the real icons with zero
//! per-frame cost (repaint only on layout change).
//!
//! Slots MUST sit exactly on Explorer's own lattice (LVM_GETITEMSPACING +
//! modal residue origin, see icons::derive_lattice): off-lattice targets get
//! unpredictably snapped (measured), on-lattice ones are accepted verbatim.

#![cfg(windows)]

use crate::icons::{snapshot_icons, DesktopIcon, IconMover};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use tracing::{info, warn};

// --- panel geometry constants ------------------------------------------------

/// Title strip drawn ABOVE the first icon row, inside the lattice row that
/// the layout deliberately skips between stacked panels.
const TITLE_H: i32 = 64;
const PANEL_PAD_X: i32 = 10;
const PANEL_EDGE: i32 = 8; // gap between panel top and the title strip
const SCREEN_MARGIN: i32 = 24;
const COLS_PER_PANEL: usize = 3;
const PANEL_GAP_X: i32 = 18; // unused column gap (layout flows right → left)

/// ceil for non-negative-ish operands; negatives clamp to 0 at the call site
fn ceil_div(a: i32, b: i32) -> i32 {
    (a + b - 1) / b
}

// --- classification ----------------------------------------------------------

/// Named categories in display order. Extensions are lowercase, no dot.
const CATEGORIES: &[(&str, &[&str])] = &[
    (
        "文档",
        &["doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf", "txt", "md", "rtf", "csv", "epub", "wps"],
    ),
    (
        "图片",
        &["png", "jpg", "jpeg", "gif", "bmp", "webp", "heic", "tif", "tiff", "svg", "ico"],
    ),
    ("视频", &["mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "ts"]),
    ("音乐", &["mp3", "wav", "flac", "m4a", "aac", "ogg", "wma"]),
    ("压缩包", &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso"]),
    ("安装包", &["exe", "msi", "msix", "appx", "bat", "cmd", "ps1"]),
    ("快捷方式", &["lnk", "url"]),
];

const DIRS_LABEL: &str = "文件夹";
const OTHER_LABEL: &str = "其他";

/// Shell special icons never live in the Desktop folder — leave them where
/// they are instead of boxing them.
const SKIP_LABELS: &[&str] = &[
    "回收站", "此电脑", "网络", "控制面板", "Recycle Bin", "This PC", "Network",
    "Control Panel", "Microsoft Store",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopItem {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

fn ext_of(name: &str) -> String {
    PathBuf::from(&name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

/// Scan `root` (normally the real Desktop) into a flat item list — the label
/// → kind mapping the classifier needs (the list view only exposes labels).
pub fn scan_desktop(root: &PathBuf) -> Vec<DesktopItem> {
    let mut items = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return items;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(|n| n.to_string()) else {
            continue;
        };
        if name.eq_ignore_ascii_case("desktop.ini") || name.starts_with('$') {
            continue;
        }
        let is_dir = meta.is_dir();
        items.push(DesktopItem { path, name, is_dir });
    }
    items
}

/// Label → category. The filesystem scan disambiguates what the label alone
/// cannot (a label "foo" may be folder `foo`, or `foo.exe` shown stem-only).
fn classify_labels<'a>(labels: &[String], scan: &'a [DesktopItem]) -> Vec<&'a str> {
    let mut dirs: HashSet<String> = HashSet::new();
    let mut by_name: HashMap<String, &'a str> = HashMap::new();
    for item in scan {
        if item.is_dir {
            dirs.insert(item.name.to_lowercase());
        } else {
            let cat = category_for_ext(&ext_of(&item.name));
            // Explorer hides extensions by default → match by stem; keep the
            // full name as a fallback for systems that show them.
            let stem = item
                .name
                .rsplit_once('.')
                .filter(|(stem, _)| !stem.is_empty())
                .map(|(stem, _)| stem.to_string())
                .unwrap_or_else(|| item.name.clone());
            by_name.entry(stem.to_lowercase()).or_insert(cat);
            by_name.entry(item.name.to_lowercase()).or_insert(cat);
        }
    }
    labels
        .iter()
        .map(|label| {
            let lower = label.to_lowercase();
            if SKIP_LABELS.iter().any(|s| s.eq_ignore_ascii_case(label)) {
                return SKIP_MARKER;
            }
            if dirs.contains(&lower) {
                return DIRS_LABEL;
            }
            if let Some(cat) = by_name.get(&lower) {
                return *cat;
            }
            category_for_ext(&ext_of(label))
        })
        .collect()
}

/// Category lookup used both for scanned files and raw labels.
fn category_for_ext(ext: &str) -> &'static str {
    for (label, exts) in CATEGORIES {
        if exts.contains(&ext) {
            return label;
        }
    }
    OTHER_LABEL
}

/// Sentinel for "leave this icon alone" (shell special icons).
const SKIP_MARKER: &str = "\0skip";

// --- layout -------------------------------------------------------------------

/// One panel in CLIENT coordinates (slots) plus SCREEN coordinates (the
/// background window paints in screen space).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Panel {
    pub title: String,
    /// Rounded-rect (left, top, right, bottom) in list-view client coords.
    pub rect_client: (i32, i32, i32, i32),
    /// Same rect in screen coordinates.
    pub rect_screen: (i32, i32, i32, i32),
    /// Lattice-exact slot positions, client coords, one per assigned icon.
    pub slots_client: Vec<(i32, i32)>,
    /// Labels assigned in slot order (diagnostics/journal).
    pub labels: Vec<String>,
    /// False when the measured panel had to be clipped to the monitor top —
    /// there is no room for the title strip above the icons.
    pub show_title: bool,
}

#[derive(Debug, Clone)]
pub struct OrganizeReport {
    pub total: usize,
    pub moved: usize,
    pub panels: usize,
    /// Icons left outside the panels (no lattice space on the monitor).
    pub unplaced: usize,
}

/// Pure layout: chunk each category's labels into lattice-aligned panels on
/// the monitor's right side, flowing top→bottom then right→left. `monitor`
/// is the anchor rect in client coords; `lattice`/`spacing` come from the
/// icon snapshot. Returns panels plus the assignment label→(panel, slot).
fn compute_panels(
    groups: &[(&str, Vec<String>)],
    snap: &crate::icons::IconSnapshot,
    monitor_client: (i32, i32, i32, i32),
) -> Vec<Panel> {
    let (sx, sy) = (snap.spacing.0.max(8), snap.spacing.1.max(8));
    let (lx, ly) = snap.lattice;
    let (m_left, m_top, m_right, m_bottom) = monitor_client;

    // rightmost lattice column whose CELL fully fits inside the monitor
    let last_col = ((m_right - PANEL_PAD_X - sx - lx).max(0)) / sx;
    if last_col < COLS_PER_PANEL as i32 - 1 {
        return Vec::new(); // monitor too narrow for even one panel
    }
    let mut c0 = last_col - (COLS_PER_PANEL as i32 - 1);
    // first lattice row whose slot clears the top margin + title strip
    let first_slot_top = m_top + TITLE_H + PANEL_EDGE;
    let mut r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
    let slot_x = |c: i32| lx + c * sx;
    let slot_y = |r: i32| ly + r * sy;

    let mut panels = Vec::new();
    for (title, labels) in groups {
        let mut queue: &[String] = labels.as_slice();
        while !queue.is_empty() {
            // rows that still fit above the monitor bottom
            let rows_capacity =
                (((m_bottom - SCREEN_MARGIN - slot_y(r_cursor)).max(0)) / sy) as usize;
            if rows_capacity == 0 {
                // column exhausted → wrap to the next one on the left
                c0 -= COLS_PER_PANEL as i32 + 1; // +1 lattice col = panel gutter
                r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
                if c0 < 0 {
                    return panels; // monitor full — rest stays unplaced
                }
                continue;
            }
            let rows = rows_capacity.min(queue.len().div_ceil(COLS_PER_PANEL));
            let take = (rows * COLS_PER_PANEL).min(queue.len());
            let (chunk, rest) = queue.split_at(take);
            queue = rest;
            let rows = rows as i32;

            let mut slots = Vec::with_capacity(chunk.len());
            for (k, _label) in chunk.iter().enumerate() {
                let c = c0 + (k / COLS_PER_PANEL) as i32;
                let r = r_cursor + (k % COLS_PER_PANEL) as i32;
                slots.push((slot_x(c), slot_y(r)));
            }
            let last_c = c0 + (take - 1).min(COLS_PER_PANEL - 1) as i32;
            let last_r = r_cursor + rows - 1;
            let mut panel = Panel {
                // Title carries the count: "文档 · 12 项" (each panel chunk
                // reports its own share, so split groups stay honest).
                title: format!("{title} · {} 项", chunk.len()),
                rect_client: (0, 0, 0, 0),
                rect_screen: (0, 0, 0, 0),
                slots_client: slots,
                labels: chunk.to_vec(),
                show_title: true,
            };
            panel.rect_client = (
                slot_x(c0) - PANEL_PAD_X,
                slot_y(r_cursor) - TITLE_H - PANEL_EDGE,
                slot_x(last_c) + sx + PANEL_PAD_X,
                slot_y(last_r) + sy - 6,
            );
            panels.push(panel);
            // skip one lattice row for the NEXT panel's title strip
            r_cursor += rows + 1;
            if slot_y(r_cursor) + TITLE_H > m_bottom - SCREEN_MARGIN {
                // wrap: next column to the left (+1 gutter column)
                c0 -= COLS_PER_PANEL as i32 + 1;
                r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
                if c0 < 0 {
                    return panels; // monitor full — rest stays unplaced
                }
            }
        }
    }
    panels
}

// --- journal ------------------------------------------------------------------

fn journal_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    base.join("nvdesk").join("icon-boxes.txt")
}

pub fn has_journal() -> bool {
    journal_path().exists()
}

fn save_journal(panels: &[Panel]) {
    let mut body = String::new();
    for (pi, panel) in panels.iter().enumerate() {
        for (si, label) in panel.labels.iter().enumerate() {
            body.push_str(&format!("{label}\t{pi}\t{si}\n"));
        }
    }
    let _ = std::fs::write(journal_path(), body);
}

// --- the arrange pass -----------------------------------------------------------

pub struct OrganizeOutput {
    pub report: OrganizeReport,
    pub panels: Vec<Panel>,
}

/// Classify → layout → move the REAL icons onto lattice slots. Returns the
/// report plus the panel rects (screen coords) for the background window.
/// Icons that do not fit stay where they are; special shell icons are never
/// touched.
///
/// Convergence (measured on the real desktop): Explorer's label-aware grid
/// rejects first-pass off-lattice targets with unpredictable adjustments —
/// the SAME lesson the grid tidy learned (89→37→15→11→0 over repeated
/// passes). So arrange re-derives the lattice from where Explorer actually
/// let icons land and re-targets, up to `MAX_ARRANGE_PASSES` times, until a
/// pass settles with zero adjustments.
pub fn arrange(monitor: u32) -> Result<OrganizeOutput> {
    const MAX_ARRANGE_PASSES: usize = 4;

    // classification is label-stable across passes — compute once
    let first_snap = snapshot_icons().context("icon snapshot failed")?;
    let mon = pick_monitor(monitor)?;
    let scan = scan_desktop(&desktop_dir());
    let labels: Vec<String> = first_snap.icons.iter().map(|i| i.label.clone()).collect();
    let cats = classify_labels(&labels, &scan);

    // group movable labels per category (display order), skipping specials
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for (cat, _) in CATEGORIES {
        let items: Vec<String> = first_snap
            .icons
            .iter()
            .zip(&cats)
            .filter(|(_, c)| **c == *cat)
            .map(|(icon, _)| icon.label.clone())
            .collect();
        if !items.is_empty() {
            groups.push((cat, items));
        }
    }
    let dirs: Vec<String> = first_snap
        .icons
        .iter()
        .zip(&cats)
        .filter(|(_, c)| **c == DIRS_LABEL)
        .map(|(icon, _)| icon.label.clone())
        .collect();
    if !dirs.is_empty() {
        groups.push((DIRS_LABEL, dirs));
    }
    let others: Vec<String> = first_snap
        .icons
        .iter()
        .zip(&cats)
        .filter(|(_, c)| **c == OTHER_LABEL)
        .map(|(icon, _)| icon.label.clone())
        .collect();
    if !others.is_empty() {
        groups.push((OTHER_LABEL, others));
    }
    for (_, items) in &mut groups {
        items.sort_by_key(|l| l.to_lowercase());
    }

    // restore point BEFORE moving anything
    crate::icons::save_restore_point()?;

    // layout ONCE from the first snapshot; slot targets stay FIXED across
    // passes — Explorer's label-aware grid adjusts first-pass targets
    // (collisions / flow), but re-issuing the SAME targets converges (the
    // grid tidy's proven 89→37→15→11→0 pattern with a persistent slot order).
    let (cox, coy) = first_snap.client_origin_screen;
    let monitor_client = (mon.left - cox, mon.top - coy, mon.right - cox, mon.bottom - coy);
    let mut panels = compute_panels(&groups, &first_snap, monitor_client);
    for p in &mut panels {
        p.rect_screen = (
            p.rect_client.0 + cox,
            p.rect_client.1 + coy,
            p.rect_client.2 + cox,
            p.rect_client.3 + coy,
        );
    }

    // label → slot map (first panel that claims the label wins)
    let mut slot_of: HashMap<&str, (i32, i32)> = HashMap::new();
    for panel in &panels {
        for (label, slot) in panel.labels.iter().zip(&panel.slots_client) {
            slot_of.insert(label.as_str(), *slot);
        }
    }

    let mut mover = IconMover::open()?;
    let mut moved_total = 0usize;
    let mut previous_moved = usize::MAX;
    for pass in 1..=MAX_ARRANGE_PASSES {
        let snap = snapshot_icons().context("icon snapshot failed")?;
        let mut moved_this_pass = 0usize;
        for icon in &snap.icons {
            let Some(&(x, y)) = slot_of.get(icon.label.as_str()) else {
                continue; // special icon or overflow
            };
            if (icon.x, icon.y) == (x, y) {
                continue; // already where the flow wants it
            }
            let _after = mover.move_icon(icon.index, x, y)?;
            moved_this_pass += 1;
        }
        moved_total += moved_this_pass;
        info!(pass, moved = moved_this_pass, "organizer pass done");
        if moved_this_pass == 0 {
            break; // settled: every icon sits on its slot target
        }
        if moved_this_pass >= previous_moved {
            // Explorer snaps these targets every pass (collisions with icons
            // that are not ours to move); more sweeps cannot converge.
            info!(pass, stuck = moved_this_pass, "organizer pass stalled");
            break;
        }
        previous_moved = moved_this_pass;
    }

    // MEASURE, then draw: the 25H2 desktop is a label-aware FLOW — absolute
    // targets are approximated (±one label width), so the panel rectangles
    // are derived from where the icons ACTUALLY landed (bounding box of each
    // panel's members, title strip above), not from the slot lattice.
    let final_snap = snapshot_icons().context("final icon snapshot failed")?;
    let (fsx, fsy) = (final_snap.spacing.0.max(8), final_snap.spacing.1.max(8));
    let mut actual: HashMap<&str, (i32, i32)> = HashMap::new();
    for icon in &final_snap.icons {
        actual.insert(icon.label.as_str(), (icon.x, icon.y));
    }
    for panel in &mut panels {
        let pts: Vec<(i32, i32)> = panel
            .labels
            .iter()
            .filter_map(|l| actual.get(l.as_str()).copied())
            .collect();
        if pts.is_empty() {
            continue;
        }
        let min_x = pts.iter().map(|p| p.0).min().unwrap();
        let max_x = pts.iter().map(|p| p.0).max().unwrap();
        let min_y = pts.iter().map(|p| p.1).min().unwrap();
        let max_y = pts.iter().map(|p| p.1).max().unwrap();
        // Clip to the monitor: an icon Explorer snapped to the very top row
        // would otherwise push the panel above the screen (title strip lost
        // off-screen, square corner instead of the rounded glass edge).
        let raw_top = min_y - TITLE_H - PANEL_EDGE;
        let top = raw_top.max(monitor_client.1);
        panel.show_title = top == raw_top;
        panel.rect_client = (
            (min_x - PANEL_PAD_X).max(monitor_client.0),
            top,
            (max_x + fsx + PANEL_PAD_X).min(monitor_client.2),
            (max_y + fsy - 6).min(monitor_client.3),
        );
        panel.rect_screen = (
            panel.rect_client.0 + cox,
            panel.rect_client.1 + coy,
            panel.rect_client.2 + cox,
            panel.rect_client.3 + coy,
        );
    }

    let total = first_snap.icons.len();
    let unplaced = total - panels.iter().map(|p| p.labels.len()).sum::<usize>();
    save_journal(&panels);
    info!(
        total,
        moved = moved_total,
        panels = panels.len(),
        unplaced,
        "organizer arranged real desktop icons"
    );
    Ok(OrganizeOutput {
        report: OrganizeReport { total, moved: moved_total, panels: panels.len(), unplaced },
        panels,
    })
}

fn desktop_dir() -> PathBuf {
    std::env::var("NVDESK_ORGANIZER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dirs::desktop_dir().unwrap_or_else(|| PathBuf::from(".")))
}

pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub primary: bool,
}

impl MonitorRect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

/// EnumDisplayMonitors in OS enumeration order; `primary` flags the main one.
pub fn monitors() -> Vec<MonitorRect> {
    use windows_sys::Win32::Foundation::LPARAM;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, MONITORINFO};
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    let mut out: Vec<MonitorRect> = Vec::new();
    unsafe {
        unsafe extern "system" fn cb(
            hmon: windows_sys::Win32::Graphics::Gdi::HMONITOR,
            _hdc: windows_sys::Win32::Graphics::Gdi::HDC,
            _rc: *mut RECT,
            lp: LPARAM,
        ) -> i32 {
            let out = &mut *(lp as *mut Vec<MonitorRect>);
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                out.push(MonitorRect {
                    left: mi.rcMonitor.left,
                    top: mi.rcMonitor.top,
                    right: mi.rcMonitor.right,
                    bottom: mi.rcMonitor.bottom,
                    primary: mi.dwFlags & MONITORINFOF_PRIMARY != 0,
                });
            }
            1
        }
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(cb),
            &mut out as *mut _ as LPARAM,
        );
    }
    out
}

/// config monitor: 0 = primary, 1..N = enumeration index.
fn pick_monitor(monitor: u32) -> Result<MonitorRect> {
    let list = monitors();
    if list.is_empty() {
        bail!("no monitors enumerated");
    }
    let mon = if monitor == 0 {
        list.iter().find(|m| m.primary).unwrap_or(&list[0])
    } else {
        &list[(monitor as usize - 1).min(list.len() - 1)]
    };
    Ok(MonitorRect {
        left: mon.left,
        top: mon.top,
        right: mon.right,
        bottom: mon.bottom,
        primary: mon.primary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icons::IconSnapshot;

    fn snap(lattice: (i32, i32), spacing: (i32, i32), client: (i32, i32)) -> IconSnapshot {
        IconSnapshot {
            icons: Vec::new(),
            spacing,
            lattice,
            client,
            client_origin_screen: (0, 0),
        }
    }

    fn groups<'a>(counts: &'a [(&'a str, usize)]) -> Vec<(&'a str, Vec<String>)> {
        counts
            .iter()
            .map(|(t, n)| (*t, (0..*n).map(|i| format!("{t}-{i:03}")).collect()))
            .collect()
    }

    #[test]
    fn slots_are_lattice_aligned_and_chunked() {
        // Explorer-like: spacing 150x244, lattice origin (22, 171)
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 40)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440));
        assert!(!panels.is_empty());
        for p in &panels {
            for (x, y) in &p.slots_client {
                assert_eq!((x - 22) % 150, 0, "slot x off lattice: {x}");
                assert_eq!((y - 171) % 244, 0, "slot y off lattice: {y}");
            }
        }
        // capacity: no panel exceeds 3 cols; total slots cover all 40 labels
        let total_slots: usize = panels.iter().map(|p| p.slots_client.len()).sum();
        assert_eq!(total_slots, 40);
    }

    #[test]
    fn panels_stack_without_overlapping_slots() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 12), ("其他", 12)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440));
        // every slot must be inside its own panel rect and OUTSIDE every
        // other panel's slot area (the skipped lattice row guarantees it)
        for (i, p) in panels.iter().enumerate() {
            for (x, y) in &p.slots_client {
                assert!(x >= &p.rect_client.0 && y >= &p.rect_client.1);
            }
            for (j, q) in panels.iter().enumerate() {
                if i == j {
                    continue;
                }
                for (x, y) in &p.slots_client {
                    let inside = x >= &q.rect_client.0
                        && x < &q.rect_client.2
                        && y >= &q.rect_client.1
                        && y < &q.rect_client.3;
                    // slots of one panel may not sit inside another panel
                    assert!(!inside, "panel {i} slot ({x},{y}) inside panel {j}");
                }
            }
        }
    }

    #[test]
    fn classification_uses_scan_disambiguation() {
        let scan = vec![
            DesktopItem { path: PathBuf::from("C:/d/报告.docx"), name: "报告.docx".into(), is_dir: false },
            DesktopItem { path: PathBuf::from("C:/d/工具"), name: "工具".into(), is_dir: true },
            DesktopItem { path: PathBuf::from("C:/d/setup.exe"), name: "setup.exe".into(), is_dir: false },
        ];
        let labels = vec!["报告".to_string(), "工具".to_string(), "setup".to_string(), "未知.abc".to_string(), "回收站".to_string()];
        let cats = classify_labels(&labels, &scan);
        assert_eq!(cats[0], "文档");
        assert_eq!(cats[1], DIRS_LABEL);
        assert_eq!(cats[2], "安装包");
        assert_eq!(cats[3], OTHER_LABEL);
        assert_eq!(cats[4], SKIP_MARKER);
    }

    #[test]
    fn overflow_stays_unplaced_not_truncated() {
        // narrow monitor: only one panel column fits
        let s = snap((22, 171), (150, 244), (1000, 1440));
        let g = groups(&[("文件夹", 90)]);
        let panels = compute_panels(&g, &s, (0, 0, 1000, 1440));
        let total_slots: usize = panels.iter().map(|p| p.slots_client.len()).sum();
        // 1000-wide monitor fits 1000/150 ≈ 6 lattice columns → 1 panel per
        // column band (3 cols each): some of the 90 items stay unplaced
        assert!(total_slots < 90, "expected overflow, got {total_slots} slots");
    }
}
