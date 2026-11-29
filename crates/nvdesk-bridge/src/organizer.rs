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

use crate::icons::{snapshot_icons, IconMover};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::{info, warn};
use windows_sys::Win32::Foundation::POINT;

use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

// --- panel geometry constants ------------------------------------------------

/// Title strip drawn ABOVE the first icon row, inside the lattice row that
/// the layout deliberately skips between stacked panels.
const TITLE_H: i32 = 64;
const PANEL_PAD_X: i32 = 10;
const PANEL_EDGE: i32 = 8; // gap between panel top and the title strip
const SCREEN_MARGIN: i32 = 24;
const COLS_PER_PANEL: usize = 3;
/// Minimum panel width: a single 75-px icon column still needs room for the
/// title ("文件夹 · 12 项"); below this the chrome looks like a sliver.
const MIN_PANEL_W: i32 = 168;

/// ceil for non-negative-ish operands; negatives clamp to 0 at the call site
fn ceil_div(a: i32, b: i32) -> i32 {
    (a + b - 1) / b
}

/// Physical-pixel scale of the self-drawn icon layer (96 DPI = 1.0). The
/// daemon and the card painter are Per-Monitor-V2 aware, so a fixed 96x116
/// grid makes icons and labels tiny on a 125%/150% laptop screen. Clamped to
/// avoid absurd layouts on exotic DPI settings.
pub fn ui_scale() -> f32 {
    dpi_to_scale(unsafe { GetDpiForSystem() })
}

fn dpi_to_scale(dpi: u32) -> f32 {
    if dpi == 0 {
        1.0
    } else {
        (dpi as f32 / 96.0).clamp(1.0, 2.5)
    }
}

/// Scale for a SPECIFIC monitor. `GetDpiForSystem` reports the primary
/// monitor's DPI even in a Per-Monitor-V2 process: on a mixed-DPI desktop the
/// cards were always laid out at the primary's scale, so a 200% screen got
/// 96x116 physical-pixel cells (48x58 logical) and the painter shrank with
/// them. Ask the monitor we are actually arranging instead.
pub fn ui_scale_for_monitor(hmonitor: isize) -> f32 {
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    if hmonitor != 0
        && unsafe {
            GetDpiForMonitor(
                hmonitor as *mut std::ffi::c_void,
                MDT_EFFECTIVE_DPI,
                &mut dpi_x,
                &mut dpi_y,
            )
        } == 0
        && dpi_x > 0
    {
        dpi_to_scale(dpi_x)
    } else {
        ui_scale()
    }
}

/// Scale a 96-DPI design pixel to physical pixels.
pub fn scaled_px(px: i32, scale: f32) -> i32 {
    (px as f32 * scale).round().max(1.0) as i32
}

// --- classification ----------------------------------------------------------

/// What one editable desktop card collects. The card list itself comes from
/// the user's config (`organizer.groups`), so titles and extensions are not
/// hard-coded here any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    /// Every folder on the desktop.
    Dirs,
    /// Files whose lowercase extension (no dot) is listed in `extensions`.
    Ext,
    /// Everything the earlier cards did not claim.
    Other,
}

/// One card definition handed over by the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSpec {
    pub title: String,
    pub kind: GroupKind,
    /// Lowercase, without the dot; only used by [`GroupKind::Ext`].
    pub extensions: Vec<String>,
    /// Labels that always join this card (manual override).
    pub include: Vec<String>,
    /// Accent colour as Windows COLORREF (`0x00BBGGRR`); `None` = glass white.
    pub color: Option<u32>,
    pub enabled: bool,
    /// Target monitor (0 = primary, 1..N = EnumDisplayMonitors order);
    /// `None` = primary. Only meaningful for the real-icon route.
    pub monitor: Option<u32>,
}

impl GroupSpec {
    fn matches_ext(&self, ext: &str) -> bool {
        self.kind == GroupKind::Ext && self.extensions.iter().any(|candidate| candidate == ext)
    }
}

/// Organizer-wide knobs that are not per-card.
#[derive(Debug, Clone, PartialEq)]
pub struct OrganizerOptions {
    /// Physical-pixel scale of the card grid. `arrange_*` fills this from the
    /// target monitor so layout and painting use one value; callers/tests may
    /// leave it at 1.0.
    pub scale: f32,
    /// Card fill opacity (0..=255).
    pub fill_alpha: u8,
    /// Names/extensions left untouched (`*.tmp`, `desktop.ini`, ...).
    pub ignored: Vec<String>,
    /// Drag-made assignments: lowercase label → card title. Set by dragging an
    /// icon into another card, persisted in `group-overrides.txt`.
    pub overrides: Vec<(String, String)>,
}

impl Default for OrganizerOptions {
    fn default() -> Self {
        Self { scale: 1.0, fill_alpha: 52, ignored: Vec::new(), overrides: Vec::new() }
    }
}

// --- icon route transitions --------------------------------------------------

/// Which icon route the daemon is currently running. `Virtual` hides
/// Explorer's real icon layer and paints its own cards; `Real` arranges the
/// layer in place. Kept as a plain enum so the handover is testable without a
/// desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconRoute {
    Disabled,
    Virtual,
    Real,
}

impl IconRoute {
    /// Route described by a config snapshot (what the daemon wants next).
    pub fn from_config(enabled: bool, virtual_icons: bool) -> Self {
        if !enabled {
            Self::Disabled
        } else if virtual_icons {
            Self::Virtual
        } else {
            Self::Real
        }
    }
}

/// Side effects required when switching routes. `RestoreIcons` is the easy
/// one to forget: `arrange_virtual` hides the ListView, so a later `Real`
/// route would see `icons_visible() == false` and never arrange anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAction {
    /// Same route: no ownership change (the caller may still re-apply it).
    None,
    /// Bring Explorer's icon layer back (the virtual route hid it).
    RestoreIcons,
    /// Put our card windows away (real icons own the desktop again).
    HideCards,
    /// Both of the above: virtual route was switched off entirely.
    RestoreIconsAndHideCards,
    /// Restore icons *before* arranging the real route. Without this the
    /// daemon's `icons_visible()` guard bails out and strands a hidden desktop.
    RestoreIconsAndArrange,
}

impl RouteAction {
    pub fn restores_icons(self) -> bool {
        matches!(self, Self::RestoreIcons | Self::RestoreIconsAndHideCards | Self::RestoreIconsAndArrange)
    }

    pub fn hides_cards(self) -> bool {
        matches!(self, Self::HideCards | Self::RestoreIconsAndHideCards)
    }
}

/// Pure state machine for the virtual↔real↔disabled handover.
pub fn route_transition(previous: IconRoute, next: IconRoute) -> RouteAction {
    use IconRoute::*;
    match (previous, next) {
        (Virtual, Disabled) => RouteAction::RestoreIconsAndHideCards,
        (Virtual, Real) => RouteAction::RestoreIconsAndArrange,
        (Real, Disabled) => RouteAction::HideCards,
        // Anything else either keeps ownership or has no virtual layer to undo.
        // Disabled→Virtual: arrange_virtual hides the icons itself.
        // Disabled→Real / Real→Virtual: the destination route sets its own state.
        _ => RouteAction::None,
    }
}

/// "*.tmp" / ".tmp" / "tmp" → extension; "报告.docx" → name + stem.
fn normalize_names(entries: &[String]) -> (HashSet<String>, HashSet<String>) {
    let mut names = HashSet::new();
    let mut extensions = HashSet::new();
    for entry in entries {
        let raw = entry.trim();
        if raw.is_empty() {
            continue;
        }
        if let Some(ext) = raw.strip_prefix("*.") {
            extensions.insert(ext.trim_start_matches('.').to_ascii_lowercase());
            continue;
        }
        if !raw.contains('.') {
            let lower = raw.to_ascii_lowercase();
            if lower.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                extensions.insert(lower);
            } else {
                names.insert(lower);
            }
            continue;
        }
        let lower = raw.trim_start_matches('.').to_ascii_lowercase();
        if let Some((stem, _)) = lower.rsplit_once('.') {
            if !stem.is_empty() {
                names.insert(stem.to_string());
            }
        }
        names.insert(lower);
    }
    (names, extensions)
}

/// Manual include entries compared against a label (full name or stem).
fn name_set(entries: &[String]) -> HashSet<String> {
    let mut names = HashSet::new();
    for entry in entries {
        let lower = entry.trim().trim_start_matches('.').to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        if let Some((stem, _)) = lower.rsplit_once('.') {
            if !stem.is_empty() {
                names.insert(stem.to_string());
            }
        }
        names.insert(lower);
    }
    names
}

/// Pure update of the drag-override list: `target == None` removes the
/// label's assignment (back to natural classification), `Some(title)` adds or
/// replaces it. Kept pure for tests; [`set_override`] is the file-backed wrapper.
fn apply_override_change(
    mut pairs: Vec<(String, String)>,
    label: &str,
    target: Option<&str>,
) -> Vec<(String, String)> {
    let key = label.trim().to_lowercase();
    if key.is_empty() {
        return pairs;
    }
    pairs.retain(|(existing, _)| *existing != key);
    if let Some(title) = target {
        let title = title.trim();
        if !title.is_empty() {
            pairs.push((key, title.to_string()));
        }
    }
    pairs
}

/// Record one drag-made assignment from the virtual cards (or clear it with
/// `None`). Persisted in `group-overrides.txt`, the same store the real-icon
/// route uses, so both routes honour the user's manual regrouping.
pub fn set_override(label: &str, target: Option<&str>) -> Result<()> {
    let pairs = apply_override_change(load_overrides(), label, target);
    save_overrides(&pairs)
}

/// `%LOCALAPPDATA%\nvdesk\card-item-order.txt` — one `card<TAB>label` pair
/// per line, in slot order. Keeps existing icons' slots STABLE when files
/// arrive or leave: the natural alphabetical sort would shift every icon
/// after the insertion point (a file landing early in the alphabet jumps a
/// whole card's contents).
fn item_order_path() -> PathBuf {
    crate::icons::state_dir().join("card-item-order.txt")
}

/// Pure parser for the `card<TAB>label` order journal. Malformed lines are
/// skipped; case is preserved (compare case-insensitively at the call site).
fn parse_item_order(body: &str) -> Vec<(String, String)> {
    body.lines()
        .filter_map(|line| {
            let (card, label) = line.split_once('\t')?;
            let (card, label) = (card.trim(), label.trim());
            (!card.is_empty() && !label.is_empty())
                .then(|| (card.to_string(), label.to_string()))
        })
        .collect()
}

/// Pure slot-order planner: order `items` by the card's persisted sequence;
/// items with no saved position go to the END (alphabetical among
/// themselves), and dropped items simply fall out of the saved list. Stable
/// for equal ranks, so duplicates keep their scan order.
fn order_items_stably(saved: &[String], items: &[SlotItem]) -> Vec<SlotItem> {
    let rank = |label: &str| {
        saved
            .iter()
            .position(|s| s.eq_ignore_ascii_case(label))
    };
    let mut out: Vec<SlotItem> = items.to_vec();
    out.sort_by(|a, b| match (rank(&a.label), rank(&b.label)) {
        (Some(ra), Some(rb)) => ra.cmp(&rb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.label.to_lowercase().cmp(&b.label.to_lowercase()),
    });
    out
}

/// Persist the slot order of every card (panel order = display order). Must
/// run AFTER all layout mutations, using the final `panels`.
fn save_item_order(panels: &[Panel]) {
    let mut body = String::new();
    for panel in panels {
        for label in &panel.labels {
            body.push_str(&format!("{}\t{}\n", panel.group_title, label));
        }
    }
    if let Err(error) = std::fs::write(item_order_path(), body) {
        warn!(error = %error, "failed to write the card item order");
    }
}

/// Load the persisted per-card item order.
fn load_item_order() -> Vec<(String, String)> {
    match std::fs::read_to_string(item_order_path()) {
        Ok(body) => parse_item_order(&body),
        Err(_) => Vec::new(),
    }
}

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
        // Explorer hides these by default. Without the filter the virtual
        // layer shows a different desktop from the one the user sees (and
        // then "opens" things they cannot click in the shell).
        use std::os::windows::fs::MetadataExt as _;
        const HIDDEN_OR_SYSTEM: u32 = 0x0000_0002 | 0x0000_0004;
        if meta.file_attributes() & HIDDEN_OR_SYSTEM != 0 {
            continue;
        }
        let is_dir = meta.is_dir();
        items.push(DesktopItem { path, name, is_dir });
    }
    items
}

/// Fingerprint of the desktop roots for the watchdog. Uses the same skip
/// rules as [`scan_desktop`] so `desktop.ini` churn and hidden system files
/// cannot trigger a needless rescan. Name + mtime(ns) + size, sorted, makes
/// add/delete/rename/replace all visible while ignoring enumeration order.
pub fn desktop_fingerprint(roots: &[PathBuf]) -> u64 {
    use std::os::windows::fs::MetadataExt as _;
    let mut records: Vec<String> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case("desktop.ini") || name.starts_with('$') {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.file_attributes() & 0x0000_0006 != 0 {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            records.push(format!("{}|{}|{}|{}", root.display(), name, mtime, meta.len()));
        }
    }
    records.sort_unstable();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for record in &records {
        for byte in record.as_bytes() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // Separator between records: ["ab", "c"] must differ from ["a", "bc"].
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Label → card index. `None` means "leave this icon alone": a shell special,
/// or nothing the configured cards claim. Cards are matched in display order,
/// so the first enabled card of a kind wins and a disabled card never steals
/// entries from a later one.
fn classify_labels(
    labels: &[String],
    scan: &[DesktopItem],
    groups: &[GroupSpec],
    options: &OrganizerOptions,
) -> Vec<Option<usize>> {
    let (ignored_names, ignored_exts) = normalize_names(&options.ignored);
    let overrides: HashMap<String, String> = options
        .overrides
        .iter()
        .map(|(label, title)| (label.to_lowercase(), title.to_lowercase()))
        .collect();
    let manual: Vec<Option<HashSet<String>>> = groups
        .iter()
        .map(|group| (group.enabled && !group.include.is_empty()).then(|| name_set(&group.include)))
        .collect();
    let dirs_index = groups
        .iter()
        .position(|group| group.enabled && group.kind == GroupKind::Dirs);
    let other_index = groups
        .iter()
        .position(|group| group.enabled && group.kind == GroupKind::Other);
    let ext_index =
        |ext: &str| groups.iter().position(|group| group.enabled && group.matches_ext(ext));

    let mut dirs: HashSet<String> = HashSet::new();
    let mut ignored_labels: HashSet<String> = HashSet::new();
    let mut by_name: HashMap<String, Option<usize>> = HashMap::new();
    for item in scan {
        let lower = item.name.to_lowercase();
        let stem = stem_of(&item.name);
        let ext = ext_of(&item.name);
        if is_ignored(&ignored_names, &ignored_exts, &lower, &stem, &ext) {
            ignored_labels.insert(lower);
            ignored_labels.insert(stem);
            continue;
        }
        if item.is_dir {
            dirs.insert(lower);
        } else {
            let card = ext_index(&ext).or(other_index);
            by_name.entry(stem).or_insert(card);
            by_name.entry(lower).or_insert(card);
        }
    }
    labels
        .iter()
        .map(|label| {
            let lower = label.to_lowercase();
            let stem = stem_of(label);
            let ext = ext_of(label);
            if is_ignored(&ignored_names, &ignored_exts, &lower, &stem, &ext)
                || ignored_labels.contains(&lower)
                || ignored_labels.contains(&stem)
            {
                return None;
            }
            if SKIP_LABELS.iter().any(|s| s.eq_ignore_ascii_case(label)) {
                return None;
            }
            // A drag into another card is the strongest statement of intent.
            if let Some(target) = overrides.get(&lower) {
                if let Some(index) = groups
                    .iter()
                    .position(|group| group.enabled && group.title.to_lowercase() == *target)
                {
                    return Some(index);
                }
            }
            // Manual membership beats every rule, exactly like dropping a file
            // into a specific Fences box.
            for (index, set) in manual.iter().enumerate() {
                if let Some(set) = set {
                    if set.contains(&lower) || set.contains(&stem) {
                        return Some(index);
                    }
                }
            }
            if dirs.contains(&lower) {
                return dirs_index;
            }
            if let Some(card) = by_name.get(&lower) {
                return *card;
            }
            ext_index(&ext).or(other_index)
        })
        .collect()
}

fn stem_of(name: &str) -> String {
    name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(stem, _)| stem.to_lowercase())
        .unwrap_or_else(|| name.to_lowercase())
}

fn is_ignored(
    names: &HashSet<String>,
    extensions: &HashSet<String>,
    full: &str,
    stem: &str,
    ext: &str,
) -> bool {
    (!ext.is_empty() && extensions.contains(ext))
        || names.contains(full)
        || names.contains(stem)
}

// --- layout -------------------------------------------------------------------

/// One icon the layout may move. `index` is the ListView item index from the
/// FIRST snapshot — labels alone are ambiguous (duplicate filenames, hidden
/// extensions), and keying targets by label made duplicates overwrite each
/// other's slot (measured: 42 icons re-moved every pass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotItem {
    pub index: i32,
    pub label: String,
}

/// One panel in CLIENT coordinates (slots) plus SCREEN coordinates (the
/// background window paints in screen space).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Panel {
    pub title: String,
    /// Raw card title (no "· N 项") — drag-to-regroup matches on this.
    pub group_title: String,
    /// Stable persistence key: `"{group_title}#{chunk_index}"`. Unlike the
    /// display title it does not contain the item count, so adding/removing a
    /// desktop file cannot invalidate a drag-moved card's saved offset.
    pub layout_key: String,
    /// Rounded-rect (left, top, right, bottom) in list-view client coords.
    pub rect_client: (i32, i32, i32, i32),
    /// Same rect in screen coordinates.
    pub rect_screen: (i32, i32, i32, i32),
    /// Lattice-exact slot positions, client coords, one per assigned icon.
    pub slots_client: Vec<(i32, i32)>,
    /// Icon cell size (spacing) in client coords — the background painter uses
    /// it to punch click-through holes so the real icons stay interactive.
    pub cell: (i32, i32),
    /// ListView indices in slot order — the stable key for target assignment.
    pub indices: Vec<i32>,
    /// Labels assigned in slot order (diagnostics/journal).
    pub labels: Vec<String>,
    /// False when the measured panel had to be clipped to the monitor top —
    /// there is no room for the title strip above the icons.
    pub show_title: bool,
    /// Accent colour (Windows COLORREF `0x00BBGGRR`); `None` = glass white.
    pub color: Option<u32>,
    /// Fill opacity used by the background painter (0..=255).
    pub fill_alpha: u8,
}

/// One card's icons plus the visual bits carried into every chunk it splits
/// into (a large card may become several panels).
#[derive(Debug, Clone)]
struct PanelGroup<'a> {
    title: &'a str,
    items: Vec<SlotItem>,
    color: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct OrganizeReport {
    pub total: usize,
    pub moved: usize,
    pub panels: usize,
    /// Icons left outside the panels (no lattice space on the monitor).
    pub unplaced: usize,
}

/// Pure layout: chunk each category's icons into lattice-aligned panels on
/// the monitor's right side, flowing top→bottom then right→left. `monitor`
/// is the anchor rect in client coords; `lattice`/`spacing` come from the
/// icon snapshot. Returns panels with per-icon slot positions.
///
/// `keep_empty` (virtual route only) keeps cards with zero items visible as
/// header-only boxes — Fences keeps emptied fences on the desktop, and a
/// card vanishing the instant its last file leaves reads as a glitch. The
/// real-icon route passes false: an empty glass box with no icons under it
/// is just clutter there.
fn compute_panels(
    groups: &[PanelGroup],
    snap: &crate::icons::IconSnapshot,
    monitor_client: (i32, i32, i32, i32),
    options: &OrganizerOptions,
    keep_empty: bool,
) -> Vec<Panel> {
    let (sx, sy) = (snap.spacing.0.max(8), snap.spacing.1.max(8));
    let (lx, ly) = snap.lattice;
    let (_m_left, m_top, m_right, m_bottom) = monitor_client;
    // The title strip and padding are design pixels; at 200% the painted
    // header is twice as tall, so the reserved lattice rows must grow too
    // or the pill cuts into the first icon row.
    let title_h = scaled_px(TITLE_H, options.scale);
    let panel_edge = scaled_px(PANEL_EDGE, options.scale);
    let pad_x = scaled_px(PANEL_PAD_X, options.scale);
    let margin = scaled_px(SCREEN_MARGIN, options.scale);

    // rightmost lattice column whose CELL fully fits inside the monitor
    let last_col = ((m_right - pad_x - sx - lx).max(0)) / sx;
    if last_col < COLS_PER_PANEL as i32 - 1 {
        return Vec::new(); // monitor too narrow for even one panel
    }
    let mut c0 = last_col - (COLS_PER_PANEL as i32 - 1);
    // first lattice row whose slot clears the top margin + title strip
    let first_slot_top = m_top + title_h + panel_edge;
    let mut r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
    let slot_x = |c: i32| lx + c * sx;
    let slot_y = |r: i32| ly + r * sy;

    let mut panels = Vec::new();
    for group in groups {
        let title = group.title;
        let group_start = panels.len();
        // Empty card (virtual route): a header-only box that keeps the card
        // visible. It reserves one lattice row (title strip + one unused
        // cell) so the next card never overlaps it.
        if group.items.is_empty() {
            if !keep_empty {
                continue;
            }
            let slot = (slot_x(c0), slot_y(r_cursor));
            let panel = Panel {
                title: format!("{title} · 0 项"),
                group_title: title.to_string(),
                layout_key: format!("{title}#0"),
                rect_client: (
                    slot.0 - pad_x,
                    slot.1 - title_h - panel_edge,
                    slot.0 + sx + pad_x,
                    slot.1 + sy - 6,
                ),
                rect_screen: (0, 0, 0, 0),
                slots_client: Vec::new(),
                cell: (sx, sy),
                indices: Vec::new(),
                labels: Vec::new(),
                show_title: slot.1 - title_h - panel_edge > m_top,
                color: group.color,
                fill_alpha: options.fill_alpha,
            };
            panels.push(panel);
            let title_rows = 1 + (title_h + panel_edge + sy - 1) / sy;
            r_cursor += title_rows + 1;
            if slot_y(r_cursor) + sy > m_bottom - margin {
                c0 -= COLS_PER_PANEL as i32 + 1;
                r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
                if c0 < 0 {
                    return panels;
                }
            }
            continue;
        }
        let mut queue: &[SlotItem] = group.items.as_slice();
        while !queue.is_empty() {
            // rows that still fit above the monitor bottom
            let rows_capacity =
                (((m_bottom - margin - slot_y(r_cursor)).max(0)) / sy) as usize;
            if rows_capacity == 0 {
                // column exhausted → wrap to the next one on the left
                c0 -= COLS_PER_PANEL as i32 + 1; // +1 lattice col = panel gutter
                r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
                if c0 < 0 {
                    return panels; // monitor full — rest stays unplaced
                }
                continue;
            }
            // Column count adapts to the group size: tiny groups become a
            // narrow vertical stack instead of a wide flat strip — the old
            // fixed 3 columns made every 1–3 icon group look like a stretched
            // banner, which is most of the "ugly" in the screenshots.
            let take = queue.len().min(rows_capacity * COLS_PER_PANEL);
            let cols = take.div_ceil(rows_capacity).clamp(1, COLS_PER_PANEL);
            let rows = take.div_ceil(cols);
            let (chunk, rest) = queue.split_at(take);
            queue = rest;
            let rows = rows as i32;

            // Column-major like Explorer: fill `rows` DOWN one column, then
            // the next column to the right. (The old k % COLS_PER_PANEL made
            // every panel 3 rows tall and N columns wide, so neighbouring
            // panels overlapped and two icons could claim the same cell.)
            let mut slots = Vec::with_capacity(chunk.len());
            for (k, _item) in chunk.iter().enumerate() {
                let c = c0 + (k as i32 / rows);
                let r = r_cursor + (k as i32 % rows);
                slots.push((slot_x(c), slot_y(r)));
            }
            let last_k = take as i32 - 1;
            let last_c = c0 + last_k / rows;
            // Height of the whole block: the earlier columns are full, so
            // a 30-item chunk on 12-row columns is 12 rows tall, not 6.
            let used_rows = (take as i32).min(rows);
            let last_r = r_cursor + used_rows - 1;
            let mut panel = Panel {
                // Title carries the count: "文档 · 12 项" (each panel chunk
                // reports its own share, so split groups stay honest).
                title: format!("{title} · {} 项", chunk.len()),
                group_title: title.to_string(),
                layout_key: String::new(), // filled once the chunk count is known
                rect_client: (0, 0, 0, 0),
                rect_screen: (0, 0, 0, 0),
                slots_client: slots,
                cell: (sx, sy),
                indices: chunk.iter().map(|item| item.index).collect(),
                labels: chunk.iter().map(|item| item.label.clone()).collect(),
                show_title: true,
                color: group.color,
                fill_alpha: options.fill_alpha,
            };
            panel.rect_client = (
                slot_x(c0) - pad_x,
                slot_y(r_cursor) - title_h - panel_edge,
                slot_x(last_c) + sx + pad_x,
                slot_y(last_r) + sy - 6,
            );
            panels.push(panel);
            // Leave room for the NEXT panel's title strip: one empty lattice
            // row only put the pill 66 px inside the previous panel's last
            // icon row, so the border and title of the next box cut through
            // the icons above it.
            let title_rows = 1 + (title_h + panel_edge + sy - 1) / sy;
            r_cursor += used_rows + title_rows;
            if slot_y(r_cursor) + sy > m_bottom - margin {
                // wrap: next column to the left (+1 gutter column)
                c0 -= COLS_PER_PANEL as i32 + 1;
                r_cursor = ceil_div(first_slot_top - ly, sy).max(0);
                if c0 < 0 {
                    return panels; // monitor full — rest stays unplaced
                }
            }
        }
        // A group that had to be split into several cards says so: "文件夹 ·
        // 12 项 (1/3)". Two cards with the same plain count were
        // indistinguishable on the desktop.
        let chunks = panels.len() - group_start;
        for (offset, panel) in panels[group_start..].iter_mut().enumerate() {
            // Chunk index is stable across count changes; the count in the
            // display title is not (and must never be a persistence key).
            panel.layout_key = format!("{title}#{offset}");
            if chunks > 1 {
                panel.title =
                    format!("{title} · {} 项 ({}/{})", panel.labels.len(), offset + 1, chunks);
            }
        }
    }
    panels
}

// --- journal ------------------------------------------------------------------

fn journal_path() -> PathBuf {
    crate::icons::state_dir().join("icon-boxes.txt")
}

pub fn has_journal() -> bool {
    journal_path().exists()
}

fn save_journal(panels: &[Panel]) {
    let mut body = String::new();
    for (pi, panel) in panels.iter().enumerate() {
        for (si, (index, label)) in panel.indices.iter().zip(&panel.labels).enumerate() {
            body.push_str(&format!("{index}\t{label}\t{pi}\t{si}\n"));
        }
    }
    if let Err(error) = std::fs::write(journal_path(), &body) {
        warn!(error = %error, "failed to write the icon-boxes journal");
    }
}

// --- target assignment / idempotency ------------------------------------------

/// ListView index → lattice slot. Duplicate labels are impossible here: the
/// index is unique per item, so two files both showing "report" still get two
/// different slots (the old label-keyed map collapsed them into one).
fn plan_targets(panels: &[Panel]) -> HashMap<i32, (i32, i32)> {
    let mut targets = HashMap::new();
    for panel in panels {
        for (&index, &slot) in panel.indices.iter().zip(&panel.slots_client) {
            targets.insert(index, slot);
        }
    }
    targets
}

/// Remove slots that coincide with icons we never move. Keeps `indices`,
/// `labels` and `slots_client` in lockstep; empty panels are dropped.
fn drop_blocked_slots(panels: &mut Vec<Panel>, blocked: &HashSet<(i32, i32)>) -> usize {
    let mut dropped = 0usize;
    for panel in panels.iter_mut() {
        let mut indices = Vec::with_capacity(panel.indices.len());
        let mut labels = Vec::with_capacity(panel.labels.len());
        let mut slots = Vec::with_capacity(panel.slots_client.len());
        for k in 0..panel.slots_client.len() {
            if blocked.contains(&panel.slots_client[k]) {
                dropped += 1;
            } else {
                indices.push(panel.indices[k]);
                labels.push(panel.labels[k].clone());
                slots.push(panel.slots_client[k]);
            }
        }
        panel.indices = indices;
        panel.labels = labels;
        panel.slots_client = slots;
    }
    panels.retain(|panel| !panel.indices.is_empty());
    dropped
}

/// Drop the slots of a dragged card that landed on another card's cell.
/// Only the DRAGGED cards are trimmed — the stationary card keeps its icons.
fn drop_crossing_slots(panels: &mut Vec<Panel>, moved: &HashSet<String>) -> usize {
    let stationary: HashSet<(i32, i32)> = panels
        .iter()
        .filter(|panel| !moved.contains(&panel.group_title))
        .flat_map(|panel| panel.slots_client.iter().copied())
        .collect();
    if stationary.is_empty() {
        return 0;
    }
    let mut dropped = 0usize;
    for panel in panels.iter_mut() {
        if !moved.contains(&panel.group_title) {
            continue;
        }
        let mut indices = Vec::with_capacity(panel.indices.len());
        let mut labels = Vec::with_capacity(panel.labels.len());
        let mut slots = Vec::with_capacity(panel.slots_client.len());
        for k in 0..panel.slots_client.len() {
            if stationary.contains(&panel.slots_client[k]) {
                dropped += 1;
            } else {
                indices.push(panel.indices[k]);
                labels.push(panel.labels[k].clone());
                slots.push(panel.slots_client[k]);
            }
        }
        panel.indices = indices;
        panel.labels = labels;
        panel.slots_client = slots;
    }
    panels.retain(|panel| !panel.indices.is_empty());
    dropped
}

// --- live drag (icons follow the glass cell by cell) ---------------------------

/// Monitor rect in list-view CLIENT coords, recorded by the last [`arrange`]
/// pass so the live follower keeps its targets on-screen between passes.
static LAST_MONITOR_CLIENT: std::sync::Mutex<(i32, i32, i32, i32)> =
    std::sync::Mutex::new((0, 0, 0, 0));

/// Everything one live-drag step needs, cloned out of the panel list so the
/// follower thread never touches shared state.
struct ShiftPayload {
    /// (listview index, slot x, slot y) of the dragged card's icons, at the
    /// BASE plan (no offset applied — the follower tracks the offset itself).
    positions: Vec<(i32, i32, i32)>,
    /// Other cards' slots — targets that must never be entered mid-drag.
    foreign: HashSet<(i32, i32)>,
    monitor: (i32, i32, i32, i32),
    cell: (i32, i32),
}

impl ShiftPayload {
    fn build(panels: &[Panel], group: &str) -> Option<Self> {
        let dragged = panels.iter().find(|p| p.group_title == group)?;
        Some(Self {
            positions: panels
                .iter()
                .filter(|p| p.group_title == group)
                .flat_map(|p| {
                    p.indices
                        .iter()
                        .zip(&p.slots_client)
                        .map(|(&index, &(x, y))| (index, x, y))
                })
                .collect(),
            foreign: panels
                .iter()
                .filter(|p| p.group_title != group)
                .flat_map(|p| p.slots_client.iter().copied())
                .collect(),
            monitor: *LAST_MONITOR_CLIENT.lock().unwrap_or_else(|e| e.into_inner()),
            cell: dragged.cell,
        })
    }
}

/// Pure planner for one live-drag step: which of the dragged card's icons may
/// move from the `from` cell offset to the `to` cell offset (a rigid whole-cell
/// shift), and in what order. Returns `(listview_index, x, y)` CLIENT targets.
///
/// The order never asks Explorer to place an icon onto a cell that still holds
/// a neighbour: icons farthest along the motion move first (a filled block
/// sliding over itself frees its trailing cells in exactly that order). Icons
/// whose target would leave the monitor or land on ANOTHER card's slots stay
/// put — the authoritative arrange on release resolves those with shoves.
fn plan_live_shift_payload(
    payload: &ShiftPayload,
    from: (i32, i32),
    to: (i32, i32),
) -> Vec<(i32, i32, i32)> {
    if from == to || payload.positions.is_empty() {
        return Vec::new();
    }
    let (sx, sy) = payload.cell;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let (m_left, m_top, m_right, m_bottom) = payload.monitor;
    let mut items: Vec<(i32, i32, i32)> = payload
        .positions
        .iter()
        .map(|&(index, x, y)| (index, x + from.0 * sx, y + from.1 * sy))
        .collect();
    // Move farthest along the motion direction first.
    items.sort_by(|a, b| {
        let ka = a.1 * dx + a.2 * dy;
        let kb = b.1 * dx + b.2 * dy;
        kb.cmp(&ka)
    });
    let mut occupied: HashSet<(i32, i32)> = items.iter().map(|&(_, x, y)| (x, y)).collect();
    occupied.extend(payload.foreign.iter().copied());
    let mut out = Vec::with_capacity(items.len());
    for &(index, x, y) in &items {
        let (nx, ny) = (x + dx * sx, y + dy * sy);
        let inside = nx >= m_left && nx <= m_right - sx && ny >= m_top && ny <= m_bottom - sy;
        if inside && !occupied.contains(&(nx, ny)) {
            occupied.remove(&(x, y));
            occupied.insert((nx, ny));
            out.push((index, nx, ny));
        }
        // else: the icon stays, and its old cell keeps blocking followers —
        // exactly the cascade the simulation must reproduce.
    }
    out
}

/// Panel-list convenience wrapper — used by the unit tests; production
/// callers snapshot a ShiftPayload per queued step (one card's positions plus
/// the foreign slots — a cheap clone) and the follower thread coalesces the
/// stream down to the latest target.
#[cfg(test)]
fn plan_live_shift(
    panels: &[Panel],
    group: &str,
    from: (i32, i32),
    to: (i32, i32),
    monitor: (i32, i32, i32, i32),
) -> Vec<(i32, i32, i32)> {
    let Some(mut payload) = ShiftPayload::build(panels, group) else {
        return Vec::new();
    };
    payload.monitor = monitor;
    plan_live_shift_payload(&payload, from, to)
}

/// A live drag session: a follower thread owns the cross-process mover and
/// streams the dragged card's icons cell by cell, COALESCING to the latest
/// requested offset — the UI thread never waits on Explorer, which is what
/// made dragging feel sluggish before. Batches are applied with SENT (not
/// posted) moves on the follower thread: `applied` therefore always equals
/// what Explorer actually shows, and the last batch is fully applied before
/// the thread exits. The thread holds ARRANGING (the drag watcher is parked)
/// for its whole life; dropping the handle lets it finish the last batch and
/// release the hold before the release arrange starts — nothing can land
/// behind that arrange.
pub struct LiveDrag {
    tx: std::sync::mpsc::Sender<LiveJob>,
}

struct LiveJob {
    payload: std::sync::Arc<ShiftPayload>,
    to: (i32, i32),
}

/// Start following a card drag with the real icons. `Err` when the follower
/// thread cannot be spawned — the caller then simply skips live following.
pub fn begin_live_drag() -> Result<LiveDrag> {
    let (tx, rx) = std::sync::mpsc::channel::<LiveJob>();
    let guard = ArrangingGuard::acquire();
    std::thread::Builder::new()
        .name("nvdesk-icon-follow".into())
        .spawn(move || {
            let _guard = guard;
            let Ok(mover) = IconMover::open() else {
                return; // no Explorer icon list: nothing to follow
            };
            // The icons start at the BASE plan; the follower tracks what it
            // has actually applied. Synchronous batches keep that tracker
            // exact: when a batch returns, Explorer is already there.
            let mut applied = (0i32, 0i32);
            while let Ok(mut job) = rx.recv() {
                // Coalesce: only the latest target matters.
                while let Ok(next) = rx.try_recv() {
                    job = next;
                }
                if applied == job.to {
                    continue;
                }
                let batch = plan_live_shift_payload(&job.payload, applied, job.to);
                if mover.send_positions(&batch).is_err() {
                    break; // Explorer stopped answering
                }
                applied = job.to;
            }
        })
        .map_err(|error| anyhow::anyhow!("spawn icon-follow thread: {error}"))?;
    Ok(LiveDrag { tx })
}

impl LiveDrag {
    /// Queue one whole-cell step (absolute cumulative cells since the drag
    /// started). Never blocks: the payload is cloned out of the panels here
    /// and the follower streams the moves from its own thread.
    pub fn shift(&self, panels: &[Panel], group: &str, to: (i32, i32)) {
        if let Some(payload) = ShiftPayload::build(panels, group) {
            let _ = self.tx.send(LiveJob { payload: std::sync::Arc::new(payload), to });
        }
    }
}

/// How far one card may be shoved before it counts as pinned.
const MAX_PUSHES_PER_PANEL: usize = 16;
/// Upper bound for the whole push pass; keeps it finite on pathological
/// layouts (the fallback then drops the still-colliding slots).
const MAX_PUSH_ITERATIONS: usize = 80;

/// Average slot position of a panel — the anchor for choosing a shove
/// direction when no drag delta is known.
fn panel_center(panel: &Panel) -> (i32, i32) {
    let n = (panel.slots_client.len() as i32).max(1);
    let mut x = 0i32;
    let mut y = 0i32;
    for &(sx, sy) in &panel.slots_client {
        x += sx;
        y += sy;
    }
    (x / n, y / n)
}

/// Shove directions for a colliding card, best first: along the drag motion
/// (billiard — the dragged card shoves its neighbours the way the user is
/// dragging it), then the other drag axis, then the diagonal, then the
/// reversed axes as a last resort. Without a drag delta the card is shoved
/// directly away from the other card's centre.
fn push_directions(
    drag: Option<(i32, i32)>,
    away_from: (i32, i32),
    center: (i32, i32),
) -> Vec<(i32, i32)> {
    let mut dirs: Vec<(i32, i32)> = Vec::new();
    let mut push = |dir: (i32, i32)| {
        if dir != (0, 0) && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some((dc, dr)) = drag {
        if dc != 0 {
            push((dc.signum(), 0));
        }
        if dr != 0 {
            push((0, dr.signum()));
        }
        if dc != 0 && dr != 0 {
            push((dc.signum(), dr.signum()));
        }
        if dc != 0 {
            push((-dc.signum(), 0));
        }
        if dr != 0 {
            push((0, -dr.signum()));
        }
    }
    let (ax, ay) = (away_from.0 - center.0, away_from.1 - center.1);
    if ax.abs() >= ay.abs() && ax != 0 {
        push((ax.signum(), 0));
    } else if ay != 0 {
        push((0, ay.signum()));
    }
    push((-ax.signum(), 0));
    push((0, -ay.signum()));
    dirs
}

/// Whether panel `idx` can be shoved one lattice step `(dx, dy)`: every slot
/// must stay on the monitor (with title-strip room at the top) and off the
/// cells of icons we never move. Overlapping the DRAGGED card is allowed —
/// the point is to slide past it — but crashing into another stationary card
/// is refused, so pushes never create new card-vs-card collisions.
fn push_step_valid(
    panels: &[Panel],
    idx: usize,
    dx: i32,
    dy: i32,
    moved: &HashSet<String>,
    monitor: (i32, i32, i32, i32),
    spacing: (i32, i32),
    blocked: &HashSet<(i32, i32)>,
    title_h: i32,
) -> bool {
    let (m_left, m_top, m_right, m_bottom) = monitor;
    let (sx, sy) = (spacing.0.max(8), spacing.1.max(8));
    let mut new_slots = Vec::with_capacity(panels[idx].slots_client.len());
    for &(x, y) in &panels[idx].slots_client {
        let (nx, ny) = (x + dx, y + dy);
        if nx < m_left || nx > m_right - sx || ny < m_top || ny > m_bottom - sy - title_h {
            return false;
        }
        if blocked.contains(&(nx, ny)) {
            return false;
        }
        new_slots.push((nx, ny));
    }
    for (j, other) in panels.iter().enumerate() {
        if j == idx || moved.contains(&other.group_title) {
            continue;
        }
        let occupied: HashSet<(i32, i32)> = other.slots_client.iter().copied().collect();
        if new_slots.iter().any(|slot| occupied.contains(slot)) {
            return false;
        }
    }
    true
}

/// Make room for dragged cards by SHOVING the stationary cards out of the way
/// instead of amputating the dragged card's colliding slots. Pushed cards keep
/// lattice alignment (whole-cell steps) and the move loop relocates their
/// icons like any other planned move. A card pinned by the monitor edge, a
/// blocked cell or the push limit stops being shoved. The direction order is
/// re-derived every step, so a multi-cell shove keeps going the same way
/// until it clears the dragged card or hits a wall; the per-panel cap and the
/// iteration bound stop any residual ping-pong. Returns the number of slots
/// dropped by the fallback when something still collides with a dragged card.
fn resolve_drag_collisions(
    panels: &mut Vec<Panel>,
    moved: &HashSet<String>,
    offsets: &HashMap<String, (i32, i32)>,
    monitor: (i32, i32, i32, i32),
    spacing: (i32, i32),
    blocked: &HashSet<(i32, i32)>,
    title_h: i32,
) -> usize {
    let sx = spacing.0.max(8);
    let sy = spacing.1.max(8);
    let mut push_counts: HashMap<usize, usize> = HashMap::new();
    let mut shoved = 0usize;

    for _ in 0..MAX_PUSH_ITERATIONS {
        // One colliding pair and the shove to make for it. The immutable
        // borrows all end here; the mutation happens after the loops.
        let mut found: Option<(usize, i32, i32)> = None;
        for a in 0..panels.len() {
            if found.is_some() {
                break;
            }
            let set_a: HashSet<(i32, i32)> = panels[a].slots_client.iter().copied().collect();
            for b in 0..panels.len() {
                if a == b || !panels[b].slots_client.iter().any(|slot| set_a.contains(slot)) {
                    continue;
                }
                let a_moved = moved.contains(&panels[a].group_title);
                let b_moved = moved.contains(&panels[b].group_title);
                if a_moved && b_moved {
                    continue; // both hold a user drop position — fallback decides
                }
                let target = if b_moved { a } else { b };
                if push_counts.get(&target).copied().unwrap_or(0) >= MAX_PUSHES_PER_PANEL {
                    continue;
                }
                let other = if target == b { a } else { b };
                let drag = if moved.contains(&panels[other].group_title) {
                    offsets
                        .get(&panels[other].layout_key)
                        .or_else(|| offsets.get(&panels[other].title))
                        .copied()
                } else {
                    None
                };
                let dirs = push_directions(
                    drag,
                    panel_center(&panels[other]),
                    panel_center(&panels[target]),
                );
                let chosen = dirs.into_iter().find(|&(px, py)| {
                    push_step_valid(
                        panels,
                        target,
                        px * sx,
                        py * sy,
                        moved,
                        monitor,
                        spacing,
                        blocked,
                        title_h,
                    )
                });
                if let Some((px, py)) = chosen {
                    found = Some((target, px, py));
                    break;
                }
            }
        }
        let Some((idx, px, py)) = found else {
            break;
        };
        for slot in &mut panels[idx].slots_client {
            slot.0 += px * sx;
            slot.1 += py * sy;
        }
        *push_counts.entry(idx).or_insert(0) += 1;
        shoved += 1;
    }
    if shoved > 0 {
        info!(shoved, "shoved stationary cards out of a dragged card's way");
    }
    // Whatever still collides with a dragged card (pinned at an edge, or two
    // user-dropped cards fighting for the same area) loses those slots, as
    // before.
    drop_crossing_slots(panels, moved)
}

/// Free lattice cells for staging a move cycle. Columns that already host an
/// icon or a target are skipped entirely, so inserting a temp never pushes
/// anything (Explorer pushes occupants out of an occupied cell).
fn compute_temp_slots(
    lattice: (i32, i32),
    spacing: (i32, i32),
    client: (i32, i32),
    taken: &HashSet<(i32, i32)>,
    count: usize,
) -> Vec<(i32, i32)> {
    let (lx, ly) = lattice;
    let (sx, sy) = (spacing.0.max(8), spacing.1.max(8));
    let cols = (client.0 - lx).max(0) / sx + 1;
    let rows = (client.1 - ly).max(0) / sy + 1;
    let used_x: HashSet<i32> = taken.iter().map(|&(x, _)| x).collect();
    let mut out = Vec::new();
    // right → left: the free columns next to the panels live on the same
    // monitor as the panels, so staged icons do not flicker elsewhere.
    // Row 0 is skipped: the desktop's usable icon area starts one lattice row
    // down (measured: (x,68) targets get snapped to (x-114,171)).
    for c in (0..cols).rev() {
        let x = lx + c * sx;
        if used_x.contains(&x) {
            continue;
        }
        for r in 1..rows {
            out.push((x, ly + r * sy));
            if out.len() == count {
                return out;
            }
        }
    }
    out
}

/// Rounded-rect (left, top, right, bottom) of a card built from its slot
/// block: the title strip sits above the first icon row, the padding hugs the
/// icons. Pure so the layout can be tested without a desktop. `scale` is the
/// target monitor's DPI scale — an unscaled 64-px title strip cut into the
/// first icon row on a 150 % screen (the design constants are 96-DPI pixels).
fn rect_from_slots(
    slots: &[(i32, i32)],
    spacing: (i32, i32),
    monitor: (i32, i32, i32, i32),
    scale: f32,
) -> Option<(i32, i32, i32, i32)> {
    let (sx, sy) = (spacing.0.max(8), spacing.1.max(8));
    let (m_left, m_top, m_right, m_bottom) = monitor;
    let title_h = scaled_px(TITLE_H, scale);
    let panel_edge = scaled_px(PANEL_EDGE, scale);
    let pad_x = scaled_px(PANEL_PAD_X, scale);
    let first = *slots.first()?;
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (first.0, first.0, first.1, first.1);
    for &(x, y) in slots {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let left = (min_x - pad_x).max(m_left);
    let right = (max_x + sx + pad_x).min(m_right);
    let top = (min_y - title_h - panel_edge).max(m_top);
    let bottom = (max_y + sy - 6).min(m_bottom);
    if right <= left || bottom <= top {
        return None;
    }
    Some((left, top, right, bottom))
}

/// Horizontal room a card may grow into: the nearest occupied edge of a
/// neighbour that shares vertical space with it. Cards in the same column
/// band are stacked (no vertical overlap), so they never constrain each
/// other — a narrow card can grow into its own band's free columns.
fn horizontal_limits(panels: &[Panel], index: usize) -> (i32, i32) {
    let (l, t, r, _b) = panels[index].rect_client;
    let mut left = i32::MIN;
    let mut right = i32::MAX;
    for (j, other) in panels.iter().enumerate() {
        if j == index {
            continue;
        }
        let (ol, ot, or, ob) = other.rect_client;
        if panels[index].rect_client.3 <= ot || ob <= t {
            continue; // no vertical overlap → different rows, no conflict
        }
        if or <= l {
            left = left.max(or);
        }
        if ol >= r {
            right = right.min(ol);
        }
    }
    (left, right)
}

/// Give every card a readable width without letting two cards cross.
///
/// The layout plans disjoint slot blocks, but the card chrome adds padding
/// and a minimum width — and a card that grows into its neighbour is exactly
/// what made the desktop look broken (two glass boxes crossing each other).
/// So the growth is limited to the free space around the card.
fn widen_panels(panels: &mut [Panel], monitor: (i32, i32, i32, i32), scale: f32) {
    let (m_left, _m_top, m_right, _m_bottom) = monitor;
    let min_width = scaled_px(MIN_PANEL_W, scale);
    for index in 0..panels.len() {
        let (l, t, r, b) = panels[index].rect_client;
        if r - l >= min_width {
            continue;
        }
        let grow = min_width - (r - l);
        let (limit_left, limit_right) = horizontal_limits(panels, index);
        let free_right = limit_right.saturating_sub(r).max(0);
        let free_left = l.saturating_sub(limit_left).max(0);
        // Grow into the roomier side first; whatever is left spills over.
        let (take_right, take_left) = if free_right >= free_left {
            let take_right = grow.min(free_right);
            (take_right, (grow - take_right).min(free_left))
        } else {
            let take_left = grow.min(free_left);
            ((grow - take_left).min(free_right), take_left)
        };
        let mut new_left = (l - take_left).max(m_left);
        let new_right = (r + take_right).min(m_right);
        // Keep the requested width when the monitor edge eats into it.
        if new_right - new_left < min_width && new_right == m_right && new_left > m_left {
            new_left = (m_right - min_width).max(m_left);
        }
        panels[index].rect_client = (new_left, t, new_right, b);
    }
}

/// Accepted-position memory: `index → (target, accepted)`. Only REFUSED
/// placements are reused: if Explorer pushed a move back, the icon still sits
/// at `accepted != target` and re-issuing the same cell would just churn.
/// Icons that are merely off-target (drift from an older run) are retried so
/// they can join the dependency order and free their cells.
type Settle = HashMap<i32, (i32, i32, i32, i32)>;

fn settle_path() -> PathBuf {
    journal_path().with_file_name("icon-boxes-settle.txt")
}

fn load_settle() -> Settle {
    let mut settle = Settle::new();
    let Ok(raw) = std::fs::read_to_string(settle_path()) else {
        return settle;
    };
    for line in raw.lines() {
        let values: Vec<i32> = line
            .split_whitespace()
            .filter_map(|part| part.parse().ok())
            .collect();
        if let [index, tx, ty, ax, ay] = values.as_slice() {
            settle.insert(*index, (*tx, *ty, *ax, *ay));
        }
    }
    settle
}

fn save_settle(settle: &Settle) {
    let mut entries: Vec<_> = settle.iter().collect();
    entries.sort_by_key(|(index, _)| **index);
    let mut body = String::new();
    for (index, (tx, ty, ax, ay)) in entries {
        body.push_str(&format!("{index} {tx} {ty} {ax} {ay}\n"));
    }
    if let Err(error) = std::fs::write(settle_path(), &body) {
        warn!(error = %error, "failed to write the settle journal");
    }
}

/// Would re-targeting this icon be churn? True only when Explorer refused the
/// exact cell last time (accepted != target) and nothing changed since.
fn settled_skip(previous: &Settle, index: i32, target: (i32, i32), current: (i32, i32)) -> bool {
    matches!(
        previous.get(&index),
        Some(&(tx, ty, ax, ay))
            if (tx, ty) == target && (ax, ay) == current && (ax, ay) != (tx, ty)
    )
}

// --- the arrange pass -----------------------------------------------------------

pub struct OrganizeOutput {
    pub report: OrganizeReport,
    pub panels: Vec<Panel>,
    /// Virtual-mode only: the file items behind each card (key = raw group
    /// title, slot order matches `Panel.slots_client`). Real-icon mode leaves
    /// this empty — the icons live in Explorer's list view instead.
    pub virtual_items: HashMap<String, Vec<VirtualItem>>,
}

/// One self-drawn item of a virtual card (ADR 0002 route A): the file it opens
/// and the label shown under the icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualItem {
    pub path: PathBuf,
    pub label: String,
}

fn display_label(name: &str) -> String {
    match std::path::Path::new(name).file_stem() {
        Some(stem) if !stem.is_empty() => stem.to_string_lossy().to_string(),
        _ => name.to_string(),
    }
}

/// Items the classifier did NOT claim and the ignore list does not hide. In
/// virtual mode these would be INVISIBLE — the real icon layer is hidden and
/// the cards are the only view — so they get an explicit overflow card instead
/// of disappearing (a disabled or missing 其他 card used to swallow files
/// whole). Deliberately-ignored labels keep their "leave alone" semantics and
/// stay hidden, matching the real-icon route.
fn unclaimed_virtual_items(
    scan: &[DesktopItem],
    cards: &[Option<usize>],
    ignored: &[String],
) -> Vec<SlotItem> {
    let (names, exts) = normalize_names(ignored);
    scan.iter()
        .enumerate()
        .zip(cards.iter())
        .filter_map(|((position, item), card)| {
            if card.is_some() {
                return None;
            }
            let lower = item.name.to_lowercase();
            let stem = stem_of(&item.name);
            let ext = ext_of(&item.name);
            if is_ignored(&names, &exts, &lower, &stem, &ext) {
                return None;
            }
            if SKIP_LABELS.iter().any(|s| s.eq_ignore_ascii_case(&item.name)) {
                return None;
            }
            Some(SlotItem { index: position as i32, label: display_label(&item.name) })
        })
        .collect()
}

/// Depth counter of in-flight icon-moving passes (arrange passes AND live
/// drag following) so the drag watcher cannot mistake transient positions for
/// a user drop. A counter, not a flag: a live drag may open while an arrange
/// is still settling, and neither may release the other's hold.
static ARRANGING: AtomicUsize = AtomicUsize::new(0);

struct ArrangingGuard;

impl ArrangingGuard {
    fn acquire() -> Self {
        ARRANGING.fetch_add(1, Ordering::Relaxed);
        ArrangingGuard
    }
}

impl Drop for ArrangingGuard {
    fn drop(&mut self) {
        ARRANGING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// `%LOCALAPPDATA%\nvdesk\group-overrides.txt` — label → card title pairs the
/// user created by dragging icons between cards.
fn overrides_path() -> PathBuf {
    crate::icons::state_dir().join("group-overrides.txt")
}

pub fn load_overrides() -> Vec<(String, String)> {
    let Ok(body) = std::fs::read_to_string(overrides_path()) else {
        return Vec::new();
    };
    body.lines()
        .filter_map(|line| {
            let (label, title) = line.split_once('\t')?;
            let (label, title) = (label.trim(), title.trim());
            (!label.is_empty() && !title.is_empty())
                .then(|| (label.to_lowercase(), title.to_string()))
        })
        .collect()
}

fn save_overrides(pairs: &[(String, String)]) -> Result<()> {
    let path = overrides_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    for (label, title) in pairs {
        body.push_str(&format!("{label}\t{title}\n"));
    }
    std::fs::write(&path, body).context("write group overrides")
}

/// Drop every drag-made assignment (the settings window exposes this as
/// "清除拖拽归类").
pub fn clear_overrides() {
    let _ = std::fs::remove_file(overrides_path());
}

/// `%LOCALAPPDATA%\nvdesk\card-offsets.txt` — per-card drag offsets in icon
/// cells (`title<TAB>dx<TAB>dy`), produced by dragging a card's glass body.
fn offsets_path() -> PathBuf {
    crate::icons::state_dir().join("card-offsets.txt")
}

/// Offsets beyond these cell counts are not a drag — they are leftovers of the
/// unsigned-mouse-coordinate bug (a drag towards the top-left produced ~65000
/// px, i.e. hundreds of cells) and would throw the card off the monitor.
const MAX_OFFSET_CELLS_X: i32 = 12;
const MAX_OFFSET_CELLS_Y: i32 = 40;

/// Parse the `title<TAB>dx<TAB>dy` offset file body. Pure so it can be tested
/// without touching `%LOCALAPPDATA%`. Out-of-range offsets are dropped: a
/// card may only be nudged a sane distance, and a bogus value would park it
/// outside the monitor.
fn parse_offsets(body: &str) -> HashMap<String, (i32, i32)> {
    body.lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let title = parts.next()?.trim().to_string();
            let dx = parts.next()?.trim().parse::<i32>().ok()?;
            let dy = parts.next()?.trim().parse::<i32>().ok()?;
            if dx.abs() > MAX_OFFSET_CELLS_X || dy.abs() > MAX_OFFSET_CELLS_Y {
                return None;
            }
            (!title.is_empty()).then(|| (title, (dx, dy)))
        })
        .collect()
}

pub fn load_offsets() -> HashMap<String, (i32, i32)> {
    let Ok(body) = std::fs::read_to_string(offsets_path()) else {
        return HashMap::new();
    };
    parse_offsets(&body)
}

pub fn save_offset(title: &str, dx: i32, dy: i32) -> Result<()> {
    let mut offsets = load_offsets();
    let entry = offsets.entry(title.to_string()).or_insert((0, 0));
    entry.0 = (entry.0 + dx).clamp(-MAX_OFFSET_CELLS_X, MAX_OFFSET_CELLS_X);
    entry.1 = (entry.1 + dy).clamp(-MAX_OFFSET_CELLS_Y, MAX_OFFSET_CELLS_Y);
    if entry.0 == 0 && entry.1 == 0 {
        offsets.remove(title);
    }
    let path = offsets_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    for (t, (ox, oy)) in &offsets {
        body.push_str(&format!("{t}\t{ox}\t{oy}\n"));
    }
    std::fs::write(&path, body).context("write card offsets")
}

/// Overwrite one card's absolute drag offset (layout-side corrections use
/// this — the drop clamp rewrites the user's raw gesture to the nearest
/// non-overlapping spot so the persisted state matches what is on screen).
pub fn set_offset(title: &str, dx: i32, dy: i32) -> Result<()> {
    let mut offsets = load_offsets();
    if dx == 0 && dy == 0 {
        offsets.remove(title);
    } else {
        offsets.insert(title.to_string(), (dx, dy));
    }
    let path = offsets_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    for (t, (ox, oy)) in &offsets {
        body.push_str(&format!("{t}\t{ox}\t{oy}\n"));
    }
    std::fs::write(&path, body).context("write card offsets")
}

/// Walk a dragged card's offset back toward zero (whole cells — the offset IS
/// a cell count; never mix pixels into the step) until it no longer overlaps
/// anything. The base layout is disjoint, so this always terminates; the
/// dominant axis steps first so the card stays as close to the drop point as
/// possible. Pure → unit-testable.
fn shrink_offset_until_clear(
    start: (i32, i32),
    mut overlaps: impl FnMut((i32, i32)) -> bool,
) -> (i32, i32) {
    let mut cur = start;
    for _ in 0..80 {
        if cur == (0, 0) || !overlaps(cur) {
            return cur;
        }
        if cur.0.abs() >= cur.1.abs() && cur.0 != 0 {
            cur.0 -= cur.0.signum();
        } else {
            cur.1 -= cur.1.signum();
        }
    }
    (0, 0)
}

/// Axis-aligned rect overlap test.
fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

pub fn clear_offsets() {
    let _ = std::fs::remove_file(offsets_path());
}

fn point_in(rect: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= rect.0 && x < rect.2 && y >= rect.1 && y < rect.3
}


/// True when the mouse pointer is still at the icon — a real drop. Without
/// this, any bulk move (Explorer's own sort, "图标整理") that happens to land
/// icons inside another card would be mistaken for a drag.
fn cursor_near(x: i32, y: i32) -> bool {
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return false;
    }
    (point.x - x).abs() <= 160 && (point.y - y).abs() <= 160
}

/// Last harvest snapshot (label → screen position) for change detection.
static LAST_HARVEST: std::sync::Mutex<Option<HashMap<String, (i32, i32)>>> =
    std::sync::Mutex::new(None);

/// Watch the REAL icons for drags between cards: dropping an icon inside a
/// different card makes that card its owner. Returns the new assignments so
/// the caller can re-arrange.
///
/// Detection is a snapshot DIFF (rework): every watchdog tick compares the
/// icon positions with the previous tick's; icons that moved more than a few
/// pixels AND sit near the cursor are drop candidates. The old button-state
/// dance missed any drag shorter than the poll interval.
pub fn harvest_drag_moves(panels: &[Panel]) -> Vec<(String, String)> {
    if panels.is_empty() || ARRANGING.load(Ordering::Relaxed) > 0 {
        return Vec::new();
    }
    let Ok(snap) = snapshot_icons() else {
        return Vec::new();
    };
    let (ox, oy) = snap.client_origin_screen;
    let current: HashMap<String, (i32, i32)> = snap
        .icons
        .iter()
        .map(|icon| (icon.label.to_lowercase(), (icon.x + ox, icon.y + oy)))
        .collect();
    let previous = LAST_HARVEST
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(current);
    let Some(previous) = previous else {
        return Vec::new(); // first sample: nothing to diff against
    };
    let mut overrides = load_overrides();
    let mut changed = Vec::new();
    for icon in &snap.icons {
        let (x, y) = (icon.x + ox, icon.y + oy);
        let Some(&(px, py)) = previous.get(&icon.label.to_lowercase()) else {
            continue; // icon appeared since the last tick: not a drop
        };
        if (x - px).abs() < 8 && (y - py).abs() < 8 {
            continue; // did not move
        }
        if !cursor_near(x, y) {
            continue; // not the icon the user just dropped
        }
        let Some(target) = panels.iter().find(|panel| point_in(panel.rect_screen, x, y)) else {
            continue;
        };
        let Some(home) = panels.iter().find(|panel| {
            panel.labels.iter().any(|label| label.eq_ignore_ascii_case(&icon.label))
        }) else {
            continue; // unplaced icons are not drag-managed
        };
        if home.group_title == target.group_title {
            continue;
        }
        let key = icon.label.to_lowercase();
        if overrides
            .iter()
            .any(|(label, title)| *label == key && title.eq_ignore_ascii_case(&target.group_title))
        {
            continue;
        }
        overrides.retain(|(label, _)| *label != key);
        overrides.push((key, target.group_title.clone()));
        changed.push((icon.label.clone(), target.group_title.clone()));
    }
    if !changed.is_empty() {
        if let Err(error) = save_overrides(&overrides) {
            warn!(error = %error, "failed to persist drag overrides");
            return Vec::new();
        }
        info!(moves = changed.len(), "drag regrouped desktop icons");
    }
    changed
}

/// Idempotency: one move attempt per icon, then the accepted positions are
/// persisted (`Settle`) so a restart neither re-moves settled icons nor
/// re-measures a jittering layout. The desktop flow reflows asynchronously,
/// so the panel rects come from a snapshot taken after the moves settle.
/// Classify → layout → move the REAL icons onto lattice slots. Returns the
/// report plus the panel rects (screen coords) for the background window.
/// Icons that do not fit stay where they are; special shell icons are never
/// touched.
pub fn arrange(
    monitor: u32,
    group_specs: &[GroupSpec],
    options: &OrganizerOptions,
) -> Result<OrganizeOutput> {
    arrange_multi(&[(monitor, group_specs.to_vec())], options)
}

/// Multi-monitor arrange (rework): one snapshot and one classification, then
/// per-monitor panel planning inside each target monitor's rect (all in the
/// single desktop ListView's client space), then ONE dependency-ordered move
/// pass. Groups are assigned to monitors by `GroupSpec.monitor`; an icon can
/// be claimed by at most one group across all monitors.
pub fn arrange_multi(
    monitors: &[(u32, Vec<GroupSpec>)],
    options: &OrganizerOptions,
) -> Result<OrganizeOutput> {
    let _arranging = ArrangingGuard::acquire();
    // classification is label-stable across passes — compute once
    let first_snap = snapshot_icons().context("icon snapshot failed")?;
    // The raised-desktop video session hides the icon layer; Explorer then
    // refuses every position change (measured 93/93 refused). Bail early —
    // the daemon retries when the session ends and the icons come back.
    if !crate::icons::icons_visible() {
        info!("skipping arrange: the desktop icon layer is hidden (video session owns the desktop)");
        return Ok(OrganizeOutput {
            report: OrganizeReport { total: 0, moved: 0, panels: 0, unplaced: 0 },
            panels: Vec::new(),
            virtual_items: HashMap::new(),
        });
    }
    let (cox, coy) = first_snap.client_origin_screen;
    // BOTH desktop roots: Public Desktop entries appear in Explorer's icon
    // list too, and without them a folder installed for all users is
    // classified from its bare label (no is_dir knowledge) — it landed in
    // 其他 instead of 文件夹.
    let mut scan = scan_desktop(&desktop_dir());
    let public = PathBuf::from(r"C:\Users\Public\Desktop");
    let mut seen: HashSet<String> = scan.iter().map(|i| i.name.to_lowercase()).collect();
    for item in scan_desktop(&public) {
        if seen.insert(item.name.to_lowercase()) {
            scan.push(item);
        }
    }
    let labels: Vec<String> = first_snap.icons.iter().map(|i| i.label.clone()).collect();
    let saved_offsets = load_offsets();
    let spacing = (first_snap.spacing.0.max(8), first_snap.spacing.1.max(8));

    struct Segment {
        monitor_client: (i32, i32, i32, i32),
        scale: f32,
        panels: Vec<Panel>,
        moved_groups: HashSet<String>,
    }
    let mut segments: Vec<Segment> = Vec::new();
    let mut claimed_indices: HashSet<i32> = HashSet::new();

    for (si, &(monitor_index, ref specs)) in monitors.iter().enumerate() {
        let mon = pick_monitor(monitor_index)?;
        let mut opts = options.clone();
        opts.scale = ui_scale_for_monitor(mon.handle);
        let cards = classify_labels(&labels, &scan, specs, &opts);

        // group movable icons per configured card (display order), skipping
        // specials. Entries carry the ListView index — duplicate labels stay
        // distinct. An icon already claimed by an earlier monitor is skipped
        // so overlapping configs cannot assign it twice.
        let mut groups: Vec<PanelGroup> = Vec::new();
        for (index, spec) in specs.iter().enumerate() {
            if !spec.enabled {
                continue;
            }
            let mut items: Vec<SlotItem> = Vec::new();
            for (icon, card) in first_snap.icons.iter().zip(&cards) {
                if *card == Some(index) && !claimed_indices.contains(&icon.index) {
                    claimed_indices.insert(icon.index);
                    items.push(SlotItem { index: icon.index, label: icon.label.clone() });
                }
            }
            if !items.is_empty() {
                groups.push(PanelGroup { title: spec.title.as_str(), items, color: spec.color });
            }
        }
        for group in &mut groups {
            group.items.sort_by_key(|item| item.label.to_lowercase());
        }

        let monitor_client = (mon.left - cox, mon.top - coy, mon.right - cox, mon.bottom - coy);
        if si == 0 {
            // Kept for the (now unused) live-shift planner; harmless.
            *LAST_MONITOR_CLIENT.lock().unwrap_or_else(|e| e.into_inner()) = monitor_client;
        }
        let mut panels = compute_panels(&groups, &first_snap, monitor_client, &opts, false);

        // Drag-moved cards: shift their icon slots by the persisted cell
        // offset so the real icons follow the glass card.
        let mut moved_groups: HashSet<String> = HashSet::new();
        if !saved_offsets.is_empty() {
            let (sx, sy) = spacing;
            let (m_left, m_top, m_right, m_bottom) = monitor_client;
            for panel in &mut panels {
                let Some(&(dc, dr)) = saved_offsets
                    .get(&panel.layout_key)
                    .or_else(|| saved_offsets.get(&panel.title))
                else {
                    continue;
                };
                if dc == 0 && dr == 0 {
                    continue;
                }
                // Clamp the CELL shift, not the per-slot pixels: pixel clamps
                // can compress the block and throw half the slots off the
                // lattice, which Explorer re-snaps unpredictably.
                let title_h = scaled_px(TITLE_H, opts.scale);
                let panel_edge = scaled_px(PANEL_EDGE, opts.scale);
                let extent = |pick: fn(&(i32, i32)) -> i32| {
                    let mut lo = i32::MAX;
                    let mut hi = i32::MIN;
                    for slot in &panel.slots_client {
                        lo = lo.min(pick(slot));
                        hi = hi.max(pick(slot));
                    }
                    (lo, hi)
                };
                let (min_x, max_x) = extent(|s| s.0);
                let (min_y, max_y) = extent(|s| s.1);
                let max_left = if min_x > m_left { (min_x - m_left) / sx } else { 0 };
                let max_right = if max_x <= m_right - sx { (m_right - sx - max_x) / sx } else { 0 };
                let max_up = if min_y > m_top + title_h + panel_edge {
                    (min_y - m_top - title_h - panel_edge) / sy
                } else {
                    0
                };
                let max_down = if max_y <= m_bottom - sy { (m_bottom - sy - max_y) / sy } else { 0 };
                let (dc, dr) = (dc.clamp(-max_left, max_right), dr.clamp(-max_up, max_down));
                if dc == 0 && dr == 0 {
                    continue;
                }
                moved_groups.insert(panel.group_title.clone());
                let (dx, dy) = (dc * sx, dr * sy);
                for slot in &mut panel.slots_client {
                    slot.0 += dx;
                    slot.1 += dy;
                }
            }
        }
        segments.push(Segment { monitor_client, scale: opts.scale, panels, moved_groups });
    }

    // Cells of icons we will NOT move (shell specials such as 回收站/此电脑,
    // and overflow icons): computed BEFORE the resolver so a shoved card can
    // steer around them, and re-checked afterwards.
    let assigned: HashSet<i32> = segments
        .iter()
        .flat_map(|s| s.panels.iter().flat_map(|p| p.indices.iter().copied()))
        .collect();
    let blocked: HashSet<(i32, i32)> = first_snap
        .icons
        .iter()
        .filter(|icon| !assigned.contains(&icon.index))
        .map(|icon| (icon.x, icon.y))
        .collect();

    // Resolve dragged-card collisions per monitor, then derive each panel's
    // rect from its PLANNED slot block (disjoint by construction).
    let mut panels: Vec<Panel> = Vec::new();
    for mut seg in segments {
        if !seg.moved_groups.is_empty() {
            let dropped = resolve_drag_collisions(
                &mut seg.panels,
                &seg.moved_groups,
                &saved_offsets,
                seg.monitor_client,
                spacing,
                &blocked,
                scaled_px(TITLE_H, seg.scale),
            );
            if dropped > 0 {
                info!(dropped, "dropped slots no shove could clear off a dragged card");
            }
        }
        let dropped = drop_blocked_slots(&mut seg.panels, &blocked);
        if dropped > 0 {
            info!(dropped, "organizer slots blocked by non-movable icons");
        }
        let (fsx, fsy) = spacing;
        for panel in &mut seg.panels {
            let Some(rect) =
                rect_from_slots(&panel.slots_client, (fsx, fsy), seg.monitor_client, seg.scale)
            else {
                continue;
            };
            panel.rect_client = rect;
            panel.show_title = rect.1 > seg.monitor_client.1;
        }
        widen_panels(&mut seg.panels, seg.monitor_client, seg.scale);
        for panel in &mut seg.panels {
            panel.rect_screen = (
                panel.rect_client.0 + cox,
                panel.rect_client.1 + coy,
                panel.rect_client.2 + cox,
                panel.rect_client.3 + coy,
            );
        }
        panels.extend(seg.panels);
    }

    // Stable per-icon targets: ListView index → lattice slot.
    let targets = plan_targets(&panels);
    // Race guard: the video session can start between the snapshot and the
    // moves (measured: every move refused while the layer is hidden).
    if !targets.is_empty() && !crate::icons::icons_visible() {
        info!("aborting arrange: the icon layer went hidden mid-pass");
        return Ok(OrganizeOutput {
            report: OrganizeReport { total: 0, moved: 0, panels: 0, unplaced: 0 },
            panels: Vec::new(),
            virtual_items: HashMap::new(),
        });
    }
    let previous = load_settle();
    let mut settle: Settle = HashMap::new();
    let mover = IconMover::open()?;
    let current: HashMap<i32, (i32, i32)> = first_snap
        .icons
        .iter()
        .map(|icon| (icon.index, (icon.x, icon.y)))
        .collect();

    // Ordering matters: Explorer REFUSES to place an icon onto a cell that
    // another icon still occupies — it pushes the occupant down the column
    // (measured: 480→583→789 cascade). Inserting into an EMPTY cell is
    // honoured verbatim. So move the icons whose target is already free
    // first; each one frees its old cell for the next. Genuine cycles get one
    // spare cell from the empty columns next to the panels.
    let mut pending: Vec<(i32, (i32, i32), (i32, i32))> = targets
        .iter()
        .filter_map(|(&index, &target)| {
            let &cur = current.get(&index)?;
            (cur != target && !settled_skip(&previous, index, target, cur))
                .then_some((index, target, cur))
        })
        .collect();
    if !pending.is_empty() {
        // Restore point for "turn the organizer off". Only overwritten when
        // this run actually moves icons, so idle daemon restarts keep the
        // user's pre-organizer layout recoverable.
        crate::icons::save_restore_point()?;
    }
    let mut occupied: HashSet<(i32, i32)> = current.values().copied().collect();
    let mut attempted = 0usize;
    let mut refused = 0usize;
    let mut busted: HashSet<i32> = HashSet::new();
    let mut guard = 0usize;
    while !pending.is_empty() && guard < 400 {
        guard += 1;
        let mut blocked: Vec<(i32, (i32, i32), (i32, i32))> = Vec::new();
        for (index, target, cur) in pending.drain(..) {
            if cur == target {
                continue; // already there
            }
            if occupied.contains(&target) {
                blocked.push((index, target, cur)); // wait for the occupant
                continue;
            }
            attempted += 1;
            let after = mover.move_icon(index, target.0, target.1)?;
            occupied.remove(&cur);
            occupied.insert(after);
            if after != target {
                refused += 1; // Explorer refused even an empty cell
            }
        }
        pending = blocked;
        if pending.is_empty() {
            break;
        }
        // Nothing can move: break one cycle with a spare empty cell.
        let Some(position) = pending.iter().position(|(index, _, _)| !busted.contains(index))
        else {
            break;
        };
        let taken: HashSet<(i32, i32)> = occupied
            .iter()
            .copied()
            .chain(targets.values().copied())
            .collect();
        let temps = compute_temp_slots(
            first_snap.lattice,
            (first_snap.spacing.0.max(8), first_snap.spacing.1.max(8)),
            first_snap.client,
            &taken,
            pending.len(),
        );
        let (index, target, cur) = pending.remove(position);
        let Some(&temp) = temps.first() else {
            info!(
                waiting = pending.len() + 1,
                "organizer staging has no free cell left"
            );
            pending.push((index, target, cur));
            break; // no spare cell at all — leave them in place
        };
        attempted += 1;
        let after = mover.move_icon(index, temp.0, temp.1)?;
        if after == (temp.0, temp.1) {
            info!(index, temp = ?temp, "organizer staged a move-cycle icon");
        } else {
            refused += 1;
            info!(index, wanted = ?temp, after = ?after, "organizer staging move refused");
        }
        occupied.remove(&cur);
        occupied.insert(after);
        busted.insert(index);
        pending.push((index, target, after));
    }
    let unresolved: HashSet<i32> = pending.iter().map(|(index, _, _)| *index).collect();

    // Explorer applies the flow layout asynchronously; measuring too early
    // reads stale positions and makes the panels jitter across runs.
    std::thread::sleep(std::time::Duration::from_millis(700));

    // MEASURE, then draw: widen each panel to where its icons ACTUALLY
    // landed. Only icons that stayed near the slot block count — a refused
    // icon must not stretch a panel across the screen.
    let final_snap = snapshot_icons().context("final icon snapshot failed")?;
    let actual: HashMap<i32, (i32, i32)> =
        final_snap.icons.iter().map(|icon| (icon.index, (icon.x, icon.y))).collect();
    let mut moved_icons: HashSet<i32> = HashSet::new();
    for (&index, &target) in &targets {
        if unresolved.contains(&index) {
            continue; // never reached its slot: retry on the next run
        }
        let Some(&(x, y)) = actual.get(&index) else {
            continue;
        };
        settle.insert(index, (target.0, target.1, x, y));
        if current.get(&index).is_some_and(|&before| before != (x, y)) {
            moved_icons.insert(index);
        }
    }
    save_settle(&settle);
    info!(
        attempted,
        refused,
        unresolved = unresolved.len(),
        targets = targets.len(),
        "organizer placed icons (dependency order)"
    );

    let total = first_snap.icons.len();
    let placed = panels.iter().map(|p| p.indices.len()).sum::<usize>();
    let unplaced = total - placed;
    let moved_total = moved_icons.len();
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
        virtual_items: HashMap::new(),
    })
}

/// Virtual-mode arrange (ADR 0002 route A): scan the desktop FOLDERS instead
/// of Explorer's icon list view, classify, and lay out self-drawn cards. NO
/// cross-process icon moves happen here — the real icon layer is hidden
/// (list view SW_HIDE) and the cards draw their own icons and labels. Slots
/// live in SCREEN coordinates (client == screen: no list view involved).
pub fn arrange_virtual(
    monitor: u32,
    group_specs: &[GroupSpec],
    options: &OrganizerOptions,
) -> Result<OrganizeOutput> {
    let mon = pick_monitor(monitor)?;

    // Scan BOTH desktop roots; the user desktop shadows Public Desktop.
    let mut scan = scan_desktop(&desktop_dir());
    let public = PathBuf::from(r"C:\Users\Public\Desktop");
    let mut seen: HashSet<String> = scan.iter().map(|i| i.name.to_lowercase()).collect();
    for item in scan_desktop(&public) {
        if seen.insert(item.name.to_lowercase()) {
            scan.push(item);
        }
    }

    let labels: Vec<String> = scan.iter().map(|i| i.name.clone()).collect();
    let cards = classify_labels(&labels, &scan, group_specs, &options);

    let mut groups: Vec<PanelGroup> = Vec::new();
    for (index, spec) in group_specs.iter().enumerate() {
        if !spec.enabled {
            continue;
        }
        let items: Vec<SlotItem> = scan
            .iter()
            .enumerate()
            .zip(cards.iter())
            .filter(|(_, card)| **card == Some(index))
            .map(|((position, item), _)| SlotItem {
                index: position as i32,
                label: display_label(&item.name),
            })
            .collect();
        // Empty cards stay in the flow (compute_panels keep_empty): a card
        // vanishing the instant its last file leaves reads as a glitch.
        groups.push(PanelGroup { title: spec.title.as_str(), items, color: spec.color });
    }
    // Slot-order stability: order each card by the PERSISTED sequence
    // (card-item-order.txt), not a fresh alphabetical sort — a new file
    // landing early in the alphabet used to jump every later icon in the
    // card. New items append at the end; vanished items fall out.
    let saved_order = load_item_order();
    for group in &mut groups {
        let saved: Vec<String> = saved_order
            .iter()
            .filter(|(card, _)| card.eq_ignore_ascii_case(group.title))
            .map(|(_, label)| label.clone())
            .collect();
        group.items = order_items_stably(&saved, &group.items);
    }
    // Everything no enabled card claimed gets an explicit overflow card —
    // invisible files read as data loss on the user's desktop.
    let mut fallback = unclaimed_virtual_items(&scan, &cards, &options.ignored);
    let saved_unclaimed: Vec<String> = saved_order
        .iter()
        .filter(|(card, _)| card.eq_ignore_ascii_case("未归类"))
        .map(|(_, label)| label.clone())
        .collect();
    fallback = order_items_stably(&saved_unclaimed, &fallback);
    if !fallback.is_empty() {
        groups.push(PanelGroup { title: "未归类", items: fallback, color: None });
    }

    // Synthetic snapshot: the layout math is identical, the grid is ours.
    // 96x116 px at 96 DPI fits a 44 px icon plus a one-line label; both the
    // grid and the painter scale with the TARGET MONITOR's DPI (system DPI is
    // the primary's, useless on a mixed-DPI desktop) so a 150% laptop screen
    // gets 144x174 cells and a proportionally larger icon/label.
    let scale = ui_scale_for_monitor(mon.handle);
    let mut options = options.clone();
    options.scale = scale;
    let synthetic = crate::icons::IconSnapshot {
        icons: Vec::new(),
        spacing: (scaled_px(96, scale), scaled_px(116, scale)),
        lattice: (0, 0),
        client: (mon.right - mon.left, mon.bottom - mon.top),
        client_origin_screen: (0, 0),
    };
    let monitor_client = (mon.left, mon.top, mon.right, mon.bottom);
    let mut panels = compute_panels(&groups, &synthetic, monitor_client, &options, true);
    // A 1~2 item folder used to be a 116px sliver: the real path widens cards
    // to a readable minimum, virtual mode must do the same.
    widen_panels(&mut panels, monitor_client, scale);

    // Persisted card offsets: shift slots AND rects (client == screen here).
    // Stable chunk key; the legacy full-title key is still honoured. Moved
    // panels are collected so the drop clamp below can walk a card back off
    // another card it was dropped onto.
    let saved_offsets = load_offsets();
    let mut moved: Vec<(usize, (i32, i32), (i32, i32), String)> = Vec::new();
    for (index, panel) in panels.iter_mut().enumerate() {
        let matched_key = if saved_offsets.contains_key(&panel.layout_key) {
            panel.layout_key.clone()
        } else if saved_offsets.contains_key(&panel.title) {
            panel.title.clone()
        } else {
            continue;
        };
        let Some(&(dc, dr)) = saved_offsets.get(&matched_key) else {
            continue;
        };
        if dc == 0 && dr == 0 {
            continue;
        }
        let (dx, dy) = (dc * synthetic.spacing.0, dr * synthetic.spacing.1);
        for slot in &mut panel.slots_client {
            slot.0 += dx;
            slot.1 += dy;
        }
        panel.rect_client.0 += dx;
        panel.rect_client.1 += dy;
        panel.rect_client.2 += dx;
        panel.rect_client.3 += dy;
        panel.rect_screen.0 += dx;
        panel.rect_screen.1 += dy;
        panel.rect_screen.2 += dx;
        panel.rect_screen.3 += dy;
        moved.push((index, (dc, dr), (dx, dy), matched_key));
    }

    // Attach the real file items (slot order) — the background painter draws
    // these instead of punching holes for Explorer's icons. Key = panel TITLE
    // (unique, split chunks carry "(1/3)"): group_title collides across the
    // chunks of one split group and would keep only the last chunk's items.
    let mut virtual_items: HashMap<String, Vec<VirtualItem>> = HashMap::new();
    let mut claimed = 0usize;
    for panel in &panels {
        let items: Vec<VirtualItem> = panel
            .indices
            .iter()
            .filter_map(|&vid| scan.get(vid as usize))
            .map(|item| VirtualItem { path: item.path.clone(), label: display_label(&item.name) })
            .collect();
        claimed += items.len();
        virtual_items.insert(panel.title.clone(), items);
    }

    // Derive the card rects from the FINAL slots (mirrors the real path's
    // post-offset derivation). compute_panels filled rect_screen with (0,0,0,0)
    // — it only gets meaning after the real path's client→screen pass, which
    // virtual mode skips (client == screen here). Empty cards carry their
    // already-derived rect through unchanged.
    for panel in &mut panels {
        if panel.slots_client.is_empty() {
            panel.rect_screen = panel.rect_client;
            panel.show_title = panel.rect_client.1 > mon.top;
            continue;
        }
        let (mut min_x, mut min_y) = (i32::MAX, i32::MAX);
        let (mut max_x, mut max_y) = (i32::MIN, i32::MIN);
        for &(sx, sy) in &panel.slots_client {
            min_x = min_x.min(sx);
            min_y = min_y.min(sy);
            max_x = max_x.max(sx);
            max_y = max_y.max(sy);
        }
        if min_x > max_x {
            continue;
        }
        let rect = (
            min_x - scaled_px(PANEL_PAD_X, scale),
            min_y - scaled_px(TITLE_H, scale) - scaled_px(PANEL_EDGE, scale),
            max_x + panel.cell.0 + scaled_px(PANEL_PAD_X, scale),
            max_y + panel.cell.1 - 6,
        );
        panel.rect_client = rect;
        panel.rect_screen = rect;
        panel.show_title = rect.1 > mon.top;
    }

    // Drop clamp: a dragged card must never land ON another card (virtual
    // mode has no shove machinery — overlapping glass reads as a glitch and
    // makes hit-testing ambiguous). Walk the offset back toward zero, whole
    // cells, dominant axis first, until the card is clear; persist the
    // corrected offset so the next drag starts from reality.
    let mut corrections: Vec<(String, i32, i32)> = Vec::new();
    for &(index, (dc, dr), (adx, ady), ref key) in &moved {
        let base = {
            let panel = &panels[index];
            (
                panel.rect_screen.0 - adx,
                panel.rect_screen.1 - ady,
                panel.rect_screen.2 - adx,
                panel.rect_screen.3 - ady,
            )
        };
        let cell = panels[index].cell;
        let others: Vec<(i32, i32, i32, i32)> = panels
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != index)
            .map(|(_, p)| p.rect_screen)
            .collect();
        let final_cells = shrink_offset_until_clear((dc, dr), |c| {
            let (ox, oy) = (c.0 * cell.0, c.1 * cell.1);
            let cand = (base.0 + ox, base.1 + oy, base.2 + ox, base.3 + oy);
            others.iter().any(|other| rects_overlap(cand, *other))
        });
        if final_cells != (dc, dr) {
            let (cdx, cdy) = (
                (final_cells.0 - dc) * synthetic.spacing.0,
                (final_cells.1 - dr) * synthetic.spacing.1,
            );
            let panel = &mut panels[index];
            for slot in &mut panel.slots_client {
                slot.0 += cdx;
                slot.1 += cdy;
            }
            panel.rect_client.0 += cdx;
            panel.rect_client.1 += cdy;
            panel.rect_client.2 += cdx;
            panel.rect_client.3 += cdy;
            panel.rect_screen.0 += cdx;
            panel.rect_screen.1 += cdy;
            panel.rect_screen.2 += cdx;
            panel.rect_screen.3 += cdy;
            corrections.push((key.clone(), final_cells.0, final_cells.1));
        }
    }
    for (key, dx, dy) in corrections {
        if let Err(error) = set_offset(&key, dx, dy) {
            warn!(error = %error, "failed to persist clamped card offset");
        } else {
            info!(key = %key, dx, dy, "card drop clamped to a clear spot");
        }
    }

    // The real icon layer is hidden: the cards ARE the desktop now.
    if let Err(error) = crate::icons::set_icons_visible_hardway(false) {
        info!(error = %error, "could not hide the real desktop icon layer");
    }
    // Persist the final slot order so the NEXT scan keeps every icon's slot
    // stable (new files append instead of reshuffling the card).
    save_item_order(&panels);

    info!(
        total = scan.len(),
        claimed,
        panels = panels.len(),
        unplaced = scan.len() - claimed,
        "virtual arrange"
    );
    Ok(OrganizeOutput {
        report: OrganizeReport {
            total: scan.len(),
            moved: 0,
            panels: panels.len(),
            unplaced: scan.len() - claimed,
        },
        panels,
        virtual_items,
    })
}

fn desktop_dir() -> PathBuf {
    std::env::var("NVDESK_ORGANIZER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dirs::desktop_dir().unwrap_or_else(|| PathBuf::from(".")))
}

pub struct MonitorRect {
    /// Win32 HMONITOR — needed to ask this monitor (not the primary) for DPI.
    pub handle: isize,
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
                    handle: hmon as isize,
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
        handle: mon.handle,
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

    #[test]
    fn route_from_config_covers_disabled_both_icon_routes() {
        assert_eq!(IconRoute::from_config(false, true), IconRoute::Disabled);
        assert_eq!(IconRoute::from_config(false, false), IconRoute::Disabled);
        assert_eq!(IconRoute::from_config(true, true), IconRoute::Virtual);
        assert_eq!(IconRoute::from_config(true, false), IconRoute::Real);
    }

    #[test]
    fn all_route_transitions_are_explicit() {
        use IconRoute as R;
        use RouteAction as A;
        let table = [
            ((R::Disabled, R::Disabled), A::None),
            ((R::Disabled, R::Virtual), A::None),
            ((R::Disabled, R::Real), A::None),
            ((R::Virtual, R::Virtual), A::None),
            // Regression: virtual→real must restore the ListView before the
            // daemon's icons_visible() guard runs, or the config is dropped and
            // the desktop ends up with neither cards nor real icons.
            ((R::Virtual, R::Real), A::RestoreIconsAndArrange),
            ((R::Virtual, R::Disabled), A::RestoreIconsAndHideCards),
            ((R::Real, R::Virtual), A::None),
            ((R::Real, R::Real), A::None),
            ((R::Real, R::Disabled), A::HideCards),
        ];
        for ((prev, next), expected) in table {
            assert_eq!(route_transition(prev, next), expected, "{prev:?} -> {next:?}");
        }
    }

    #[test]
    fn route_actions_describe_their_side_effects() {
        assert!(!RouteAction::None.restores_icons());
        assert!(!RouteAction::HideCards.restores_icons());
        assert!(RouteAction::RestoreIcons.restores_icons());
        assert!(RouteAction::RestoreIconsAndArrange.restores_icons());
        assert!(RouteAction::RestoreIconsAndHideCards.restores_icons());

        assert!(!RouteAction::None.hides_cards());
        assert!(!RouteAction::RestoreIcons.hides_cards());
        assert!(!RouteAction::RestoreIconsAndArrange.hides_cards());
        assert!(RouteAction::HideCards.hides_cards());
        assert!(RouteAction::RestoreIconsAndHideCards.hides_cards());
    }

    #[test]
    fn virtual_grid_scales_at_common_dpi_steps() {
        assert_eq!(scaled_px(96, 1.0), 96);
        assert_eq!(scaled_px(96, 1.25), 120);
        assert_eq!(scaled_px(96, 1.5), 144);
        assert_eq!(scaled_px(116, 1.5), 174);
        assert_eq!(scaled_px(116, 2.0), 232);
        assert_eq!(scaled_px(1, 0.5), 1, "a cell dimension can never round to zero");
        assert_eq!(dpi_to_scale(96), 1.0);
        assert_eq!(dpi_to_scale(120), 1.25);
        assert_eq!(dpi_to_scale(192), 2.0);
        assert_eq!(dpi_to_scale(0), 1.0, "a failed DPI query must not collapse the grid");
        assert_eq!(dpi_to_scale(999), 2.5, "exotic DPI is clamped");
    }

    #[test]
    fn card_layout_key_survives_item_count_changes() {
        let s = snap((0, 0), (96, 116), (2560, 1440));
        let mon = (0, 0, 2560, 1440);
        let few = compute_panels(&groups(&[("文件夹", 2)]), &s, mon, &opts(), false);
        let many = compute_panels(&groups(&[("文件夹", 12)]), &s, mon, &opts(), false);
        assert_eq!(few[0].layout_key, "文件夹#0");
        assert_eq!(many[0].layout_key, "文件夹#0", "the drag-offset key must not contain the count");
        assert_ne!(few[0].title, many[0].title, "the display title still shows the count");
    }

    #[test]
    fn dpi_scale_grows_title_strip_and_widens_one_item_cards() {
        let mon = (0, 0, 2560, 1440);
        let g = groups(&[("文件夹", 2)]);
        let low = compute_panels(&g, &snap((0, 0), (96, 116), (2560, 1440)), mon, &opts(), false);
        let mut hi_opts = opts();
        hi_opts.scale = 2.0;
        let hi = compute_panels(
            &g,
            &snap((0, 0), (192, 232), (2560, 1440)),
            mon,
                        &hi_opts,
            false,
        );
        assert!(hi[0].slots_client[0].1 > low[0].slots_client[0].1,
            "a 200% monitor must reserve a taller title strip");

        let mut narrow = compute_panels(&g, &snap((0, 0), (96, 116), (2560, 1440)), mon, &opts(), false);
        widen_panels(&mut narrow, mon, 1.0);
        let w1 = narrow[0].rect_client.2 - narrow[0].rect_client.0;
        assert!(w1 >= MIN_PANEL_W, "one-item folders must not be a sliver");
        widen_panels(&mut narrow, mon, 2.0);
        let w2 = narrow[0].rect_client.2 - narrow[0].rect_client.0;
        assert!(w2 >= scaled_px(MIN_PANEL_W, 2.0), "widen_panels honours monitor DPI");
    }

    fn temp_scan_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nvdesk-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_desktop_skips_shell_junk() {
        let dir = temp_scan_dir("scan");
        std::fs::write(dir.join("desktop.ini"), b"junk").unwrap();
        std::fs::write(dir.join("$RECYCLE.BIN"), b"junk").unwrap();
        std::fs::write(dir.join("report.txt"), b"body").unwrap();
        std::fs::create_dir(dir.join("项目")).unwrap();

        let items = scan_desktop(&dir);
        let mut names: Vec<_> = items.iter().map(|i| i.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["report.txt", "项目"]);
        assert!(items.iter().find(|i| i.name == "项目").unwrap().is_dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_desktop_skips_hidden_files() {
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;

        let dir = temp_scan_dir("hidden");
        let hidden = dir.join("secret.txt");
        std::fs::write(&hidden, b"x").unwrap();
        std::fs::write(dir.join("plain.txt"), b"y").unwrap();
        let wide: Vec<u16> = hidden.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) }, 0);

        let names: Vec<_> = scan_desktop(&dir).iter().map(|i| i.name.clone()).collect();
        assert_eq!(names, vec!["plain.txt".to_string()]);

        unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_NORMAL) };
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn desktop_fingerprint_tracks_add_rename_delete_but_not_shell_junk() {
        let dir = temp_scan_dir("fp");
        let roots = [dir.clone()];
        let empty = desktop_fingerprint(&roots);

        std::fs::write(dir.join("a.txt"), b"one").unwrap();
        let added = desktop_fingerprint(&roots);
        assert_ne!(empty, added);
        assert_eq!(added, desktop_fingerprint(&roots), "sampling must be stable");

        std::fs::write(dir.join("desktop.ini"), b"shell junk").unwrap();
        assert_eq!(added, desktop_fingerprint(&roots), "desktop.ini must not rescan cards");

        std::fs::rename(dir.join("a.txt"), dir.join("b.txt")).unwrap();
        let renamed = desktop_fingerprint(&roots);
        assert_ne!(added, renamed, "rename is a card change, not a no-op");

        std::fs::remove_file(dir.join("b.txt")).unwrap();
        let deleted = desktop_fingerprint(&roots);
        assert_ne!(renamed, deleted);
        assert_eq!(deleted, empty, "returning to an empty desktop restores the base hash");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn snap(lattice: (i32, i32), spacing: (i32, i32), client: (i32, i32)) -> IconSnapshot {
        IconSnapshot {
            icons: Vec::new(),
            spacing,
            lattice,
            client,
            client_origin_screen: (0, 0),
        }
    }

    fn groups<'a>(counts: &'a [(&'a str, usize)]) -> Vec<PanelGroup<'a>> {
        let mut next_index = 0i32;
        counts
            .iter()
            .map(|(t, n)| {
                let items = (0..*n)
                    .map(|i| {
                        let item = SlotItem {
                            index: next_index,
                            label: format!("{t}-{i:03}"),
                        };
                        next_index += 1;
                        item
                    })
                    .collect();
                PanelGroup { title: t, items, color: None }
            })
            .collect()
    }

    fn opts() -> OrganizerOptions {
        OrganizerOptions::default()
    }

    #[test]
    fn slots_are_lattice_aligned_and_chunked() {
        // Explorer-like: spacing 150x244, lattice origin (22, 171)
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 40)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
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
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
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

    /// Four cards in display order: 文档(0) 安装包(1) 文件夹(2) 其他(3).
    fn specs() -> Vec<GroupSpec> {
        vec![
            GroupSpec {
                title: "文档".into(),
                kind: GroupKind::Ext,
                extensions: vec!["docx".into(), "pdf".into()],
                include: Vec::new(),
                color: None,
                enabled: true,
                monitor: None,
            },
            GroupSpec {
                title: "安装包".into(),
                kind: GroupKind::Ext,
                extensions: vec!["exe".into(), "msi".into()],
                include: Vec::new(),
                color: None,
                enabled: true,
                monitor: None,
            },
            GroupSpec {
                title: "文件夹".into(),
                kind: GroupKind::Dirs,
                extensions: vec![],
                include: Vec::new(),
                color: None,
                enabled: true,
                monitor: None,
            },
            GroupSpec {
                title: "其他".into(),
                kind: GroupKind::Other,
                extensions: vec![],
                include: Vec::new(),
                color: None,
                enabled: true,
                monitor: None,
            },
        ]
    }

    #[test]
    fn manual_include_beats_rules_and_ignore_leaves_icons_alone() {
        let scan = vec![
            DesktopItem { path: PathBuf::from("C:/d/项目"), name: "项目".into(), is_dir: true },
            DesktopItem { path: PathBuf::from("C:/d/临时.tmp"), name: "临时.tmp".into(), is_dir: false },
        ];
        let mut cards_specs = specs();
        // Put the folder into 文档 manually (would otherwise go to 文件夹).
        cards_specs[0].include = vec!["项目".into(), "报告.docx".into()];
        let labels = vec!["项目".to_string(), "临时".to_string(), "报告".to_string()];
        let options = OrganizerOptions { ignored: vec!["*.tmp".to_string()], ..opts() };
        let cards = classify_labels(&labels, &scan, &cards_specs, &options);
        assert_eq!(cards[0], Some(0), "manual include wins over the folder rule");
        assert_eq!(cards[1], None, "*.tmp is ignored");
        assert_eq!(cards[2], Some(0), "include matches the label stem");
        // An accent colour travels into every panel chunk of that card.
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let mut panel_groups = groups(&[("文档", 6)]);
        panel_groups[0].color = Some(0x00FF7F00);
        let panels = compute_panels(&panel_groups, &s, (0, 0, 2560, 1440), &opts(), false);
        assert_eq!(panels[0].color, Some(0x00FF7F00));
    }

    #[test]
    fn drag_override_beats_every_rule() {
        let scan = vec![DesktopItem {
            path: PathBuf::from("C:/d/报告.docx"),
            name: "报告.docx".into(),
            is_dir: false,
        }];
        let mut groups = specs();
        groups[0].include = vec!["报告".into()]; // 文档 claims it manually
        let options = OrganizerOptions {
            overrides: vec![("报告".to_string(), "其他".to_string())],
            ..opts()
        };
        let cards = classify_labels(&["报告".to_string()], &scan, &groups, &options);
        assert_eq!(cards[0], Some(3), "a drag into 其他 outranks include/extension");
    }

    #[test]
    fn dragged_card_shoves_stationary_card_out_of_the_way() {
        // 2560×1440 packs cards side by side: 文件夹 cols 13-14, 其他 cols 9-10.
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 6), ("其他", 6)]);
        let mut panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        assert_eq!(panels.len(), 2);
        let (sx, sy) = panels[0].cell;
        // Drag 文件夹 left until it sits exactly on 其他's slot block.
        let dx_cells = (panels[0].slots_client[0].0 - panels[1].slots_client[0].0) / sx;
        assert!(dx_cells > 0, "fixture expects horizontal neighbours");
        for slot in &mut panels[0].slots_client {
            slot.0 -= dx_cells * sx;
        }
        let dropped_position = panels[0].slots_client.clone();
        let moved: HashSet<String> = [panels[0].group_title.clone()].into_iter().collect();
        let offsets: HashMap<String, (i32, i32)> =
            [(panels[0].title.clone(), (-dx_cells, 0))].into_iter().collect();
        let dropped = resolve_drag_collisions(
            &mut panels,
            &moved,
            &offsets,
            (0, 0, 2560, 1440),
            (sx, sy),
            &HashSet::new(),
            TITLE_H,
        );
        assert_eq!(dropped, 0, "an open desktop always finds a shove");
        assert_eq!(panels[0].slots_client, dropped_position, "the dropped card never moves again");
        assert_eq!(panels[0].indices.len(), 6);
        assert_eq!(panels[1].indices.len(), 6, "the shoved card keeps every icon");
        let dragged_cells: HashSet<(i32, i32)> =
            panels[0].slots_client.iter().copied().collect();
        for &(x, y) in &panels[1].slots_client {
            assert!(!dragged_cells.contains(&(x, y)), "stationary slot still collides");
            assert_eq!((x - 22) % sx, 0, "shoved slot off the lattice");
            assert_eq!((y - 171) % sy, 0, "shoved slot off the lattice");
        }
    }

    #[test]
    fn pinned_stationary_card_falls_back_to_dropping_slots() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 6), ("其他", 6)]);
        let mut panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        let (sx, sy) = panels[0].cell;
        let dx_cells = (panels[0].slots_client[0].0 - panels[1].slots_client[0].0) / sx;
        for slot in &mut panels[0].slots_client {
            slot.0 -= dx_cells * sx;
        }
        // Every lattice cell that is not one of the two cards' own slots is
        // occupied by an unmovable icon: no shove can end on a free cell, so
        // the resolver must stop and the fallback drops the colliding slots.
        let mut blocked: HashSet<(i32, i32)> = HashSet::new();
        for c in 0..17i32 {
            for r in 0..6i32 {
                let cell = (22 + c * sx, 171 + r * sy);
                if !panels.iter().any(|p| p.slots_client.contains(&cell)) {
                    blocked.insert(cell);
                }
            }
        }
        let moved: HashSet<String> = [panels[0].group_title.clone()].into_iter().collect();
        let offsets: HashMap<String, (i32, i32)> =
            [(panels[0].title.clone(), (-dx_cells, 0))].into_iter().collect();
        let dropped = resolve_drag_collisions(
            &mut panels,
            &moved,
            &offsets,
            (0, 0, 2560, 1440),
            (sx, sy),
            &blocked,
            TITLE_H,
        );
        let stationary = panels
            .iter()
            .find(|p| p.group_title == "其他")
            .expect("stationary card survives the fallback");
        assert_eq!(stationary.indices.len(), 6, "stationary card keeps every icon");
        assert!(dropped >= 6, "all six colliding slots are dropped, got {dropped}");
        let stationary_cells: HashSet<(i32, i32)> =
            stationary.slots_client.iter().copied().collect();
        if let Some(dragged) = panels.iter().find(|p| p.group_title == "文件夹") {
            for slot in &dragged.slots_client {
                assert!(!stationary_cells.contains(slot), "dropped slot still collides");
            }
        }
    }

    #[test]
    fn live_shift_carries_the_block_cell_by_cell() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 6), ("其他", 6)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        // 文件夹 sits at cols 13-14 rows 0-2; one lattice step left is open space.
        let moves = plan_live_shift(&panels, "文件夹", (0, 0), (-1, 0), (0, 0, 2560, 1440));
        assert_eq!(moves.len(), 6, "open space: every icon follows");
        let mut seen = HashSet::new();
        for (index, x, y) in moves {
            let slot = panels[0]
                .indices
                .iter()
                .position(|&i| i == index)
                .and_then(|k| panels[0].slots_client.get(k))
                .copied()
                .expect("moved index belongs to the dragged card");
            assert_eq!((x, y), (slot.0 - 150, slot.1), "one exact lattice step left");
            assert!(seen.insert((index, x, y)), "duplicate live target");
            assert!(!panels[1].slots_client.contains(&(x, y)), "target hits another card");
        }
    }

    #[test]
    fn live_shift_stalls_at_a_foreign_card() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文件夹", 6), ("其他", 6)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        // From -2 cells the icons sit at cols 11-12; -3 would push the leftmost
        // column onto 其他's col 10, which cascade-blocks the whole shift.
        let stalled = plan_live_shift(&panels, "文件夹", (-2, 0), (-3, 0), (0, 0, 2560, 1440));
        assert!(stalled.is_empty(), "no icon may enter another card's slots");
        // But the step BEFORE it moves freely.
        let approach = plan_live_shift(&panels, "文件夹", (-1, 0), (-2, 0), (0, 0, 2560, 1440));
        assert_eq!(approach.len(), 6);
    }

    #[test]
    fn classification_uses_scan_disambiguation() {
        let scan = vec![
            DesktopItem { path: PathBuf::from("C:/d/报告.docx"), name: "报告.docx".into(), is_dir: false },
            DesktopItem { path: PathBuf::from("C:/d/工具"), name: "工具".into(), is_dir: true },
            DesktopItem { path: PathBuf::from("C:/d/setup.exe"), name: "setup.exe".into(), is_dir: false },
        ];
        let labels = vec!["报告".to_string(), "工具".to_string(), "setup".to_string(), "未知.abc".to_string(), "回收站".to_string()];
        let cards = classify_labels(&labels, &scan, &specs(), &opts());
        assert_eq!(cards[0], Some(0), "报告.docx belongs to 文档");
        assert_eq!(cards[1], Some(2), "a folder belongs to 文件夹");
        assert_eq!(cards[2], Some(1), "setup.exe belongs to 安装包");
        assert_eq!(cards[3], Some(3), "unknown extensions fall into 其他");
        assert_eq!(cards[4], None, "shell specials are left alone");
    }

    #[test]
    fn disabled_cards_claim_nothing_and_titles_are_editable() {
        let mut custom = specs();
        custom[0].enabled = false; // 文档 disabled
        custom[1].title = "程序".into(); // renamed card
        let scan = vec![DesktopItem {
            path: PathBuf::from("C:/d/报告.docx"),
            name: "报告.docx".into(),
            is_dir: false,
        }];
        let cards = classify_labels(&["报告".to_string()], &scan, &custom, &opts());
        // .docx no longer matches a disabled card → falls through to 其他
        assert_eq!(cards[0], Some(3));

        let scan = vec![DesktopItem {
            path: PathBuf::from("C:/d/setup.exe"),
            name: "setup.exe".into(),
            is_dir: false,
        }];
        let cards = classify_labels(&["setup".to_string()], &scan, &custom, &opts());
        let card = cards[0].expect("setup.exe must be claimed");
        assert_eq!(custom[card].title, "程序");
    }

    #[test]
    fn overflow_stays_unplaced_not_truncated() {
        // narrow monitor: only one panel column fits
        let s = snap((22, 171), (150, 244), (1000, 1440));
        let g = groups(&[("文件夹", 90)]);
        let panels = compute_panels(&g, &s, (0, 0, 1000, 1440), &opts(), false);
        let total_slots: usize = panels.iter().map(|p| p.slots_client.len()).sum();
        // 1000-wide monitor fits 1000/150 ≈ 6 lattice columns → 1 panel per
        // column band (3 cols each): some of the 90 items stay unplaced
        assert!(total_slots < 90, "expected overflow, got {total_slots} slots");
    }

    #[test]
    fn duplicate_labels_get_distinct_slots() {
        // Real machine: files with hidden extensions show the same label.
        // Keying by label collapsed them onto one slot (42 icons churned).
        let s = snap((22, 171), (94, 129), (2560, 1440));
        let g = vec![PanelGroup {
            title: "其他",
            items: vec![
                SlotItem { index: 3, label: "报告".into() },
                SlotItem { index: 7, label: "报告".into() },
                SlotItem { index: 9, label: "报告".into() },
            ],
            color: None,
        }];
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        let targets = plan_targets(&panels);
        assert_eq!(targets.len(), 3, "each item needs its own target");
        let mut slots: Vec<(i32, i32)> = targets.values().copied().collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), 3, "slots must not collide");
        assert!(targets.contains_key(&3) && targets.contains_key(&7) && targets.contains_key(&9));
    }

    #[test]
    fn blocked_slots_are_dropped_and_columns_stay_aligned() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let mut g = groups(&[("文件夹", 12)]);
        g[0].items[0].label = "占用槽".into();
        let mut panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        // Pretend a special shell icon sits exactly on the first slot.
        let blocked_slot = panels[0].slots_client[0];
        let blocked: HashSet<(i32, i32)> = [blocked_slot].into_iter().collect();
        let dropped = drop_blocked_slots(&mut panels, &blocked);
        assert_eq!(dropped, 1);
        let total: usize = panels.iter().map(|p| p.slots_client.len()).sum();
        assert_eq!(total, 11);
        for panel in &panels {
            // labels / indices / slots must stay in lockstep after the drop
            assert_eq!(panel.labels.len(), panel.indices.len());
            assert_eq!(panel.indices.len(), panel.slots_client.len());
            assert!(!panel.slots_client.contains(&blocked_slot));
        }
        assert!(!panels.iter().flat_map(|p| p.labels.iter()).any(|l| l == "占用槽"));
    }

    #[test]
    fn settle_skips_only_unchanged_targets() {
        let mut previous = Settle::new();
        previous.insert(7, (100, 200, 104, 200));
        // same target + still where Explorer accepted it → no move
        assert!(settled_skip(&previous, 7, (100, 200), (104, 200)));
        // user dragged the icon away → move it back
        assert!(!settled_skip(&previous, 7, (100, 200), (300, 400)));
        // layout changed → re-target even though the icon did not move
        assert!(!settled_skip(&previous, 7, (150, 200), (104, 200)));
        // unknown icon → move
        assert!(!settled_skip(&previous, 8, (100, 200), (100, 200)));
    }

    #[test]
    fn card_rect_follows_the_planned_slots_and_clips_to_the_monitor() {
        let slots = [(1800, 900), (1894, 900), (1800, 1029)];
        let rect = rect_from_slots(&slots, (94, 129), (0, 0, 2560, 1440), 1.0).unwrap();
        assert_eq!(rect.0, 1800 - PANEL_PAD_X);
        assert_eq!(rect.1, 900 - TITLE_H - PANEL_EDGE);
        assert!(rect.2 < 2560 && rect.3 <= 1440);

        // Monitor top below the title strip → the card is clipped to the
        // monitor (the title is dropped by the caller).
        let rect2 = rect_from_slots(&slots, (94, 129), (0, 872, 2560, 1440), 1.0).unwrap();
        assert_eq!(rect2.1, 872);
    }

    #[test]
    fn neighbouring_cards_never_cross() {
        // Two bands side by side plus a stacked card: the glass rects must
        // not intersect, or the desktop shows two boxes crossing each other.
        let s = snap((61, 68), (75, 103), (6960, 2169));
        let g = groups(&[("文件夹", 40), ("文档", 9), ("其他", 6)]);
        let mut panels = compute_panels(&g, &s, (4400, 0, 6960, 2169), &opts(), false);
        assert!(panels.len() > 2, "expected several cards");
        for panel in &mut panels {
            if let Some(rect) =
                rect_from_slots(&panel.slots_client, (75, 103), (4400, 0, 6960, 2169), 1.0)
            {
                panel.rect_client = rect;
            }
        }
        widen_panels(&mut panels, (4400, 0, 6960, 2169), 1.0);
        for (i, a) in panels.iter().enumerate() {
            for (j, b) in panels.iter().enumerate() {
                if i == j {
                    continue;
                }
                let overlap = a.rect_client.0 < b.rect_client.2
                    && b.rect_client.0 < a.rect_client.2
                    && a.rect_client.1 < b.rect_client.3
                    && b.rect_client.1 < a.rect_client.3;
                assert!(
                    !overlap,
                    "cards {} and {} overlap: {:?} vs {:?}",
                    i,
                    j,
                    a.rect_client,
                    b.rect_client
                );
            }
        }
    }

    #[test]
    fn temp_slots_avoid_used_columns_and_stay_on_lattice() {
        // Real geometry from the probe: spacing 75x103, lattice (61,68).
        let taken: HashSet<(i32, i32)> =
            [(4411, 171), (6661, 274), (6736, 480)].into_iter().collect();
        let temps = compute_temp_slots((61, 68), (75, 103), (6960, 2169), &taken, 5);
        assert_eq!(temps.len(), 5, "one spare cell per pending icon");
        for &(x, y) in &temps {
            assert_ne!(x, 4411, "staged into a column that holds an icon");
            assert_ne!(x, 6661);
            assert_ne!(x, 6736);
            assert_eq!((x - 61) % 75, 0, "temp x off lattice: {x}");
            assert_eq!((y - 68) % 103, 0, "temp y off lattice: {y}");
            assert!((61..6960).contains(&x) && (68..2169).contains(&y));
        }
        let mut dedup = temps.clone();
        dedup.sort_unstable();
        dedup.dedup();
        assert_eq!(dedup.len(), 5, "temp cells must be distinct");
        // Right-to-left scanning must land next to the panels (primary
        // monitor), not on the far-left display.
        assert!(temps.iter().all(|&(x, _)| x >= 4411));
    }

    #[test]
    fn panels_are_three_columns_wide_and_never_share_cells() {
        // Real geometry from the probe: spacing 75x103, lattice (61,68),
        // primary monitor client x 4400..6960.
        let s = snap((61, 68), (75, 103), (6960, 2169));
        let g = groups(&[("文件夹", 30), ("其他", 20), ("文档", 5)]);
        let panels = compute_panels(&g, &s, (4400, 0, 6960, 2169), &opts(), false);
        assert!(!panels.is_empty());
        let mut seen: HashSet<(i32, i32)> = HashSet::new();
        for panel in &panels {
            for &(x, y) in &panel.slots_client {
                assert!(seen.insert((x, y)), "two panels share cell ({x},{y})");
            }
            for &(x, y) in &panel.slots_client {
                assert!(
                    x >= panel.rect_client.0 && x + 75 <= panel.rect_client.2,
                    "slot ({x},{y}) outside its panel rect {:?}",
                    panel.rect_client
                );
                assert!(
                    y >= panel.rect_client.1 && y + 103 - 6 <= panel.rect_client.3,
                    "slot ({x},{y}) outside its panel rect {:?}",
                    panel.rect_client
                );
            }
            let width = panel.rect_client.2 - panel.rect_client.0;
            assert!(
                width <= 3 * 75 + 2 * PANEL_PAD_X,
                "panel wider than 3 columns: {width}"
            );
        }
    }

    #[test]
    fn stacked_panels_never_overlap_and_keep_their_title_strip() {
        // One big group splits into several panels stacked down the column;
        // each panel's rect includes the title strip above its first icon row.
        let s = snap((61, 68), (75, 103), (6960, 2169));
        let g = groups(&[("文件夹", 128)]);
        let panels = compute_panels(&g, &s, (4400, 0, 6960, 2169), &opts(), false);
        assert!(panels.len() > 1, "expected the group to split");
        for (i, a) in panels.iter().enumerate() {
            for b in panels.iter().skip(i + 1) {
                let overlap = a.rect_client.0 < b.rect_client.2
                    && b.rect_client.0 < a.rect_client.2
                    && a.rect_client.1 < b.rect_client.3
                    && b.rect_client.1 < a.rect_client.3;
                assert!(
                    !overlap,
                    "panels overlap: {:?} vs {:?}",
                    a.rect_client, b.rect_client
                );
            }
        }
    }

    #[test]
    fn small_groups_stack_in_one_column_and_get_a_readable_width() {
        let s = snap((61, 68), (75, 103), (6960, 2169));
        let g = groups(&[("文档", 3)]);
        let mut panels = compute_panels(&g, &s, (4400, 0, 6960, 2169), &opts(), false);
        assert_eq!(panels.len(), 1);
        let xs: HashSet<i32> = panels[0].slots_client.iter().map(|&(x, _)| x).collect();
        assert_eq!(xs.len(), 1, "a 3-icon group must stack in one column");
        let slots = panels[0].slots_client.clone();
        panels[0].rect_client =
            rect_from_slots(&slots, (75, 103), (4400, 0, 6960, 2169), 1.0).unwrap();
        widen_panels(&mut panels, (4400, 0, 6960, 2169), 1.0);
        assert!(
            panels[0].rect_client.2 - panels[0].rect_client.0 >= MIN_PANEL_W,
            "one-column panel too narrow for its title: {:?}",
            panels[0].rect_client
        );
    }

    #[test]
    fn panel_titles_report_their_own_count() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("文档", 4), ("图片", 2)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        for panel in &panels {
            assert!(
                panel.title.ends_with(&format!("· {} 项", panel.labels.len())),
                "title {:?} must count its {} members",
                panel.title,
                panel.labels.len()
            );
        }
    }

    #[test]
    fn split_groups_number_their_cards() {
        // 128 items on a small monitor → several cards; each one says which
        // part it is, otherwise the desktop shows two identical titles.
        let s = snap((61, 68), (75, 103), (6960, 2169));
        let g = groups(&[("文件夹", 128)]);
        let panels = compute_panels(&g, &s, (4400, 0, 6960, 2169), &opts(), false);
        assert!(panels.len() > 1, "expected the group to split");
        for (i, panel) in panels.iter().enumerate() {
            assert!(
                panel
                    .title
                    .ends_with(&format!("({}/{})", i + 1, panels.len())),
                "title {:?} must number the card",
                panel.title
            );
        }
    }

    /// The real measured geometry on this machine: half-cell spacing 75x122,
    /// lattice (61,49), primary monitor client rect (3800,85)-(6360,1525).
    /// Slots must land on the icons' own lattice and cards must stay inside the
    /// monitor — this is the configuration that was broken when the planner
    /// used the API's twice-as-sparse 150x244.
    #[test]
    fn panels_follow_the_measured_half_cell_grid() {
        let s = snap((61, 49), (75, 122), (3480, 1084));
        let g = groups(&[("文件夹", 40), ("文档", 9), ("其他", 6)]);
        let mut panels = compute_panels(&g, &s, (3800, 85, 6360, 1525), &opts(), false);
        assert!(panels.len() > 2, "expected several cards");
        for panel in &mut panels {
            for &(x, y) in &panel.slots_client {
                assert_eq!((x - 61) % 75, 0, "slot x off lattice: {x}");
                assert_eq!((y - 49) % 122, 0, "slot y off lattice: {y}");
                assert!((3800..6360).contains(&x), "slot outside monitor: {x}");
            }
            if let Some(rect) =
                rect_from_slots(&panel.slots_client, (75, 122), (3800, 85, 6360, 1525), 1.0)
            {
                panel.rect_client = rect;
            }
        }
        widen_panels(&mut panels, (3800, 85, 6360, 1525), 1.0);
        for (i, a) in panels.iter().enumerate() {
            assert!(a.rect_client.0 >= 3800 && a.rect_client.2 <= 6360, "card {i} escapes monitor");
            for (j, b) in panels.iter().enumerate() {
                if i == j {
                    continue;
                }
                let overlap = a.rect_client.0 < b.rect_client.2
                    && b.rect_client.0 < a.rect_client.2
                    && a.rect_client.1 < b.rect_client.3
                    && b.rect_client.1 < a.rect_client.3;
                assert!(!overlap, "cards {i} and {j} overlap");
            }
        }
    }

    #[test]
    fn unclaimed_items_get_a_fallback_card_but_ignored_stay_hidden() {
        // Virtual mode hides the real icon layer; anything the classifier
        // did not claim used to become INVISIBLE. The fallback group must
        // catch unclaimed files while keeping deliberate ignores and shell
        // specials hidden.
        let scan = vec![
            DesktopItem { path: PathBuf::from("C:/d/流浪.txt"), name: "流浪.txt".into(), is_dir: false },
            DesktopItem { path: PathBuf::from("C:/d/临时.tmp"), name: "临时.tmp".into(), is_dir: false },
            DesktopItem { path: PathBuf::from("C:/d/回收站"), name: "回收站".into(), is_dir: true },
        ];
        // cards: 流浪.txt unclaimed (None), others irrelevant.
        let cards = vec![None, Some(1), None];
        let options = OrganizerOptions { ignored: vec!["*.tmp".to_string()], ..opts() };
        let fallback = unclaimed_virtual_items(&scan, &cards, &options.ignored);
        assert_eq!(
            fallback.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
            vec!["流浪"],
            "unclaimed file gets the overflow card, ignored/special stay hidden"
        );
    }

    #[test]
    fn dpi_scale_grows_real_mode_card_rects_too() {
        // rect_from_slots must reserve a SCALED title strip: at 150 % the old
        // unscaled 64-px strip cut into the first icon row.
        let slots = [(1800, 900), (1894, 900), (1800, 1029)];
        let lo = rect_from_slots(&slots, (94, 129), (0, 0, 2560, 1440), 1.0).unwrap();
        let hi = rect_from_slots(&slots, (94, 129), (0, 0, 2560, 1440), 1.5).unwrap();
        assert_eq!(hi.1, 900 - scaled_px(TITLE_H, 1.5) - scaled_px(PANEL_EDGE, 1.5));
        assert!(hi.1 < lo.1, "150 % card top must sit higher (taller header)");
        assert_eq!(hi.0, 1800 - scaled_px(PANEL_PAD_X, 1.5));
    }

    #[test]
    fn item_order_keeps_saved_positions_and_appends_newcomers() {
        let items: Vec<SlotItem> = ["宙斯", "报告", "阿尔法", "设置"]
            .iter()
            .enumerate()
            .map(|(i, name)| SlotItem { index: i as i32, label: name.to_string() })
            .collect();
        // Saved order puts 报告 first; 阿尔法 is new (appended, alphabetical
        // among the unsaved); 设置 fell out of the saved list.
        let saved = vec!["报告".to_string(), "宙斯".to_string(), "设置".to_string()];
        let ordered = order_items_stably(&saved, &items);
        let labels: Vec<&str> = ordered.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["报告", "宙斯", "设置", "阿尔法"]);
        // indices travel with their items (they key the virtual_items map).
        assert_eq!(ordered[0].index, 1);
        assert_eq!(ordered[3].index, 2);
    }

    #[test]
    fn item_order_without_journal_falls_back_to_alphabetical() {
        let items: Vec<SlotItem> = ["b", "A", "c"]
            .iter()
            .enumerate()
            .map(|(i, name)| SlotItem { index: i as i32, label: name.to_string() })
            .collect();
        let ordered = order_items_stably(&[], &items);
        let labels: Vec<&str> = ordered.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["A", "b", "c"], "case-insensitive alphabetical");
    }

    #[test]
    fn item_order_journal_parses_and_skips_malformed_lines() {
        let parsed = parse_item_order("文件夹\t项目\n其他\t报告 v2\nbroken\n\t\n文档\t\n");
        assert_eq!(
            parsed,
            vec![
                ("文件夹".to_string(), "项目".to_string()),
                ("其他".to_string(), "报告 v2".to_string()),
            ]
        );
    }

    #[test]
    fn override_change_sets_replaces_and_clears() {
        let base = vec![("旧".to_string(), "文档".to_string())];
        // Set a new one, replace an existing one, clear one.
        let pairs = apply_override_change(base.clone(), "报告", Some("其他"));
        assert!(pairs.contains(&("报告".to_string(), "其他".to_string())));
        let pairs = apply_override_change(pairs, "报告", Some("文档"));
        assert!(!pairs.contains(&("报告".to_string(), "其他".to_string())));
        assert!(pairs.contains(&("报告".to_string(), "文档".to_string())));
        let pairs = apply_override_change(pairs, "报告", None);
        assert!(!pairs.iter().any(|(l, _)| l == "报告"), "clear removes the entry");
        let pairs = apply_override_change(pairs, "  ", Some("x"));
        assert_eq!(pairs.len(), 1, "blank label is a no-op");
    }

    #[test]
    fn keep_empty_emits_header_only_cards() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("音乐", 0), ("文件夹", 4)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), true);
        assert_eq!(panels.len(), 2, "empty card stays, populated card follows");
        assert_eq!(panels[0].title, "音乐 · 0 项");
        assert!(panels[0].slots_client.is_empty());
        assert!(panels[0].indices.is_empty());
        assert_eq!(panels[0].layout_key, "音乐#0");
        // Header strip + one unused lattice cell, clipped to the monitor.
        assert!(panels[0].rect_client.2 - panels[0].rect_client.0 >= MIN_PANEL_W);
        // The populated card sits BELOW the empty one, no overlap.
        assert!(panels[1].rect_client.1 >= panels[0].rect_client.3);
        assert_eq!(panels[1].title, "文件夹 · 4 项");
    }

    #[test]
    fn keep_empty_false_preserves_real_route_behaviour() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        let g = groups(&[("音乐", 0), ("文件夹", 4)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), false);
        assert_eq!(
            panels.len(),
            1,
            "real-icon route has no icons under an empty box: skip it"
        );
        assert_eq!(panels[0].group_title, "文件夹");
    }

    #[test]
    fn empty_cards_advance_the_layout_cursor() {
        let s = snap((22, 171), (150, 244), (2560, 1440));
        // Two empty cards stack without sharing rows.
        let g = groups(&[("A", 0), ("B", 0), ("C", 2)]);
        let panels = compute_panels(&g, &s, (0, 0, 2560, 1440), &opts(), true);
        assert_eq!(panels.len(), 3);
        for (i, a) in panels.iter().enumerate() {
            for (j, b) in panels.iter().enumerate() {
                if i == j {
                    continue;
                }
                let overlap = a.rect_client.0 < b.rect_client.2
                    && b.rect_client.0 < a.rect_client.2
                    && a.rect_client.1 < b.rect_client.3
                    && b.rect_client.1 < a.rect_client.3;
                assert!(!overlap, "empty card {i} overlaps card {j}");
            }
        }
    }

    #[test]
    fn shrink_offset_walks_back_to_the_nearest_clear_spot() {
        // Horizontal drop onto an occupied card: dominant axis steps first.
        let cleared = shrink_offset_until_clear((3, 0), |c| c.0 > 1);
        assert_eq!(cleared, (1, 0), "stops as soon as the spot is clear");
        // Vertical drop: walks y back only.
        let cleared = shrink_offset_until_clear((0, 5), |c| c.1 >= 2);
        assert_eq!(cleared, (0, 1));
        // Everything occupied → falls back to the base spot (always clear).
        let cleared = shrink_offset_until_clear((4, 4), |_| true);
        assert_eq!(cleared, (0, 0));
        // Already clear → untouched.
        let cleared = shrink_offset_until_clear((2, 3), |_| false);
        assert_eq!(cleared, (2, 3));
    }

    #[test]
    fn card_offset_file_parses_and_skips_malformed_lines() {
        let body = "文档\t2\t-1\n图片\t0\t3\nbroken\n坏行\tx\ty\n\t1\t2\n";
        let parsed = super::parse_offsets(body);
        assert_eq!(parsed.get("文档"), Some(&(2, -1)));
        assert_eq!(parsed.get("图片"), Some(&(0, 3)));
        assert_eq!(parsed.len(), 2, "malformed and empty-title lines are ignored");
    }

    #[test]
    fn card_offsets_outside_the_monitor_are_dropped() {
        // The unsigned-mouse-coordinate bug once saved a 267-row offset; such a
        // value would park the card far outside the screen.
        let body = "文件夹\t1\t267\n文档\t2\t-1\n";
        let parsed = super::parse_offsets(body);
        assert!(!parsed.contains_key("文件夹"), "absurd offset must be dropped");
        assert_eq!(parsed.get("文档"), Some(&(2, -1)));
    }
}
