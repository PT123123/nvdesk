use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum TrayEvent {
    NextWallpaper,
    ReloadSettings,
    OpenSettings,
    OpenWallpaperPicker,
    /// Toggle desktop-icon visibility via the shell (nvdesk 0x7402 bridge).
    ToggleDesktopIcons,
    /// Toggle the nvdesk lyrics widget; the main loop rewrites `lyrics.enabled`
    /// in the config and reloads so the tray label and engine stay in sync.
    ToggleLyrics,
    /// Toggle one of the desktop widgets by name; the main loop rewrites
    /// `<section>.enabled` in the config and reloads so the menu checkmarks,
    /// the services and the engine stay in sync.
    ToggleWidget(DesktopWidget),
    /// Hide one desktop widget from the widget's own right-click menu (the
    /// engine pops that menu, so the request arrives as a window message).
    /// The main loop rewrites `<section>.enabled = false` in the config and
    /// reloads, exactly like `ToggleWidget` — the tray checkmarks, the widget
    /// services and the engine stay in sync, and the widget stays hidden.
    WidgetHideFromDesktop(DesktopWidget),
    /// Toggle the organizer boxes (桌面格子); rewrites `organizer.enabled` in
    /// the config and reloads through the normal settings path.
    ToggleOrganizer,
    /// Lay the desktop icons out into the configured cards again (new files,
    /// manual drags) without touching the config.
    ReorganizeOrganizer,
    /// Snap desktop icons back onto the spacing grid (positions journal-saved).
    TidyIcons,
    /// Put icons back where the last `TidyIcons` found them.
    RestoreIcons,
    /// Open or close the wallpaper-backed keep-awake overlay. The overlay is
    /// a separate process, so this toggles the one that is running.
    ToggleAmbientScreen,
    ApplyWallpaper(PathBuf),
    /// Apply a wallpaper to one display, addressed by its stable device path
    /// rather than an enumeration index: the picker's chip order is the user's
    /// chosen display order, which need not match the backend's.
    ApplyWallpaperToMonitor(PathBuf, String),
    AddFavorite(PathBuf),
    RemoveWallpaper(PathBuf),
    ClearBlocklist,
    /// Stop the display identified by `monitor_key` from following its
    /// collections (its history is kept).
    ForgetMonitorCollections(String),
    /// Drop every remembered switch of the display `monitor_key`.
    ClearMonitorHistory(String),
    /// The display names in the order the user just dragged them into; the
    /// main loop stores and persists it so the chips, the per-monitor apply
    /// and the rotation assignment all follow it.
    ReorderMonitors(Vec<String>),
    /// The wallpaper paths in the order the user just dragged the picker's
    /// cards into; the main loop stores and persists it so the "拖动顺序"
    /// sort survives closing the window.
    ReorderWallpapers(Vec<String>),
    CheckForUpdates,
    Exit,
}

/// The desktop widgets the right-click menu can switch on and off.
///
/// `section` is the HCL block the setting lives in; `label` is what the menu
/// shows. The order of [`DesktopWidget::ALL`] is the menu order and the
/// command-id offset, so both must stay in sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopWidget {
    Clock,
    Lyrics,
    Weather,
    Note,
    Sysmon,
    Calendar,
    Network,
    Disk,
    Uptime,
    Countdown,
    Battery,
    Stocks,
    Proctop,
}

impl DesktopWidget {
    pub const ALL: [DesktopWidget; 13] = [
        DesktopWidget::Clock,
        DesktopWidget::Lyrics,
        DesktopWidget::Weather,
        DesktopWidget::Note,
        DesktopWidget::Sysmon,
        DesktopWidget::Calendar,
        DesktopWidget::Network,
        DesktopWidget::Disk,
        DesktopWidget::Uptime,
        DesktopWidget::Countdown,
        DesktopWidget::Battery,
        DesktopWidget::Stocks,
        DesktopWidget::Proctop,
    ];

    /// The HCL section that holds this widget's settings.
    pub fn section(self) -> &'static str {
        match self {
            DesktopWidget::Clock => "clock",
            DesktopWidget::Lyrics => "lyrics",
            DesktopWidget::Weather => "weather",
            DesktopWidget::Note => "note",
            DesktopWidget::Sysmon => "sysmon",
            DesktopWidget::Calendar => "calendar",
            DesktopWidget::Network => "network",
            DesktopWidget::Disk => "disk",
            DesktopWidget::Uptime => "uptime",
            DesktopWidget::Countdown => "countdown",
            DesktopWidget::Battery => "battery",
            DesktopWidget::Stocks => "stocks",
            DesktopWidget::Proctop => "proctop",
        }
    }

    /// The Chinese label the menu shows.
    /// The engine's widget kind (NvWidgetKind) behind this variant, for the
    /// engine→tray window message. Generic text slot 0 (kind 2) is legacy —
    /// nothing feeds it any more, so it has no config section and no mapping.
    pub fn from_engine_kind(kind: i32) -> Option<DesktopWidget> {
        Some(match kind {
            nvdesk_bridge::abi::NV_WIDGET_CLOCK => DesktopWidget::Clock,
            nvdesk_bridge::abi::NV_WIDGET_LYRICS => DesktopWidget::Lyrics,
            nvdesk_bridge::abi::NV_WIDGET_SYSMON => DesktopWidget::Sysmon,
            nvdesk_bridge::abi::NV_WIDGET_NOTE => DesktopWidget::Note,
            nvdesk_bridge::abi::NV_WIDGET_CALENDAR => DesktopWidget::Calendar,
            nvdesk_bridge::abi::NV_WIDGET_NETWORK => DesktopWidget::Network,
            nvdesk_bridge::abi::NV_WIDGET_DISK => DesktopWidget::Disk,
            nvdesk_bridge::abi::NV_WIDGET_UPTIME => DesktopWidget::Uptime,
            nvdesk_bridge::abi::NV_WIDGET_COUNTDOWN => DesktopWidget::Countdown,
            nvdesk_bridge::abi::NV_WIDGET_BATTERY => DesktopWidget::Battery,
            nvdesk_bridge::abi::NV_WIDGET_STOCKS => DesktopWidget::Stocks,
            nvdesk_bridge::abi::NV_WIDGET_PROCTOP => DesktopWidget::Proctop,
            nvdesk_bridge::abi::NV_WIDGET_WEATHER => DesktopWidget::Weather,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            DesktopWidget::Clock => "时钟",
            DesktopWidget::Lyrics => "歌词",
            DesktopWidget::Weather => "天气",
            DesktopWidget::Note => "便签",
            DesktopWidget::Sysmon => "系统监控",
            DesktopWidget::Calendar => "日历",
            DesktopWidget::Network => "网速",
            DesktopWidget::Disk => "磁盘",
            DesktopWidget::Uptime => "运行时长",
            DesktopWidget::Countdown => "倒计时",
            DesktopWidget::Battery => "电量",
            DesktopWidget::Stocks => "股票行情",
            DesktopWidget::Proctop => "资源热点",
        }
    }
}

#[derive(Debug)]
pub struct SessionStats {
    timer_display: RwLock<String>,
    remote_update_timer_display: RwLock<String>,
    app_update_status: RwLock<String>,
    shader_name: RwLock<String>,
    total_images: AtomicU64,
    images_shown: AtomicU64,
    manual_skips: AtomicU64,
    shader_active: AtomicBool,
    started_at: Instant,
}

impl SessionStats {
    pub fn new(
        timer_display: String,
        remote_update_timer_display: String,
        app_update_status: String,
        shader_name: String,
    ) -> Self {
        Self {
            timer_display: RwLock::new(timer_display),
            remote_update_timer_display: RwLock::new(remote_update_timer_display),
            app_update_status: RwLock::new(app_update_status),
            shader_name: RwLock::new(shader_name),
            total_images: AtomicU64::new(0),
            images_shown: AtomicU64::new(0),
            manual_skips: AtomicU64::new(0),
            shader_active: AtomicBool::new(false),
            started_at: Instant::now(),
        }
    }

    pub fn timer_display(&self) -> String {
        self.timer_display
            .read()
            .expect("timer display lock poisoned")
            .clone()
    }

    pub fn set_timer_display(&self, timer_display: String) {
        *self
            .timer_display
            .write()
            .expect("timer display lock poisoned") = timer_display;
    }

    pub fn remote_update_timer_display(&self) -> String {
        self.remote_update_timer_display
            .read()
            .expect("remote update timer display lock poisoned")
            .clone()
    }

    pub fn set_remote_update_timer_display(&self, remote_update_timer_display: String) {
        *self
            .remote_update_timer_display
            .write()
            .expect("remote update timer display lock poisoned") = remote_update_timer_display;
    }

    pub fn app_update_status(&self) -> String {
        self.app_update_status
            .read()
            .expect("app update status lock poisoned")
            .clone()
    }

    pub fn set_app_update_status(&self, app_update_status: String) {
        *self
            .app_update_status
            .write()
            .expect("app update status lock poisoned") = app_update_status;
    }

    pub fn shader_name(&self) -> String {
        self.shader_name
            .read()
            .expect("shader name lock poisoned")
            .clone()
    }

    pub fn set_shader_name(&self, shader_name: String) {
        *self.shader_name.write().expect("shader name lock poisoned") = shader_name;
    }

    pub fn set_total_images(&self, total_images: u64) {
        self.total_images.store(total_images, Ordering::Relaxed);
    }

    pub fn total_images(&self) -> u64 {
        self.total_images.load(Ordering::Relaxed)
    }

    pub fn inc_images_shown(&self) {
        self.images_shown.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_manual_skips(&self) {
        self.manual_skips.fetch_add(1, Ordering::Relaxed);
    }

    pub fn images_shown(&self) -> u64 {
        self.images_shown.load(Ordering::Relaxed)
    }

    pub fn manual_skips(&self) -> u64 {
        self.manual_skips.load(Ordering::Relaxed)
    }

    pub fn set_shader_active(&self, active: bool) {
        self.shader_active.store(active, Ordering::Relaxed);
    }

    pub fn is_shader_active(&self) -> bool {
        self.shader_active.load(Ordering::Relaxed)
    }

    pub fn running_duration(&self) -> Duration {
        self.started_at.elapsed()
    }
}

/// Used by the Linux/macOS tray menus; on Windows the tray shows its own
/// labels, so this is dead code there.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn format_running_duration(duration: Duration) -> String {
    if duration < Duration::from_secs(60) {
        return "<1m".to_string();
    }

    let total_minutes = duration.as_secs() / 60;
    let total_hours = total_minutes / 60;
    let minutes = total_minutes % 60;

    if total_hours > 72 {
        let days = total_hours / 24;
        let hours = total_hours % 24;
        return format!("{days}d {hours}h {minutes}m");
    }

    if total_hours == 0 {
        return format!("{minutes}m");
    }

    format!("{total_hours}h {minutes}m")
}

pub fn format_config_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    if total_seconds == 0 {
        return "0s".to_string();
    }

    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 {
        parts.push(format!("{seconds}s"));
    }

    parts.join(" ")
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

/// What starting up should do, once the single-instance lock is considered.
pub enum ClaimOutcome {
    /// We own the lock and should keep running.
    Primary(SingleInstanceGuard),
    /// Another instance is running and is newer than us: stand down.
    AlreadyRunning { version: String },
    /// We tried to take over from an older instance but it never released the lock.
    ReplacedTimedOut,
}

#[cfg(windows)]
pub use windows::{
    claim_single_instance, desktop_menu_enabled, load_app_icon, open_settings,
    set_desktop_menu_enabled, take_over_desktop_menu_at, tray_hwnd,
    try_acquire_single_instance, SingleInstanceGuard, TrayController,
};

#[cfg(not(windows))]
pub fn claim_single_instance() -> crate::errors::Result<ClaimOutcome> {
    match try_acquire_single_instance()? {
        Some(guard) => Ok(ClaimOutcome::Primary(guard)),
        None => Ok(ClaimOutcome::AlreadyRunning {
            version: String::new(),
        }),
    }
}

#[cfg(windows)]
pub async fn spawn(
    config_path: std::path::PathBuf,
    event_tx: tokio::sync::mpsc::UnboundedSender<TrayEvent>,
    session_stats: std::sync::Arc<SessionStats>,
) -> crate::errors::Result<TrayController> {
    windows::spawn(config_path, event_tx, session_stats)
}

#[cfg(target_os = "linux")]
pub use linux::{open_settings, spawn, TrayController};

#[cfg(target_os = "macos")]
pub use macos::{
    open_settings, spawn, try_acquire_single_instance, SingleInstanceGuard, TrayController,
};

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub struct TrayController;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
impl TrayController {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub struct SingleInstanceGuard;

#[cfg(not(any(windows, target_os = "macos")))]
use crate::errors::Result;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
use std::path::PathBuf;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
use tokio::sync::mpsc::UnboundedSender;

#[cfg(not(any(windows, target_os = "macos")))]
pub fn try_acquire_single_instance() -> Result<Option<SingleInstanceGuard>> {
    Ok(Some(SingleInstanceGuard))
}

#[cfg(not(windows))]
pub fn request_existing_instance_exit_and_wait() -> crate::errors::Result<bool> {
    Ok(true)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub async fn spawn(
    _config_path: PathBuf,
    _event_tx: UnboundedSender<TrayEvent>,
    _session_stats: std::sync::Arc<SessionStats>,
) -> Result<TrayController> {
    Ok(TrayController::new())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn open_settings(_path: &std::path::Path) -> Result<()> {
    anyhow::bail!("opening settings is unsupported on this desktop")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_running_duration_handles_sub_minute() {
        assert_eq!(format_running_duration(Duration::from_secs(0)), "<1m");
        assert_eq!(format_running_duration(Duration::from_secs(59)), "<1m");
    }

    #[test]
    fn format_running_duration_handles_minutes_and_hours() {
        assert_eq!(format_running_duration(Duration::from_secs(60)), "1m");
        assert_eq!(
            format_running_duration(Duration::from_secs(59 * 60 + 59)),
            "59m"
        );
        assert_eq!(
            format_running_duration(Duration::from_secs(60 * 60)),
            "1h 0m"
        );
        assert_eq!(
            format_running_duration(Duration::from_secs((90 * 60) as u64)),
            "1h 30m"
        );
        assert_eq!(
            format_running_duration(Duration::from_secs((72 * 60 * 60) as u64)),
            "72h 0m"
        );
    }

    #[test]
    fn format_running_duration_handles_days_over_72_hours() {
        assert_eq!(
            format_running_duration(Duration::from_secs((72 * 60 * 60 + 60) as u64)),
            "72h 1m"
        );
        assert_eq!(
            format_running_duration(Duration::from_secs((73 * 60 * 60 + 60) as u64)),
            "3d 1h 1m"
        );
        assert_eq!(
            format_running_duration(Duration::from_secs((93 * 60 * 60 + 49 * 60) as u64)),
            "3d 21h 49m"
        );
    }

    #[test]
    fn session_stats_counters_increment() {
        let stats = SessionStats::new(
            "3h".to_string(),
            "2h".to_string(),
            "Idle".to_string(),
            "".to_string(),
        );
        assert_eq!(stats.images_shown(), 0);
        assert_eq!(stats.manual_skips(), 0);
        assert_eq!(stats.total_images(), 0);
        assert!(!stats.is_shader_active());
        assert_eq!(stats.timer_display(), "3h");
        assert_eq!(stats.remote_update_timer_display(), "2h");
        assert_eq!(stats.app_update_status(), "Idle");
        assert_eq!(stats.shader_name(), "");

        stats.set_total_images(42);
        stats.set_timer_display("15m".to_string());
        stats.set_remote_update_timer_display("45m".to_string());
        stats.set_app_update_status("Checking".to_string());
        stats.set_shader_name("gradient_glossy".to_string());
        stats.set_shader_active(true);
        stats.inc_images_shown();
        stats.inc_images_shown();
        stats.inc_manual_skips();

        assert_eq!(stats.total_images(), 42);
        assert_eq!(stats.timer_display(), "15m");
        assert_eq!(stats.remote_update_timer_display(), "45m");
        assert_eq!(stats.app_update_status(), "Checking");
        assert_eq!(stats.shader_name(), "gradient_glossy");
        assert!(stats.is_shader_active());
        assert_eq!(stats.images_shown(), 2);
        assert_eq!(stats.manual_skips(), 1);
    }

    #[test]
    fn format_config_duration_formats_expected_shapes() {
        assert_eq!(format_config_duration(Duration::from_secs(40)), "40s");
        assert_eq!(format_config_duration(Duration::from_secs(12 * 60)), "12m");
        assert_eq!(
            format_config_duration(Duration::from_secs(3 * 60 * 60)),
            "3h"
        );
        assert_eq!(
            format_config_duration(Duration::from_secs(90 * 60)),
            "1h 30m"
        );
        assert_eq!(
            format_config_duration(Duration::from_secs(24 * 60 * 60 + 61)),
            "1d 1m 1s"
        );
    }

    /// The engine's widget-menu hide message carries an NvWidgetKind; every
    /// kind with a config section must map to its DesktopWidget, and the
    /// legacy generic text slot (kind 2, no section) must stay unmapped so
    /// the tray ignores it.
    #[test]
    fn desktop_widget_maps_engine_kinds() {
        use nvdesk_bridge::abi;
        assert_eq!(
            DesktopWidget::from_engine_kind(abi::NV_WIDGET_CLOCK),
            Some(DesktopWidget::Clock)
        );
        assert_eq!(
            DesktopWidget::from_engine_kind(abi::NV_WIDGET_LYRICS),
            Some(DesktopWidget::Lyrics)
        );
        assert_eq!(
            DesktopWidget::from_engine_kind(abi::NV_WIDGET_WEATHER),
            Some(DesktopWidget::Weather)
        );
        assert_eq!(
            DesktopWidget::from_engine_kind(abi::NV_WIDGET_PROCTOP),
            Some(DesktopWidget::Proctop)
        );
        assert_eq!(
            DesktopWidget::from_engine_kind(abi::NV_WIDGET_STOCKS),
            Some(DesktopWidget::Stocks)
        );
        // Legacy generic text slot: nothing feeds it, no config section.
        assert_eq!(DesktopWidget::from_engine_kind(abi::NV_WIDGET_TEXT), None);
        // Out-of-range kinds must never panic the tray window proc.
        assert_eq!(DesktopWidget::from_engine_kind(-1), None);
        assert_eq!(DesktopWidget::from_engine_kind(9999), None);
        // Every mapped widget's section matches the one the tray menu writes.
        for kind in [
            abi::NV_WIDGET_CLOCK,
            abi::NV_WIDGET_LYRICS,
            abi::NV_WIDGET_SYSMON,
            abi::NV_WIDGET_NOTE,
            abi::NV_WIDGET_CALENDAR,
            abi::NV_WIDGET_NETWORK,
            abi::NV_WIDGET_DISK,
            abi::NV_WIDGET_UPTIME,
            abi::NV_WIDGET_COUNTDOWN,
            abi::NV_WIDGET_BATTERY,
            abi::NV_WIDGET_STOCKS,
            abi::NV_WIDGET_PROCTOP,
            abi::NV_WIDGET_WEATHER,
        ] {
            let widget = DesktopWidget::from_engine_kind(kind)
                .unwrap_or_else(|| panic!("kind {kind} must map to a DesktopWidget"));
            assert!(!widget.section().is_empty());
        }
    }
}
