//! Slint-based settings window (Windows only).
//!
//! The tray "Settings" item previously handed the `.hcl` config file to the
//! shell (`ShellExecuteW`), which on machines without an `.hcl` association
//! opens the "how do you want to open this file?" dialog. This module replaces
//! that flow on Windows with a real settings window: values are loaded from
//! the HCL config, edited visually, and written back as HCL while preserving
//! any unknown/extra keys.

use nvdesk_core::config::{
    NvdeskConfig, DesktopGroupKind, OutputFormat, RendererMode, ShaderColorSpace,
    ShaderDesktopScope, SourceConfig, TrayDoubleClickAction,
};
use nvdesk_core::errors::Result;
use nvdesk_core::tray::TrayEvent;
use anyhow::Context;
use slint::ComponentHandle;
use slint::Model;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

slint::include_modules!();

static MAIN_WINDOW_OPEN: AtomicBool = AtomicBool::new(false);

/// Slint/winit binds the platform to the first thread that creates a window,
/// so every test that constructs a Slint window must run on one shared worker
/// thread. Panics are forwarded back to the calling test thread.
#[cfg(test)]
pub(crate) fn run_slint_test(test: impl FnOnce() + Send + 'static) {
    use std::panic::AssertUnwindSafe;
    use std::sync::mpsc;
    use std::sync::OnceLock;

    type Job = Box<dyn FnOnce() + Send>;
    static QUEUE: OnceLock<mpsc::Sender<Job>> = OnceLock::new();

    let tx = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        tx
    });

    let (done_tx, done_rx) = mpsc::channel();
    tx.send(Box::new(move || {
        let result = std::panic::catch_unwind(AssertUnwindSafe(test));
        let _ = done_tx.send(result);
    }))
    .expect("slint test worker thread has exited");

    match done_rx.recv().expect("slint test worker thread has exited") {
        Ok(()) => {}
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Everything the merged window needs from the running app. The settings form
/// is driven from the on-disk HCL config, while the picker tab is wired from a
/// `PickerContext` handed over by `crate::wallpaper_picker`.
pub struct MainContext {
    pub config_path: PathBuf,
    pub reload_tx: UnboundedSender<TrayEvent>,
    /// 0 = 壁纸 (picker), 1 = RSS, 2 = 设置, 3 = 视频/组件. Shown on open,
    /// unless `focus_widget` points at the widget page.
    pub default_tab: i32,
    /// Engine widget ini key (clock / calendar / note / ...) whose card the
    /// window should reveal on open — set when the engine opens the UI from a
    /// widget double-click / right-click menu. `None` = plain open.
    pub focus_widget: Option<String>,
    /// Present when the picker tab has live content; `None` leaves that tab
    /// unwired, so the settings form and the RSS tab still work on their own.
    pub picker: Option<crate::wallpaper_picker::PickerContext>,
}

/// One long-lived UI thread. The first `NvdeskWindow::new()` on a fresh thread
/// costs ~250ms here because the render backend comes up with it, while a
/// second window on the same thread costs ~23ms — so opening the window on a
/// newly spawned thread per request paid that 250ms every single time. A
/// persistent thread keeps later opens fast, which is what
/// `event_loop_can_be_rerun_on_the_same_thread` asserts Slint allows.
static UI_QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<MainContext>> =
    std::sync::OnceLock::new();

fn ui_queue() -> &'static std::sync::mpsc::Sender<MainContext> {
    UI_QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<MainContext>();
        thread::Builder::new()
            .name("nvdesk-ui".to_string())
            .spawn(move || {
                while let Ok(context) = rx.recv() {
                    if let Err(error) = run_main_window(context) {
                        warn!(error = %error, "main window failed");
                    }
                    MAIN_WINDOW_OPEN.store(false, Ordering::SeqCst);
                }
            })
            .expect("failed to start the nvdesk UI thread");
        tx
    })
}

pub fn open_main_window(context: MainContext) {
    if MAIN_WINDOW_OPEN.swap(true, Ordering::SeqCst) {
        info!("main window is already open; ignoring duplicate request");
        return;
    }
    if let Err(error) = ui_queue().send(context) {
        MAIN_WINDOW_OPEN.store(false, Ordering::SeqCst);
        warn!(error = %error, "the nvdesk UI thread is gone; cannot open the main window");
    }
}

/// Whether a main window is currently shown. The worker process polls this to
/// learn when the user closed the window, which is its signal to exit.
pub fn main_window_open() -> bool {
    MAIN_WINDOW_OPEN.load(Ordering::SeqCst)
}

fn run_main_window(context: MainContext) -> Result<()> {
    let MainContext {
        config_path,
        reload_tx,
        default_tab,
        focus_widget,
        picker,
    } = context;

    let opened = std::time::Instant::now();

    let ui = NvdeskWindow::new().context("failed to create main window")?;
    apply_window_icon(&ui);
    let window_built = opened.elapsed();
    // A widget-triggered open lands on the widget page (tab 3) regardless of
    // the configured default; a plain open keeps the stored default.
    ui.set_current_tab(if focus_widget.is_some() { 3 } else { default_tab });
    ui.set_app_version(nvdesk_core::version::get_version().version_number().into());

    let config_text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read config file {}", config_path.display()))?;
    let parsed = nvdesk_core::config::parse_from_str_with_warnings(&config_text, &config_path);
    match parsed {
        Ok(loaded) => {
            if let Err(error) = fill_ui_from_config(&ui, &loaded.config, &config_path) {
                warn!(error = %error, "failed to fill the source list");
            }
            if let Err(error) = crate::rss_browser::refresh_rss_feeds(&ui, &config_path) {
                warn!(error = %error, "failed to fill the RSS feed list");
            }
        }
        Err(error) => {
            warn!(error = %error, "config parse failed; settings tab shows defaults");
            ui.set_status_text("配置解析失败，显示默认值。".into());
        }
    }

    let config_filled = opened.elapsed();

    // Desktop-card editor: rows are edited in this draft and written back by
    // 保存, which also makes the daemon re-apply the organizer.
    let group_drafts = Rc::new(RefCell::new(current_desktop_group_rows(&ui)));

    let save_path = config_path.clone();
    let save_reload_tx = reload_tx.clone();
    let clear_reload_tx = reload_tx.clone();
    let save_groups = group_drafts.clone();
    let weak = ui.as_weak();
    ui.on_save(move || {
        if let Some(ui) = weak.upgrade() {
            match save_config_from_ui(&ui, &save_path, &save_groups.borrow()) {
                Ok(()) => {
                    let _ = save_reload_tx.send(TrayEvent::ReloadSettings);
                    // The saved form can add or drop the wallhaven source, which
                    // both lists mirror, so re-read them from the new file.
                    let _ = fill_source_rows(&ui, &save_path);
                    let _ = crate::rss_browser::refresh_rss_feeds(&ui, &save_path);
                    refresh_desktop_group_rows(&ui, &save_groups);
                    ui.set_status_text("已保存并重载配置。".into());
                }
                Err(error) => {
                    warn!(error = %error, "failed to save settings");
                    ui.set_status_text(format!("保存失败: {error:#}").into());
                }
            }
        }
    });

    let reload_path = config_path.clone();
    let reload_groups = group_drafts.clone();
    let weak = ui.as_weak();
    ui.on_reload_settings(move || {
        if let Some(ui) = weak.upgrade() {
            match reload_ui_from_disk(&ui, &reload_path) {
                Ok(()) => {
                    *reload_groups.borrow_mut() = current_desktop_group_rows(&ui);
                    ui.set_status_text("已重新载入配置。".into());
                }
                Err(error) => {
                    warn!(error = %error, "failed to reload settings into window");
                    ui.set_status_text(format!("重载失败: {error:#}").into());
                }
            }
        }
    });

    let weak = ui.as_weak();
    ui.on_shader_preset_selected(move |index| {
        if let Some(ui) = weak.upgrade() {
            let ids = ui.get_shader_preset_ids();
            if let Some(id) = ids.row_data(index.max(0) as usize) {
                ui.set_shader_name(id);
            }
        }
    });

    // --- desktop-card editor (add / remove / reorder / rename) ---------------
    let weak = ui.as_weak();
    let drafts = group_drafts.clone();
    ui.on_group_add(move || {
        if let Some(ui) = weak.upgrade() {
            drafts.borrow_mut().push(DesktopGroupRow {
                title: "新分组".into(),
                kind: 1,
                extensions: "".into(),
                color: 0,
                include: "".into(),
                enabled: true,
            });
            refresh_desktop_group_rows(&ui, &drafts);
        }
    });

    let weak = ui.as_weak();
    let drafts = group_drafts.clone();
    ui.on_group_remove(move |index| {
        if let Some(ui) = weak.upgrade() {
            {
                let mut rows = drafts.borrow_mut();
                let index = index as usize;
                if index < rows.len() {
                    rows.remove(index);
                }
            }
            refresh_desktop_group_rows(&ui, &drafts);
        }
    });

    let weak = ui.as_weak();
    let drafts = group_drafts.clone();
    ui.on_group_move(move |index, delta| {
        if let Some(ui) = weak.upgrade() {
            {
                let mut rows = drafts.borrow_mut();
                let from = index as usize;
                let to = index + delta;
                if from < rows.len() && to >= 0 && (to as usize) < rows.len() {
                    rows.swap(from, to as usize);
                }
            }
            refresh_desktop_group_rows(&ui, &drafts);
        }
    });

    // Text edits stay in the draft: re-publishing the model on every
    // keystroke would reset the focused field. 保存 publishes the draft.
    let drafts = group_drafts.clone();
    ui.on_group_title_changed(move |index, text| {
        let mut rows = drafts.borrow_mut();
        if let Some(row) = rows.get_mut(index as usize) {
            row.title = text;
        }
    });

    let drafts = group_drafts.clone();
    ui.on_group_exts_changed(move |index, text| {
        let mut rows = drafts.borrow_mut();
        if let Some(row) = rows.get_mut(index as usize) {
            row.extensions = text;
        }
    });

    let weak = ui.as_weak();
    let drafts = group_drafts.clone();
    ui.on_group_kind_changed(move |index, kind| {
        if let Some(ui) = weak.upgrade() {
            {
                let mut rows = drafts.borrow_mut();
                if let Some(row) = rows.get_mut(index as usize) {
                    row.kind = kind;
                }
            }
            refresh_desktop_group_rows(&ui, &drafts);
        }
    });

    let weak = ui.as_weak();
    let drafts = group_drafts.clone();
    ui.on_group_enabled_changed(move |index, enabled| {
        if let Some(ui) = weak.upgrade() {
            {
                let mut rows = drafts.borrow_mut();
                if let Some(row) = rows.get_mut(index as usize) {
                    row.enabled = enabled;
                }
            }
            refresh_desktop_group_rows(&ui, &drafts);
        }
    });

    let weak = ui.as_weak();
    let drafts = group_drafts.clone();
    ui.on_group_color_changed(move |index, color| {
        if let Some(ui) = weak.upgrade() {
            {
                let mut rows = drafts.borrow_mut();
                if let Some(row) = rows.get_mut(index as usize) {
                    row.color = color;
                }
            }
            refresh_desktop_group_rows(&ui, &drafts);
        }
    });

    let drafts = group_drafts.clone();
    ui.on_group_include_changed(move |index, text| {
        let mut rows = drafts.borrow_mut();
        if let Some(row) = rows.get_mut(index as usize) {
            row.include = text;
        }
    });

    let weak = ui.as_weak();
    ui.on_clear_drag_overrides(move || {
        if let Some(ui) = weak.upgrade() {
            match clear_drag_overrides() {
                Ok(()) => {
                    let _ = clear_reload_tx.send(TrayEvent::ReloadSettings);
                    ui.set_status_text("已清除拖拽归类，桌面将按当前规则重新分组。".into());
                }
                Err(error) => {
                    warn!(error = %error, "failed to clear drag overrides");
                    ui.set_status_text(format!("清除拖拽归类失败: {error}").into());
                }
            }
        }
    });

    let open_path = config_path.clone();
    let weak = ui.as_weak();
    ui.on_open_config_file(move || {
        if let Some(ui) = weak.upgrade() {
            if let Err(error) = nvdesk_core::tray::open_settings(&open_path) {
                warn!(error = %error, "failed to open config file externally");
                ui.set_status_text(format!("打开配置文件失败: {error:#}").into());
            }
        }
    });

    // Right-click actions on the settings tab's source list. These write the
    // config file straight away: a source row is cheap to re-add, so there is no
    // "apply" step to wait for.
    let source_path = config_path.clone();
    let source_reload_tx = reload_tx.clone();
    let weak = ui.as_weak();
    ui.on_source_remove(move |index| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        match remove_source_at(&source_path, index as usize) {
            Ok(true) => {
                let _ = source_reload_tx.send(TrayEvent::ReloadSettings);
                match fill_source_rows(&ui, &source_path) {
                    Ok(()) => ui.set_status_text("已删除该来源并重载配置。".into()),
                    Err(error) => {
                        warn!(error = %error, "source removed but the list refresh failed");
                        ui.set_status_text(format!("已删除，但刷新列表失败: {error:#}").into());
                    }
                }
            }
            Ok(false) => ui.set_status_text("没找到这个来源，可能已被别处改动。".into()),
            Err(error) => {
                warn!(error = %error, "failed to remove a source");
                ui.set_status_text(format!("删除失败: {error:#}").into());
            }
        }
    });

    let open_source_path = config_path.clone();
    let weak = ui.as_weak();
    ui.on_source_open(move |index| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let target = match source_target_at(&open_source_path, index as usize) {
            Ok(target) => target,
            Err(error) => {
                warn!(error = %error, "failed to read the source row");
                ui.set_status_text(format!("读取来源失败: {error:#}").into());
                return;
            }
        };
        let outcome = match target {
            SourceTarget::LocalPath(path) => {
                crate::wallpaper_picker::reveal_in_file_manager(&path)
            }
            SourceTarget::Web(url) => crate::wallpaper_picker::open_link(&url),
            SourceTarget::Unknown => Err(anyhow::anyhow!("这一行没有可打开的地址")),
        };
        if let Err(error) = outcome {
            warn!(error = %error, "failed to open the source address");
            ui.set_status_text(format!("打开失败: {error:#}").into());
        }
    });

    crate::rss_browser::wire_rss_tab(
        &ui,
        crate::rss_browser::RssContext {
            config_path: config_path.clone(),
            reload_tx: reload_tx.clone(),
        },
    );

    // The picker binds its own close handler, but when it is absent (settings
    // only) the tab-bar 关闭 button still needs to tear the window down. Note
    // that `hide()` alone never returns from `run()`; quitting the event loop is
    // what lets this thread finish and clears MAIN_WINDOW_OPEN so the window can
    // be reopened later.
    if let Some(picker_context) = picker {
        crate::wallpaper_picker::wire_picker(&ui, picker_context);
    } else {
        let weak = ui.as_weak();
        ui.on_close_window(move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    // Kept so a reported "the window takes ages to open" can be attributed to a
    // stage instead of guessed at. Only lands in a file with `--debug`.
    info!(
        window_build_ms = window_built.as_millis() as u64,
        config_ms = (config_filled - window_built).as_millis() as u64,
        wiring_ms = (opened.elapsed() - config_filled).as_millis() as u64,
        "main window prepared, entering event loop"
    );

    ui.run().context("main window event loop failed")?;
    Ok(())
}

/// Give the Slint window the application icon (title bar, taskbar, Task
/// Manager). Slint has no icon API, so reach for the Win32 window handle and
/// set it directly; loading the icon needs the resource section of this same
/// binary, which is why this lives next to the window creation.
#[cfg(windows)]
fn apply_window_icon(ui: &NvdeskWindow) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageW, HICON, ICON_BIG, ICON_SMALL, WM_SETICON,
    };

    let handle = ui.window().window_handle();
    let Ok(raw) = handle.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = raw.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let icon: HICON = nvdesk_core::tray::load_app_icon();
    if icon.is_null() {
        return;
    }
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, icon as LPARAM);
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, icon as LPARAM);
    }
}

#[cfg(not(windows))]
fn apply_window_icon(_ui: &NvdeskWindow) {}

fn reload_ui_from_disk(ui: &NvdeskWindow, config_path: &Path) -> Result<()> {
    let config_text = std::fs::read_to_string(config_path)
        .with_context(|| format!("failed to read config file {}", config_path.display()))?;
    let loaded = nvdesk_core::config::parse_from_str_with_warnings(&config_text, config_path)?;
    fill_ui_from_config(ui, &loaded.config, config_path)?;
    crate::rss_browser::refresh_rss_feeds(ui, config_path)
}

/// Accent presets offered by the card editor; index 0 = glass white.
const GROUP_COLORS: [Option<&str>; 7] = [
    None,
    Some("#7FB4FF"),
    Some("#8FE3B0"),
    Some("#FFC27F"),
    Some("#C9A7FF"),
    Some("#FF9EC4"),
    Some("#C9CED6"),
];

fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let channel = |start: usize| u8::from_str_radix(&hex[start..start + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

fn group_color_index(rgb: Option<[u8; 3]>) -> i32 {
    let Some(rgb) = rgb else { return 0 };
    GROUP_COLORS
        .iter()
        .position(|hex| hex.and_then(parse_hex_rgb) == Some(rgb))
        .unwrap_or(0) as i32
}

fn group_color_hex(index: i32) -> Option<&'static str> {
    GROUP_COLORS.get(index.max(0) as usize).copied().flatten()
}

/// `organizer.groups` → editable rows for the desktop-card list.
fn desktop_group_rows(groups: &[nvdesk_core::config::DesktopGroupConfig]) -> Vec<DesktopGroupRow> {
    groups
        .iter()
        .map(|group| DesktopGroupRow {
            title: group.title.clone().into(),
            kind: match group.kind {
                DesktopGroupKind::Dirs => 0,
                DesktopGroupKind::Ext => 1,
                DesktopGroupKind::Other => 2,
            },
            extensions: group.extensions.join(", ").into(),
            color: group_color_index(group.color),
            include: group.include.join(", ").into(),
            enabled: group.enabled,
        })
        .collect()
}

/// Replace the whole row model: Slint rows are value types, so mutating one
/// means publishing a new list.
fn set_desktop_group_rows(ui: &NvdeskWindow, rows: &[DesktopGroupRow]) {
    ui.set_desktop_groups(slint::ModelRc::from(Rc::new(slint::VecModel::from(
        rows.to_vec(),
    ))));
}

fn current_desktop_group_rows(ui: &NvdeskWindow) -> Vec<DesktopGroupRow> {
    ui.get_desktop_groups().iter().collect()
}

/// Drop the daemon's drag-made card assignments. The file is shared between
/// the two processes, so the settings window can clear it directly; the
/// following reload makes the daemon re-arrange by the normal rules.
fn clear_drag_overrides() -> std::io::Result<()> {
    let base = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    match std::fs::remove_file(base.join("nvdesk").join("group-overrides.txt")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Re-publish the draft so toggles/reorders/additions show up immediately.
fn refresh_desktop_group_rows(ui: &NvdeskWindow, drafts: &RefCell<Vec<DesktopGroupRow>>) {
    set_desktop_group_rows(ui, &drafts.borrow());
}

fn fill_ui_from_config(ui: &NvdeskWindow, config: &NvdeskConfig, config_path: &Path) -> Result<()> {
    // Real display list first: every monitor picker reads from it, and the
    // labels carry resolution + orientation so "显示器 3" is unambiguous.
    let displays = nvdesk_core::displays::displays();
    ui.set_monitor_labels(slint::ModelRc::from(Rc::new(slint::VecModel::from(
        nvdesk_core::displays::monitor_labels()
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>(),
    ))));
    // The organizer's index 0 means "primary display", not "whole desktop".
    let mut organizer_labels = vec![slint::SharedString::from("主显示器")];
    organizer_labels.extend(
        displays
            .iter()
            .map(|d| slint::SharedString::from(d.label())),
    );
    ui.set_organizer_monitor_labels(slint::ModelRc::from(Rc::new(slint::VecModel::from(
        organizer_labels,
    ))));
    ui.set_preferred_monitor(nvdesk_core::displays::preferred_monitor() as i32);

    ui.set_renderer_index(match config.renderer {
        RendererMode::Image => 0,
        RendererMode::Shader => 1,
        RendererMode::Video => 2,
    });

    let presets = nvdesk_core::renderer::render_presets();
    let current_shader = config.shader.as_ref().map(|shader| shader.name.as_str());
    let mut preset_labels: Vec<slint::SharedString> =
        Vec::with_capacity(presets.len() + 1);
    let mut preset_ids: Vec<slint::SharedString> = Vec::with_capacity(presets.len() + 1);
    let mut preset_index = 0i32;
    if let Some(current) = current_shader {
        if !current.is_empty() && !presets.iter().any(|(id, _)| *id == current) {
            preset_labels.push(format!("{current}（自定义）").into());
            preset_ids.push(current.to_string().into());
        }
    }
    for (id, title) in &presets {
        if current_shader == Some(*id) {
            preset_index = preset_labels.len() as i32;
        }
        preset_labels.push(format!("{title}（{id}）").into());
        preset_ids.push((*id).to_string().into());
    }
    ui.set_shader_preset_labels(slint::ModelRc::from(Rc::new(
        slint::VecModel::from(preset_labels),
    )));
    ui.set_shader_preset_ids(slint::ModelRc::from(Rc::new(slint::VecModel::from(
        preset_ids,
    ))));
    ui.set_shader_preset_index(preset_index);

    ui.set_video_path(config.video.path.to_string_lossy().into_owned().into());
    ui.set_video_muted(config.video.muted);
    ui.set_video_volume(config.video.volume as i32);
    load_video_sources(ui, &config.video.sources);
    ui.set_video_rotate_min(config.video.rotate_min as i32);
    ui.set_lyrics_enabled(config.lyrics.enabled);
    ui.set_lyrics_offset_ms(config.lyrics.offset_ms as i32);
    ui.set_lyrics_align_index(align_index(config.lyrics.align));
    ui.set_lyrics_font_scale(config.lyrics.font_scale as i32);
    ui.set_lyrics_monitor(config.lyrics.monitor as i32);
    ui.set_clock_enabled(config.clock.enabled);
    ui.set_clock_align_index(align_index(config.clock.align));
    ui.set_clock_font_scale(config.clock.font_scale as i32);
    ui.set_clock_monitor(config.clock.monitor as i32);
    ui.set_weather_enabled(config.weather.enabled);
    ui.set_weather_location(config.weather.location.clone().into());
    ui.set_weather_align_index(align_index(config.weather.align));
    ui.set_weather_refresh_min(config.weather.refresh_min as i32);
    ui.set_weather_font_scale(config.weather.font_scale as i32);
    ui.set_weather_monitor(config.weather.monitor as i32);
    ui.set_organizer_enabled(config.organizer.enabled);
    ui.set_organizer_virtual(config.organizer.virtual_icons);
    ui.set_organizer_monitor(config.organizer.monitor as i32);
    ui.set_organizer_opacity(config.organizer.opacity as i32);
    ui.set_organizer_ignore(config.organizer.ignore.join(", ").into());
    set_desktop_group_rows(ui, &desktop_group_rows(&config.organizer.groups));
    ui.set_desktop_groups_loaded(true);
    ui.set_note_enabled(config.note.enabled);
    ui.set_note_text(config.note.text.clone().into());
    ui.set_note_align_index(align_index(config.note.align));
    ui.set_note_font_scale(config.note.font_scale as i32);
    ui.set_note_monitor(config.note.monitor as i32);
    ui.set_sysmon_enabled(config.sysmon.enabled);
    ui.set_sysmon_refresh_sec(config.sysmon.refresh_sec as i32);
    ui.set_sysmon_align_index(align_index(config.sysmon.align));
    ui.set_sysmon_monitor(config.sysmon.monitor as i32);
    ui.set_sysmon_font_scale(config.sysmon.font_scale as i32);
    // Six additional local-data widgets.
    ui.set_calendar_enabled(config.calendar.enabled);
    ui.set_calendar_align_index(align_index(config.calendar.align));
    ui.set_calendar_font_scale(config.calendar.font_scale as i32);
    ui.set_calendar_monitor(config.calendar.monitor as i32);
    ui.set_calendar_refresh_sec(config.calendar.refresh_sec as i32);
    ui.set_calendar_value(config.calendar.value.clone().into());
    ui.set_network_enabled(config.network.enabled);
    ui.set_network_align_index(align_index(config.network.align));
    ui.set_network_font_scale(config.network.font_scale as i32);
    ui.set_network_monitor(config.network.monitor as i32);
    ui.set_network_refresh_sec(config.network.refresh_sec as i32);
    ui.set_network_value(config.network.value.clone().into());
    ui.set_disk_enabled(config.disk.enabled);
    ui.set_disk_align_index(align_index(config.disk.align));
    ui.set_disk_font_scale(config.disk.font_scale as i32);
    ui.set_disk_monitor(config.disk.monitor as i32);
    ui.set_disk_refresh_sec(config.disk.refresh_sec as i32);
    ui.set_disk_value(config.disk.value.clone().into());
    ui.set_uptime_enabled(config.uptime.enabled);
    ui.set_uptime_align_index(align_index(config.uptime.align));
    ui.set_uptime_font_scale(config.uptime.font_scale as i32);
    ui.set_uptime_monitor(config.uptime.monitor as i32);
    ui.set_uptime_refresh_sec(config.uptime.refresh_sec as i32);
    ui.set_uptime_value(config.uptime.value.clone().into());
    ui.set_countdown_enabled(config.countdown.enabled);
    ui.set_countdown_align_index(align_index(config.countdown.align));
    ui.set_countdown_font_scale(config.countdown.font_scale as i32);
    ui.set_countdown_monitor(config.countdown.monitor as i32);
    ui.set_countdown_refresh_sec(config.countdown.refresh_sec as i32);
    ui.set_countdown_value(config.countdown.value.clone().into());
    ui.set_battery_enabled(config.battery.enabled);
    ui.set_battery_align_index(align_index(config.battery.align));
    ui.set_battery_font_scale(config.battery.font_scale as i32);
    ui.set_battery_monitor(config.battery.monitor as i32);
    ui.set_battery_refresh_sec(config.battery.refresh_sec as i32);
    ui.set_battery_value(config.battery.value.clone().into());
    ui.set_stocks_enabled(config.stocks.enabled);
    ui.set_stocks_align_index(align_index(config.stocks.align));
    ui.set_stocks_font_scale(config.stocks.font_scale as i32);
    ui.set_stocks_monitor(config.stocks.monitor as i32);
    ui.set_stocks_refresh_sec(config.stocks.refresh_sec as i32);
    ui.set_stocks_value(config.stocks.value.clone().into());
    ui.set_proctop_enabled(config.proctop.enabled);
    ui.set_proctop_align_index(align_index(config.proctop.align));
    ui.set_proctop_font_scale(config.proctop.font_scale as i32);
    ui.set_proctop_monitor(config.proctop.monitor as i32);
    ui.set_proctop_refresh_sec(config.proctop.refresh_sec as i32);
    ui.set_proctop_value(config.proctop.value.clone().into());
    ui.set_image_timer_secs(secs_to_i32(config.image.timer));
    ui.set_remote_update_secs(secs_to_i32(config.image.remote_update_timer));
    ui.set_format_index(match config.image.format {
        OutputFormat::Png => 0,
        OutputFormat::Jpg => 1,
    });
    ui.set_jpeg_quality(config.image.jpeg_quality as i32);
    ui.set_updater_enabled(config.updater.enabled);
    ui.set_updater_interval_secs(secs_to_i32(config.updater.check_interval));
    ui.set_feed_url(config.updater.feed_url.clone().into());
    if let Some(shader) = &config.shader {
        ui.set_shader_name(shader.name.clone().into());
        ui.set_shader_fps(shader.target_fps as i32);
        ui.set_shader_resolution(shader.resolution as i32);
        ui.set_shader_mouse_enabled(shader.mouse_enabled);
        ui.set_shader_scope_index(match shader.desktop_scope {
            ShaderDesktopScope::Virtual => 0,
            ShaderDesktopScope::Primary => 1,
        });
        ui.set_shader_color_space_index(match shader.color_space {
            ShaderColorSpace::Unorm => 0,
            ShaderColorSpace::Srgb => 1,
        });
    }
    ui.set_log_level_index(match config.log_level.as_str() {
        "error" => 0,
        "warn" => 1,
        "info" => 2,
        "debug" => 3,
        "trace" => 4,
        _ => 2,
    });
    ui.set_cache_dir(config.cache_dir.to_string_lossy().into_owned().into());
    ui.set_state_file(config.state_file.to_string_lossy().into_owned().into());
    ui.set_proxy_url(config.proxy.clone().unwrap_or_default().into());
    ui.set_tray_double_click_index(tray_double_click_index(config.tray_double_click));
    fill_wallhaven_from_config(ui, config);
    // The source list is read from the raw file rather than the parsed config,
    // so what the rows show matches `image.sources` entry for entry.
    fill_source_rows(ui, config_path)
}

fn parse_list(value: &Option<String>) -> Vec<String> {
    value
        .iter()
        .flat_map(|v| v.split(','))
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

fn fill_wallhaven_from_config(ui: &NvdeskWindow, config: &NvdeskConfig) {
    let found = config.image.sources.iter().find_map(|source| match source {
        SourceConfig::Wallhaven { .. } => Some(source.clone()),
        _ => None,
    });

    let (
        query,
        categories,
        purity,
        sorting,
        top_range,
        atleast,
        ratios,
        formats,
        colors,
        order,
        max_items,
        api_key,
    ) = match found {
        Some(SourceConfig::Wallhaven {
            query,
            categories,
            purity,
            sorting,
            top_range,
            atleast,
            ratios,
            formats,
            colors,
            order,
            max_items,
            api_key,
        }) => (
            query,
            categories,
            purity,
            sorting,
            top_range,
            atleast,
            ratios,
            formats,
            colors,
            order,
            max_items,
            api_key,
        ),
        _ => {
            ui.set_wallhaven_enabled(false);
            ui.set_wallhaven_query("".into());
            ui.set_wallhaven_cat_general(true);
            ui.set_wallhaven_cat_people(true);
            ui.set_wallhaven_cat_anime(true);
            ui.set_wallhaven_purity_sfw(true);
            ui.set_wallhaven_purity_sketchy(false);
            ui.set_wallhaven_purity_nsfw(false);
            ui.set_wallhaven_sorting_index(0);
            ui.set_wallhaven_top_range_index(3);
            ui.set_wallhaven_atleast_index(0);
            ui.set_wallhaven_ratios("".into());
            ui.set_wallhaven_formats("".into());
            ui.set_wallhaven_colors("".into());
            ui.set_wallhaven_order_ascending(false);
            ui.set_wallhaven_max_items(24);
            ui.set_wallhaven_api_key("".into());
            return;
        }
    };

    ui.set_wallhaven_enabled(true);
    ui.set_wallhaven_query(query.unwrap_or_default().into());
    let cats = parse_list(&categories);
    ui.set_wallhaven_cat_general(cats.contains(&"general".to_string()));
    ui.set_wallhaven_cat_people(cats.contains(&"people".to_string()));
    ui.set_wallhaven_cat_anime(cats.contains(&"anime".to_string()));
    let purity_values = parse_list(&purity);
    ui.set_wallhaven_purity_sfw(purity_values.contains(&"sfw".to_string()));
    ui.set_wallhaven_purity_sketchy(purity_values.contains(&"sketchy".to_string()));
    ui.set_wallhaven_purity_nsfw(purity_values.contains(&"nsfw".to_string()));
    ui.set_wallhaven_sorting_index(match sorting.as_deref() {
        Some("relevance") => 1,
        Some("random") => 2,
        Some("views") => 3,
        Some("favorites") => 4,
        Some("toplist") => 5,
        _ => 0,
    });
    ui.set_wallhaven_top_range_index(match top_range.as_deref() {
        Some("1d") => 0,
        Some("3d") => 1,
        Some("1w") => 2,
        Some("3M") => 4,
        Some("6M") => 5,
        Some("1y") => 6,
        _ => 3,
    });
    ui.set_wallhaven_atleast_index(match atleast.as_deref() {
        Some("1920x1080") => 1,
        Some("2560x1440") => 2,
        Some("3840x2160") => 3,
        _ => 0,
    });
    ui.set_wallhaven_max_items(max_items.min(1000) as i32);
    ui.set_wallhaven_api_key(api_key.unwrap_or_default().into());
    ui.set_wallhaven_ratios(ratios.unwrap_or_default().into());
    ui.set_wallhaven_formats(formats.unwrap_or_default().into());
    ui.set_wallhaven_colors(colors.unwrap_or_default().into());
    ui.set_wallhaven_order_ascending(order.as_deref() == Some("asc"));
}

fn secs_to_i32(duration: std::time::Duration) -> i32 {
    duration.as_secs().min(i32::MAX as u64) as i32
}

/// Where a source row points, used by its right-click "打开地址".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceTarget {
    /// A path on disk, revealed in the file manager.
    LocalPath(PathBuf),
    /// A remote address, opened in the default browser.
    Web(String),
    /// Nothing usable — the row is not a source this app understands.
    Unknown,
}

/// Read the config file into an HCL value without touching the parsed struct.
fn read_root(config_path: &Path) -> Result<hcl::Value> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("failed to read config file {}", config_path.display()))?;
    hcl::from_str(&text).with_context(|| format!("failed to parse config file {}", config_path.display()))
}

/// Apply one edit to the config file and write it back.
///
/// Like the 保存 button this re-serialises the whole file, so hand-written
/// comments do not survive it — the same trade-off the settings form already
/// makes, now shared by the right-click actions.
pub(crate) fn edit_config<T>(
    config_path: &Path,
    mutate: impl FnOnce(&mut hcl::Value) -> Result<T>,
) -> Result<T> {
    let mut root = read_root(config_path)?;
    let outcome = mutate(&mut root)?;
    let serialized = hcl::to_string(&root).context("failed to serialize config")?;
    std::fs::write(config_path, serialized)
        .with_context(|| format!("failed to write config file {}", config_path.display()))?;
    Ok(outcome)
}

fn sources_of(root: &hcl::Value) -> Vec<hcl::Value> {
    root.as_object()
        .and_then(|image| image.get("image"))
        .and_then(|image| image.as_object())
        .and_then(|image| image.get("sources"))
        .and_then(|sources| sources.as_array())
        .cloned()
        .unwrap_or_default()
}

/// `image.sources` as a mutable array, creating `image` and the array when the
/// file has none yet.
fn sources_array_mut(root: &mut hcl::Value) -> Result<&mut Vec<hcl::Value>> {
    let image = ensure_object(root, "image")?;
    if !image.contains_key("sources") {
        image.insert("sources".to_string(), hcl::Value::Array(Vec::new()));
    }
    image
        .get_mut("sources")
        .and_then(|value| value.as_array_mut())
        .context("image.sources is not an array")
}

/// The top-level `rssFeeds` array, created when absent.
fn rss_feeds_array_mut(root: &mut hcl::Value) -> Result<&mut Vec<hcl::Value>> {
    let root_map = ensure_object(root, "")?;
    if !root_map.contains_key("rssFeeds") {
        root_map.insert("rssFeeds".to_string(), hcl::Value::Array(Vec::new()));
    }
    root_map
        .get_mut("rssFeeds")
        .and_then(|value| value.as_array_mut())
        .context("rssFeeds is not an array")
}

fn entry_str(entry: &hcl::Value, key: &str) -> Option<String> {
    entry
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
}

fn entry_number(entry: &hcl::Value, key: &str) -> Option<i64> {
    entry
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(|value| value.as_i64())
}

fn entry_type(entry: &hcl::Value) -> String {
    // `type` is mandatory for every source, so an entry without one is a row
    // the app cannot use — say so instead of guessing.
    entry_str(entry, "type").unwrap_or_else(|| "?".to_string())
}

fn resolve_against(config_path: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path)
    }
}

/// Build the settings tab's source rows from the raw `image.sources` array.
pub(crate) fn fill_source_rows(ui: &NvdeskWindow, config_path: &Path) -> Result<()> {
    let root = read_root(config_path)?;
    let rows = sources_of(&root)
        .iter()
        .map(source_row_of)
        .collect::<Vec<_>>();
    ui.set_source_rows(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(rows))));
    Ok(())
}

fn source_row_of(entry: &hcl::Value) -> SourceRow {
    let kind = entry_type(entry);
    let (label, address, detail) = match kind.as_str() {
        "file" => ("文件", entry_str(entry, "path").unwrap_or_default(), String::new()),
        "directory" => {
            let recursive = entry
                .as_object()
                .and_then(|map| map.get("recursive"))
                .and_then(|value| value.as_bool())
                .unwrap_or(true);
            let extensions = entry
                .as_object()
                .and_then(|map| map.get("extensions"))
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let mut detail = format!("递归: {}", if recursive { "是" } else { "否" });
            if !extensions.is_empty() {
                detail.push_str(&format!("，{}", extensions));
            }
            ("目录", entry_str(entry, "path").unwrap_or_default(), detail)
        }
        "rss" => {
            let max_items = entry_number(entry, "maxItems")
                .or_else(|| entry_number(entry, "max_items"))
                .unwrap_or(1000);
            (
                "RSS",
                entry_str(entry, "url").unwrap_or_default(),
                format!("最多 {max_items} 项"),
            )
        }
        "wallhaven" => {
            let query = entry_str(entry, "query").unwrap_or_default();
            let mut detail = String::new();
            for key in ["categories", "purity", "sorting"] {
                if let Some(value) = entry_str(entry, key) {
                    if !detail.is_empty() {
                        detail.push('/');
                    }
                    detail.push_str(&value);
                }
            }
            if let Some(max_items) = entry_number(entry, "maxItems") {
                if !detail.is_empty() {
                    detail.push('，');
                }
                detail.push_str(&format!("最多 {max_items} 项"));
            }
            let query = if query.is_empty() { "全部".to_string() } else { query };
            ("Wallhaven", query, detail)
        }
        other => ("未知", String::new(), format!("无法识别的来源类型 {other}")),
    };
    SourceRow {
        kind: label.into(),
        address: address.into(),
        detail: detail.into(),
    }
}

/// What right-clicking row `index` should open.
pub(crate) fn source_target_at(config_path: &Path, index: usize) -> Result<SourceTarget> {
    let root = read_root(config_path)?;
    let sources = sources_of(&root);
    let Some(entry) = sources.get(index) else {
        return Ok(SourceTarget::Unknown);
    };
    Ok(match entry_type(entry).as_str() {
        "file" | "directory" => entry_str(entry, "path")
            .map(|path| SourceTarget::LocalPath(resolve_against(config_path, &path)))
            .unwrap_or(SourceTarget::Unknown),
        "rss" => entry_str(entry, "url").map(SourceTarget::Web).unwrap_or(SourceTarget::Unknown),
        "wallhaven" => {
            let query = entry_str(entry, "query").unwrap_or_default();
            let mut url = url::Url::parse("https://wallhaven.cc/search")
                .context("the wallhaven search base url should parse")?;
            if !query.is_empty() {
                url.query_pairs_mut().append_pair("q", &query);
            }
            SourceTarget::Web(url.to_string())
        }
        _ => SourceTarget::Unknown,
    })
}

/// Drop row `index` from `image.sources`.
pub(crate) fn remove_source_at(config_path: &Path, index: usize) -> Result<bool> {
    edit_config(config_path, move |root| {
        let sources = sources_array_mut(root)?;
        if index >= sources.len() {
            return Ok(false);
        }
        sources.remove(index);
        Ok(true)
    })
}

/// Every `url` of the RSS entries already inside `image.sources`, so the RSS tab
/// can flag the feeds that have been promoted.
pub(crate) fn rss_source_urls(config_path: &Path) -> Result<Vec<String>> {
    let root = read_root(config_path)?;
    Ok(sources_of(&root)
        .iter()
        .filter(|entry| entry_type(entry) == "rss")
        .filter_map(|entry| entry_str(entry, "url"))
        .collect())
}

/// Append `{ type = "rss", url, maxItems }` to `image.sources` unless the same
/// url is already there.
pub(crate) fn promote_rss_source(
    config_path: &Path,
    url: &str,
    max_items: usize,
) -> Result<bool> {
    let url = url.to_string();
    edit_config(config_path, move |root| {
        let sources = sources_array_mut(root)?;
        let already = sources.iter().any(|entry| {
            entry_type(entry) == "rss" && entry_str(entry, "url").as_deref() == Some(url.as_str())
        });
        if already {
            return Ok(false);
        }
        let mut entry = hcl::Map::new();
        entry.insert("type".to_string(), hcl::Value::from("rss"));
        entry.insert("url".to_string(), hcl::Value::from(url.as_str()));
        entry.insert(
            "maxItems".to_string(),
            hcl::Value::from(max_items.clamp(1, 1000) as i64),
        );
        sources.push(hcl::Value::from(entry));
        Ok(true)
    })
}

/// Add one entry to the auxiliary `rssFeeds` list.
pub(crate) fn append_rss_feed(
    root: &mut hcl::Value,
    url: &str,
    max_items: usize,
) -> Result<bool> {
    let feeds = rss_feeds_array_mut(root)?;
    let already = feeds
        .iter()
        .any(|entry| entry_str(entry, "url").as_deref() == Some(url));
    if already {
        return Ok(false);
    }
    let mut entry = hcl::Map::new();
    entry.insert("url".to_string(), hcl::Value::from(url));
    entry.insert(
        "maxItems".to_string(),
        hcl::Value::from(max_items.clamp(1, 200) as i64),
    );
    feeds.push(hcl::Value::from(entry));
    Ok(true)
}

/// Remove one entry from the auxiliary `rssFeeds` list.
pub(crate) fn remove_rss_feed(root: &mut hcl::Value, url: &str) -> Result<bool> {
    let feeds = rss_feeds_array_mut(root)?;
    let before = feeds.len();
    feeds.retain(|entry| entry_str(entry, "url").as_deref() != Some(url));
    Ok(before != feeds.len())
}

/// Write the edited cards back as `organizer.groups`. Titles are kept verbatim
/// (trimmed); an empty list is meaningful here — it means "no cards".
fn save_desktop_groups(organizer: &mut hcl::Map<String, hcl::Value>, groups: &[DesktopGroupRow]) {
    let mut entries = Vec::new();
    for group in groups {
        let title = group.title.trim();
        if title.is_empty() {
            continue;
        }
        let mut entry = hcl::Map::new();
        entry.insert("title".to_string(), hcl::Value::from(title));
        entry.insert(
            "kind".to_string(),
            hcl::Value::from(match group.kind {
                0 => "dirs",
                2 => "other",
                _ => "ext",
            }),
        );
        if group.kind == 1 {
            let extensions = group
                .extensions
                .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
                .map(|part| part.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            entry.insert("extensions".to_string(), hcl::Value::from(extensions));
        }
        if let Some(color) = group_color_hex(group.color) {
            entry.insert("color".to_string(), hcl::Value::from(color));
        }
        let include = group
            .include
            .split(|c: char| c == ',' || c == ';' || c == '\n')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        if !include.is_empty() {
            entry.insert("include".to_string(), hcl::Value::from(include));
        }
        entry.insert("enabled".to_string(), hcl::Value::from(group.enabled));
        entries.push(hcl::Value::from(entry));
    }
    organizer.insert("groups".to_string(), hcl::Value::Array(entries));
}

fn save_config_from_ui(
    ui: &NvdeskWindow,
    config_path: &Path,
    groups: &[DesktopGroupRow],
) -> Result<()> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("failed to read config file {}", config_path.display()))?;
    let mut root: hcl::Value = hcl::from_str(&text)
        .with_context(|| format!("failed to parse config file {}", config_path.display()))?;

    set_object_string(&mut root, "", "renderer", renderer_str(ui.get_renderer_index()))?;
    set_object_number(&mut root, "image", "timer", ui.get_image_timer_secs() as i64)?;
    set_object_number(
        &mut root,
        "image",
        "remoteUpdateTimer",
        ui.get_remote_update_secs() as i64,
    )?;
    set_object_string(&mut root, "image", "format", format_str(ui.get_format_index()))?;
    set_object_number(&mut root, "image", "jpeg_quality", ui.get_jpeg_quality() as i64)?;

    let shader = ensure_object(&mut root, "shader")?;
    set_in_object_string(shader, "name", &ui.get_shader_name())?;
    set_in_object_number(shader, "target_fps", ui.get_shader_fps() as i64)?;
    set_in_object_number(shader, "resolution", ui.get_shader_resolution() as i64)?;
    set_in_object_bool(shader, "mouse_enabled", ui.get_shader_mouse_enabled())?;
    set_in_object_string(
        shader,
        "desktop_scope",
        scope_str(ui.get_shader_scope_index()),
    )?;
    set_in_object_string(
        shader,
        "color_space",
        color_space_str(ui.get_shader_color_space_index()),
    )?;

    set_object_bool(&mut root, "updater", "enabled", ui.get_updater_enabled())?;
    set_object_number(
        &mut root,
        "updater",
        "checkInterval",
        ui.get_updater_interval_secs() as i64,
    )?;
    set_object_string(&mut root, "updater", "feedUrl", &ui.get_feed_url())?;

    // nvdesk engine settings (renderer = "video")
    let video = ensure_object(&mut root, "video")?;
    set_in_object_string(video, "path", &ui.get_video_path())?;
    set_in_object_bool(video, "muted", ui.get_video_muted())?;
    set_in_object_number(video, "volume", ui.get_video_volume() as i64)?;
    // The five pause_* flags have no UI control; leave them untouched so a
    // hand-edited value in nvdesk.hcl is not silently reset on every save.
    save_video_sources(video, ui)?;
    set_in_object_number(video, "rotateMin", ui.get_video_rotate_min().max(0) as i64)?;
    let lyrics = ensure_object(&mut root, "lyrics")?;
    set_in_object_bool(lyrics, "enabled", ui.get_lyrics_enabled())?;
    set_in_object_number(lyrics, "offset_ms", ui.get_lyrics_offset_ms() as i64)?;
    set_in_object_string(lyrics, "align", align_str(ui.get_lyrics_align_index()))?;
    set_in_object_number(lyrics, "font_scale", ui.get_lyrics_font_scale() as i64)?;
    set_in_object_number(lyrics, "monitor", ui.get_lyrics_monitor() as i64)?;
    let clock = ensure_object(&mut root, "clock")?;
    set_in_object_bool(clock, "enabled", ui.get_clock_enabled())?;
    set_in_object_string(clock, "align", align_str(ui.get_clock_align_index()))?;
    set_in_object_number(clock, "font_scale", ui.get_clock_font_scale() as i64)?;
    set_in_object_number(clock, "monitor", ui.get_clock_monitor() as i64)?;
    let weather = ensure_object(&mut root, "weather")?;
    set_in_object_bool(weather, "enabled", ui.get_weather_enabled())?;
    set_in_object_string(weather, "location", ui.get_weather_location().trim())?;
    set_in_object_string(weather, "align", align_str(ui.get_weather_align_index()))?;
    set_in_object_number(weather, "refresh_min", ui.get_weather_refresh_min() as i64)?;
    set_in_object_number(weather, "font_scale", ui.get_weather_font_scale() as i64)?;
    set_in_object_number(weather, "monitor", ui.get_weather_monitor() as i64)?;
    let organizer = ensure_object(&mut root, "organizer")?;
    set_in_object_bool(organizer, "enabled", ui.get_organizer_enabled())?;
    set_in_object_bool(organizer, "virtual_icons", ui.get_organizer_virtual())?;
    set_in_object_number(organizer, "monitor", ui.get_organizer_monitor() as i64)?;
    set_in_object_number(organizer, "opacity", ui.get_organizer_opacity() as i64)?;
    set_in_object_string(organizer, "ignore", &ui.get_organizer_ignore())?;
    // Only a successfully loaded form may rewrite the cards: an unreadable
    // config must not be replaced by an empty list.
    if ui.get_desktop_groups_loaded() {
        save_desktop_groups(organizer, groups);
    }
    let note = ensure_object(&mut root, "note")?;
    set_in_object_bool(note, "enabled", ui.get_note_enabled())?;
    set_in_object_string(note, "text", &ui.get_note_text())?;
    set_in_object_string(note, "align", align_str(ui.get_note_align_index()))?;
    set_in_object_number(note, "font_scale", ui.get_note_font_scale() as i64)?;
    set_in_object_number(note, "monitor", ui.get_note_monitor() as i64)?;
    let sysmon = ensure_object(&mut root, "sysmon")?;
    set_in_object_bool(sysmon, "enabled", ui.get_sysmon_enabled())?;
    set_in_object_string(sysmon, "align", align_str(ui.get_sysmon_align_index()))?;
    set_in_object_number(sysmon, "refresh_sec", ui.get_sysmon_refresh_sec() as i64)?;
    set_in_object_number(sysmon, "monitor", ui.get_sysmon_monitor() as i64)?;
    set_in_object_number(sysmon, "font_scale", ui.get_sysmon_font_scale() as i64)?;

    // Six additional local-data widgets share one config shape.
    save_desktop_widget(&mut root, "calendar",
        ui.get_calendar_enabled(), ui.get_calendar_align_index(),
        ui.get_calendar_font_scale(), ui.get_calendar_monitor(),
        Some(ui.get_calendar_refresh_sec()), Some(&ui.get_calendar_value()))?;
    save_desktop_widget(&mut root, "network",
        ui.get_network_enabled(), ui.get_network_align_index(),
        ui.get_network_font_scale(), ui.get_network_monitor(),
        Some(ui.get_network_refresh_sec()), None)?;
    save_desktop_widget(&mut root, "disk",
        ui.get_disk_enabled(), ui.get_disk_align_index(),
        ui.get_disk_font_scale(), ui.get_disk_monitor(),
        Some(ui.get_disk_refresh_sec()), Some(&ui.get_disk_value()))?;
    save_desktop_widget(&mut root, "uptime",
        ui.get_uptime_enabled(), ui.get_uptime_align_index(),
        ui.get_uptime_font_scale(), ui.get_uptime_monitor(),
        Some(ui.get_uptime_refresh_sec()), None)?;
    save_desktop_widget(&mut root, "countdown",
        ui.get_countdown_enabled(), ui.get_countdown_align_index(),
        ui.get_countdown_font_scale(), ui.get_countdown_monitor(),
        None, Some(&ui.get_countdown_value()))?;
    save_desktop_widget(&mut root, "battery",
        ui.get_battery_enabled(), ui.get_battery_align_index(),
        ui.get_battery_font_scale(), ui.get_battery_monitor(),
        Some(ui.get_battery_refresh_sec()), None)?;
    save_desktop_widget(&mut root, "stocks",
        ui.get_stocks_enabled(), ui.get_stocks_align_index(),
        ui.get_stocks_font_scale(), ui.get_stocks_monitor(),
        Some(ui.get_stocks_refresh_sec()), Some(&ui.get_stocks_value()))?;
    save_desktop_widget(&mut root, "proctop",
        ui.get_proctop_enabled(), ui.get_proctop_align_index(),
        ui.get_proctop_font_scale(), ui.get_proctop_monitor(),
        Some(ui.get_proctop_refresh_sec()), Some(&ui.get_proctop_value()))?;

    set_object_string(&mut root, "", "log_level", log_level_str(ui.get_log_level_index()))?;
    set_object_string(
        &mut root,
        "",
        "tray_double_click",
        tray_double_click_str(ui.get_tray_double_click_index()),
    )?;

    // An empty proxy field removes the key entirely so the environment
    // variables stay in charge instead of an empty override.
    let proxy = ui.get_proxy_url().trim().to_string();
    let root_map = ensure_object(&mut root, "")?;
    if proxy.is_empty() {
        root_map.shift_remove("proxy");
    } else {
        root_map.insert("proxy".to_string(), hcl::Value::from(proxy.as_str()));
    }

    save_wallhaven_to_root(&mut root, ui)?;

    let serialized = hcl::to_string(&root).context("failed to serialize config")?;
    std::fs::write(config_path, serialized)
        .with_context(|| format!("failed to write config file {}", config_path.display()))?;
    Ok(())
}

fn renderer_str(index: i32) -> &'static str {
    match index {
        1 => "shader",
        2 => "video",
        _ => "image",
    }
}

fn align_str(index: i32) -> &'static str {
    match index {
        1 => "top_left",
        2 => "top_center",
        3 => "top_right",
        4 => "bottom_left",
        5 => "bottom_right",
        _ => "bottom_center",
    }
}

fn align_index(align: nvdesk_core::config::WidgetAlign) -> i32 {
    match align {
        nvdesk_core::config::WidgetAlign::BottomCenter => 0,
        nvdesk_core::config::WidgetAlign::TopLeft => 1,
        nvdesk_core::config::WidgetAlign::TopCenter => 2,
        nvdesk_core::config::WidgetAlign::TopRight => 3,
        nvdesk_core::config::WidgetAlign::BottomLeft => 4,
        nvdesk_core::config::WidgetAlign::BottomRight => 5,
    }
}

fn format_str(index: i32) -> &'static str {
    match index {
        1 => "jpg",
        _ => "png",
    }
}

fn scope_str(index: i32) -> &'static str {
    match index {
        1 => "primary",
        _ => "virtual",
    }
}

fn color_space_str(index: i32) -> &'static str {
    match index {
        1 => "srgb",
        _ => "unorm",
    }
}

fn log_level_str(index: i32) -> &'static str {
    match index {
        0 => "error",
        1 => "warn",
        3 => "debug",
        4 => "trace",
        _ => "info",
    }
}

fn tray_double_click_str(index: i32) -> &'static str {
    match index {
        1 => "next",
        _ => "picker",
    }
}

fn tray_double_click_index(action: TrayDoubleClickAction) -> i32 {
    match action {
        TrayDoubleClickAction::Next => 1,
        TrayDoubleClickAction::Picker => 0,
    }
}

/// Fill the video-source form from the configured sources.
///
/// The form models one local folder and one online (Pixabay) source, which
/// is what the UI can express. A config file with more entries than that
/// still works — the daemon reads the whole list — but the form only shows
/// the first of each kind.
fn load_video_sources(ui: &NvdeskWindow, sources: &[nvdesk_core::config::VideoSourceConfig]) {
    use nvdesk_core::config::VideoSourceConfig;

    let mut dir_enabled = false;
    let mut dir_path = String::new();
    let mut dir_recursive = true;
    let mut pixabay_enabled = false;
    let mut pixabay_query = String::new();
    let mut pixabay_category = String::new();
    let mut pixabay_type_index = 0;
    let mut pixabay_nsfw = false;
    let mut pixabay_min_width = 1920;
    let mut pixabay_max_items = 20;
    let mut pixabay_api_key = String::new();

    for source in sources {
        match source {
            VideoSourceConfig::Directory { path, recursive } => {
                if !dir_enabled {
                    dir_enabled = true;
                    dir_path = path.to_string_lossy().into_owned();
                    dir_recursive = *recursive;
                }
            }
            VideoSourceConfig::Pixabay {
                query,
                video_type,
                category,
                purity,
                min_width,
                max_items,
                api_key,
                ..
            } => {
                if pixabay_enabled {
                    continue;
                }
                pixabay_enabled = true;
                pixabay_query = query.clone().unwrap_or_default();
                pixabay_category = category.clone().unwrap_or_default();
                pixabay_type_index = match video_type.as_str() {
                    "film" => 1,
                    "animation" => 2,
                    _ => 0,
                };
                pixabay_nsfw = purity == "nsfw";
                pixabay_min_width = *min_width;
                pixabay_max_items = *max_items;
                pixabay_api_key = api_key.clone().unwrap_or_default();
            }
        }
    }

    ui.set_video_source_dir_enabled(dir_enabled);
    ui.set_video_source_dir(dir_path.into());
    ui.set_video_source_dir_recursive(dir_recursive);
    ui.set_video_source_pixabay_enabled(pixabay_enabled);
    ui.set_video_source_pixabay_query(pixabay_query.into());
    ui.set_video_source_pixabay_category(pixabay_category.into());
    ui.set_video_source_pixabay_type_index(pixabay_type_index);
    ui.set_video_source_pixabay_nsfw(pixabay_nsfw);
    ui.set_video_source_pixabay_min_width(pixabay_min_width as i32);
    ui.set_video_source_pixabay_max_items(pixabay_max_items as i32);
    ui.set_video_source_pixabay_api_key(pixabay_api_key.into());
}

/// Write the video-source form back into the `video` object.
///
/// The list is rebuilt from the form, so switching a source off removes it
/// from the config instead of leaving a stale entry behind.
fn save_video_sources(
    video: &mut hcl::Map<String, hcl::Value>,
    ui: &NvdeskWindow,
) -> Result<()> {
    let mut sources: Vec<hcl::Value> = Vec::new();

    if ui.get_video_source_dir_enabled() {
        let path = ui.get_video_source_dir().trim().to_string();
        if !path.is_empty() {
            let mut entry = hcl::Map::new();
            entry.insert("type".to_string(), hcl::Value::from("directory"));
            entry.insert("path".to_string(), hcl::Value::from(path));
            entry.insert(
                "recursive".to_string(),
                hcl::Value::from(ui.get_video_source_dir_recursive()),
            );
            sources.push(hcl::Value::from(entry));
        }
    }

    if ui.get_video_source_pixabay_enabled() {
        let mut entry = hcl::Map::new();
        entry.insert("type".to_string(), hcl::Value::from("pixabay"));
        let query = ui.get_video_source_pixabay_query().trim().to_string();
        if !query.is_empty() {
            entry.insert("query".to_string(), hcl::Value::from(query));
        }
        let category = ui.get_video_source_pixabay_category().trim().to_string();
        if !category.is_empty() {
            entry.insert("category".to_string(), hcl::Value::from(category));
        }
        let video_type = match ui.get_video_source_pixabay_type_index() {
            1 => "film",
            2 => "animation",
            _ => "all",
        };
        entry.insert("videoType".to_string(), hcl::Value::from(video_type));
        entry.insert(
            "purity".to_string(),
            hcl::Value::from(if ui.get_video_source_pixabay_nsfw() {
                "nsfw"
            } else {
                "sfw"
            }),
        );
        let min_width = ui.get_video_source_pixabay_min_width().max(0) as i64;
        if min_width > 0 {
            entry.insert("minWidth".to_string(), hcl::Value::from(min_width));
        }
        entry.insert(
            "maxItems".to_string(),
            hcl::Value::from(ui.get_video_source_pixabay_max_items().max(1) as i64),
        );
        let api_key = ui.get_video_source_pixabay_api_key().trim().to_string();
        if !api_key.is_empty() {
            entry.insert("apiKey".to_string(), hcl::Value::from(api_key));
        }
        sources.push(hcl::Value::from(entry));
    }

    video.insert("sources".to_string(), hcl::Value::Array(sources));
    Ok(())
}

/// Returns the object map for `key` (empty string = root object), creating it
/// when absent.
fn ensure_object<'a>(root: &'a mut hcl::Value, key: &str) -> Result<&'a mut hcl::Map<String, hcl::Value>> {
    let map = root.as_object_mut().context("config root is not an object")?;
    if key.is_empty() {
        return Ok(map);
    }
    if !map.contains_key(key) {
        map.insert(key.to_string(), hcl::Value::from(hcl::Map::new()));
    }
    map.get_mut(key)
        .and_then(|value| value.as_object_mut())
        .with_context(|| format!("config key '{key}' is not an object"))
}

fn set_in_object_string(map: &mut hcl::Map<String, hcl::Value>, key: &str, value: &str) -> Result<()> {
    map.insert(key.to_string(), hcl::Value::from(value));
    Ok(())
}

fn set_in_object_number(map: &mut hcl::Map<String, hcl::Value>, key: &str, value: i64) -> Result<()> {
    map.insert(key.to_string(), hcl::Value::from(value));
    Ok(())
}

fn set_in_object_bool(map: &mut hcl::Map<String, hcl::Value>, key: &str, value: bool) -> Result<()> {
    map.insert(key.to_string(), hcl::Value::from(value));
    Ok(())
}

/// Write one local-data widget block. `refresh` and `value` are optional so
/// widgets that don't use them (countdown has a fixed daily cadence; network
/// and battery have no free-form value) don't emit meaningless keys.
#[allow(clippy::too_many_arguments)]
fn save_desktop_widget(
    root: &mut hcl::Value,
    key: &str,
    enabled: bool,
    align_index: i32,
    font_scale: i32,
    monitor: i32,
    refresh: Option<i32>,
    value: Option<&str>,
) -> Result<()> {
    let obj = ensure_object(root, key)?;
    set_in_object_bool(obj, "enabled", enabled)?;
    set_in_object_string(obj, "align", align_str(align_index))?;
    set_in_object_number(obj, "font_scale", font_scale as i64)?;
    set_in_object_number(obj, "monitor", monitor as i64)?;
    if let Some(refresh) = refresh {
        set_in_object_number(obj, "refresh_sec", refresh as i64)?;
    }
    if let Some(value) = value {
        set_in_object_string(obj, "value", value)?;
    }
    Ok(())
}

fn set_object_string(root: &mut hcl::Value, object: &str, key: &str, value: &str) -> Result<()> {
    set_in_object_string(ensure_object(root, object)?, key, value)
}

fn set_object_number(root: &mut hcl::Value, object: &str, key: &str, value: i64) -> Result<()> {
    set_in_object_number(ensure_object(root, object)?, key, value)
}

fn set_object_bool(root: &mut hcl::Value, object: &str, key: &str, value: bool) -> Result<()> {
    set_in_object_bool(ensure_object(root, object)?, key, value)
}

/// Synchronises the Wallhaven source entry inside `image.sources`.
///
/// When the UI toggle is enabled, an existing `type = "wallhaven"` entry is
/// updated (or appended); when disabled, any wallhaven entry is removed.
/// Other source entries are left untouched.
fn save_wallhaven_to_root(root: &mut hcl::Value, ui: &NvdeskWindow) -> Result<()> {
    let enabled = ui.get_wallhaven_enabled();
    let image = ensure_object(root, "image")?;

    let had_sources = image.contains_key("sources");
    if !had_sources && !enabled {
        return Ok(());
    }
    if !had_sources {
        image.insert("sources".to_string(), hcl::Value::Array(Vec::new()));
    }

    let sources = image
        .get_mut("sources")
        .and_then(|value| value.as_array_mut())
        .context("image.sources is not an array")?;

    sources.retain(|value| {
        !(value
            .as_object()
            .and_then(|map| map.get("type"))
            .and_then(|kind| kind.as_str())
            == Some("wallhaven"))
    });

    if !enabled {
        return Ok(());
    }

    let mut entry = hcl::Map::new();
    entry.insert("type".to_string(), hcl::Value::from("wallhaven"));

    let query = ui.get_wallhaven_query().trim().to_string();
    if !query.is_empty() {
        entry.insert("query".to_string(), hcl::Value::from(query));
    }

    let mut categories = Vec::new();
    if ui.get_wallhaven_cat_general() {
        categories.push("general");
    }
    if ui.get_wallhaven_cat_people() {
        categories.push("people");
    }
    if ui.get_wallhaven_cat_anime() {
        categories.push("anime");
    }
    if !categories.is_empty() {
        entry.insert(
            "categories".to_string(),
            hcl::Value::from(categories.join(",")),
        );
    }

    let mut purity = Vec::new();
    if ui.get_wallhaven_purity_sfw() {
        purity.push("sfw");
    }
    if ui.get_wallhaven_purity_sketchy() {
        purity.push("sketchy");
    }
    if ui.get_wallhaven_purity_nsfw() {
        purity.push("nsfw");
    }
    if !purity.is_empty() {
        entry.insert("purity".to_string(), hcl::Value::from(purity.join(",")));
    }

    let sorting = match ui.get_wallhaven_sorting_index() {
        1 => "relevance",
        2 => "random",
        3 => "views",
        4 => "favorites",
        5 => "toplist",
        _ => "date_added",
    };
    entry.insert("sorting".to_string(), hcl::Value::from(sorting));

    if sorting == "toplist" {
        let top_range = match ui.get_wallhaven_top_range_index() {
            0 => "1d",
            1 => "3d",
            2 => "1w",
            4 => "3M",
            5 => "6M",
            6 => "1y",
            _ => "1M",
        };
        entry.insert("topRange".to_string(), hcl::Value::from(top_range));
    }

    let atleast = match ui.get_wallhaven_atleast_index() {
        1 => "1920x1080",
        2 => "2560x1440",
        3 => "3840x2160",
        _ => "",
    };
    if !atleast.is_empty() {
        entry.insert("atleast".to_string(), hcl::Value::from(atleast));
    }

    // Free-text filters are written back verbatim so editing the source in the
    // settings page cannot silently drop a ratio/format/colour restriction.
    for (key, value) in [
        ("ratios", ui.get_wallhaven_ratios().trim().to_string()),
        ("formats", ui.get_wallhaven_formats().trim().to_string()),
        ("colors", ui.get_wallhaven_colors().trim().to_string()),
    ] {
        if !value.is_empty() {
            entry.insert(key.to_string(), hcl::Value::from(value));
        }
    }
    if ui.get_wallhaven_order_ascending() {
        entry.insert("order".to_string(), hcl::Value::from("asc"));
    }

    let max_items = ui.get_wallhaven_max_items().clamp(1, 1000);
    entry.insert("maxItems".to_string(), hcl::Value::from(max_items as i64));

    let api_key = ui.get_wallhaven_api_key().trim().to_string();
    if !api_key.is_empty() {
        entry.insert("apiKey".to_string(), hcl::Value::from(api_key));
    }

    sources.push(hcl::Value::from(entry));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// What one window costs to build, measured on the shared Slint thread. The
    /// first round also brings up the render backend, which is the part that
    /// shows up to the user as a slow-opening window.
    #[test]
    #[ignore = "creates a real window"]
    fn times_window_construction() {
        run_slint_test(|| {
            for round in 0..3 {
                let started = std::time::Instant::now();
                let ui = NvdeskWindow::new().expect("window should construct");
                let built = started.elapsed();
                let _ = ui.hide();
                eprintln!("nvdesk: NvdeskWindow::new #{round} = {built:?}");
            }
        });
    }

    /// Keeping the UI thread alive between opens only works if Slint accepts a
    /// fresh `run()` after a previous event loop quit, so that is asserted here
    /// rather than guessed at. Each round shows a window for 150ms.
    #[test]
    #[ignore = "drives the real event loop"]
    fn event_loop_can_be_rerun_on_the_same_thread() {
        run_slint_test(|| {
            for round in 0..2 {
                let ui = NvdeskWindow::new().expect("window should construct");
                slint::Timer::single_shot(std::time::Duration::from_millis(150), || {
                    let _ = slint::quit_event_loop();
                });
                let started = std::time::Instant::now();
                ui.run().expect("event loop should run and quit cleanly");
                eprintln!(
                    "nvdesk: round {round} run() returned Ok after {:?}",
                    started.elapsed()
                );
            }
        });
    }

    fn field<'a>(root: &'a hcl::Value, path: &[&str]) -> Option<&'a hcl::Value> {
        let mut current = root;
        for key in path {
            current = current.as_object()?.get(*key)?;
        }
        Some(current)
    }

    #[test]
    fn desktop_widget_save_roundtrips_through_the_real_parser() {
        let mut root: hcl::Value = hcl::from_str("renderer = \"video\"").unwrap();
        save_desktop_widget(&mut root, "calendar", true, 1, 1200, 2, Some(60), Some("date")).unwrap();
        save_desktop_widget(&mut root, "network", true, 3, 1000, 0, Some(5), None).unwrap();
        save_desktop_widget(&mut root, "countdown", false, 2, 1000, 0, None, Some("2027-01-01 元旦")).unwrap();

        let out = hcl::to_string(&root).unwrap();
        // The daemon must be able to read exactly what the UI writes.
        let cfg = nvdesk_core::config::parse_from_str(&out, std::path::Path::new("nvdesk.hcl")).unwrap();
        assert!(cfg.calendar.enabled);
        assert_eq!(cfg.calendar.value, "date");
        assert_eq!(cfg.calendar.font_scale, 1200);
        assert_eq!(cfg.calendar.monitor, 2);
        assert!(cfg.network.enabled);
        assert_eq!(cfg.network.refresh_sec, 5);
        assert!(!cfg.countdown.enabled);
        assert_eq!(cfg.countdown.value, "2027-01-01 元旦");
        // refresh_sec must be absent for countdown (the UI did not write it).
        let reparsed: hcl::Value = hcl::from_str(&out).unwrap();
        assert!(field(&reparsed, &["countdown", "refresh_sec"]).is_none());
    }

    #[test]
    fn hcl_roundtrip_updates_fields_and_preserves_unknown_keys() {
        let text = r#"
renderer = "image"

image {
    timer = 300
    remoteUpdateTimer = 3600
    format = "png"
    jpeg_quality = 90
    sources = [
        {
            type = "directory"
            path = "C:/Pictures"
            recursive = true
        }
    ]
    custom_unknown = "keep-me"
}

updater {
    enabled = true
    checkInterval = 21600
    feedUrl = "https://example.com/feed"
}

log_level = "info"
unknown_root_key = 42
"#;
        let mut root: hcl::Value = hcl::from_str(text).expect("parse should succeed");
        set_object_string(&mut root, "", "renderer", "shader").expect("set renderer");
        set_object_number(&mut root, "image", "timer", 600).expect("set timer");
        set_object_string(&mut root, "image", "format", "jpg").expect("set format");
        set_object_bool(&mut root, "updater", "enabled", false).expect("set updater");
        set_object_string(&mut root, "", "log_level", "debug").expect("set log level");
        let shader = ensure_object(&mut root, "shader").expect("ensure shader");
        set_in_object_string(shader, "name", "silk").expect("set shader name");
        set_in_object_number(shader, "target_fps", 30).expect("set shader fps");

        let out = hcl::to_string(&root).expect("serialize should succeed");
        let reparsed: hcl::Value = hcl::from_str(&out).expect("reparse should succeed");

        assert_eq!(field(&reparsed, &["renderer"]).and_then(|v| v.as_str()), Some("shader"));
        assert_eq!(field(&reparsed, &["image", "timer"]).and_then(|v| v.as_u64()), Some(600));
        assert_eq!(field(&reparsed, &["image", "format"]).and_then(|v| v.as_str()), Some("jpg"));
        assert_eq!(
            field(&reparsed, &["image", "custom_unknown"]).and_then(|v| v.as_str()),
            Some("keep-me"),
            "unknown image key must survive a round trip"
        );
        assert_eq!(
            field(&reparsed, &["updater", "enabled"]).and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(field(&reparsed, &["log_level"]).and_then(|v| v.as_str()), Some("debug"));
        assert_eq!(field(&reparsed, &["shader", "name"]).and_then(|v| v.as_str()), Some("silk"));
        assert_eq!(
            field(&reparsed, &["shader", "target_fps"]).and_then(|v| v.as_u64()),
            Some(30)
        );
        assert_eq!(field(&reparsed, &["unknown_root_key"]).and_then(|v| v.as_u64()), Some(42));
        assert!(field(&reparsed, &["image", "sources"]).is_some_and(|v| v.is_array()));
    }

    fn find_wallhaven_entry<'a>(root: &'a hcl::Value) -> Option<&'a hcl::Map<String, hcl::Value>> {
        let sources = root.as_object()?.get("image")?.as_object()?.get("sources")?.as_array()?;
        sources.iter().find_map(|value| {
            let map = value.as_object()?;
            if map.get("type")?.as_str() == Some("wallhaven") {
                Some(map)
            } else {
                None
            }
        })
    }

    #[test]
    fn wallhaven_save_writes_entry_when_enabled() {
        crate::settings::run_slint_test(|| {
            let ui = NvdeskWindow::new().expect("settings window should be creatable in test");
            ui.set_wallhaven_enabled(true);
            ui.set_wallhaven_query("aurora".into());
            ui.set_wallhaven_cat_general(true);
            ui.set_wallhaven_cat_people(false);
            ui.set_wallhaven_cat_anime(true);
            ui.set_wallhaven_purity_sfw(true);
            ui.set_wallhaven_purity_sketchy(false);
            ui.set_wallhaven_purity_nsfw(false);
            ui.set_wallhaven_sorting_index(5);
            ui.set_wallhaven_top_range_index(3);
            ui.set_wallhaven_atleast_index(1);
            ui.set_wallhaven_max_items(10);
            ui.set_wallhaven_api_key("".into());
            ui.set_wallhaven_ratios(" 16:9, 32:9 ".into());
            ui.set_wallhaven_formats("jpg".into());
            ui.set_wallhaven_colors("0066cc".into());
            ui.set_wallhaven_order_ascending(true);

            let mut root: hcl::Value = hcl::from_str(
                r#"image = { sources = [ { type = "rss", url = "https://example.com/feed" } ] }"#,
            )
            .expect("parse should succeed");
            save_wallhaven_to_root(&mut root, &ui).expect("save should succeed");

            let entry = find_wallhaven_entry(&root).expect("wallhaven entry should exist");
            assert_eq!(entry.get("type").and_then(|v| v.as_str()), Some("wallhaven"));
            assert_eq!(entry.get("query").and_then(|v| v.as_str()), Some("aurora"));
            assert_eq!(entry.get("categories").and_then(|v| v.as_str()), Some("general,anime"));
            assert_eq!(entry.get("purity").and_then(|v| v.as_str()), Some("sfw"));
            assert_eq!(entry.get("sorting").and_then(|v| v.as_str()), Some("toplist"));
            assert_eq!(entry.get("topRange").and_then(|v| v.as_str()), Some("1M"));
            assert_eq!(entry.get("atleast").and_then(|v| v.as_str()), Some("1920x1080"));
            assert_eq!(entry.get("maxItems").and_then(|v| v.as_u64()), Some(10));
            assert!(!entry.contains_key("apiKey"));
            assert_eq!(entry.get("ratios").and_then(|v| v.as_str()), Some("16:9, 32:9"));
            assert_eq!(entry.get("formats").and_then(|v| v.as_str()), Some("jpg"));
            assert_eq!(entry.get("colors").and_then(|v| v.as_str()), Some("0066cc"));
            assert_eq!(entry.get("order").and_then(|v| v.as_str()), Some("asc"));

            // RSS entry must be untouched
            let sources = root
                .as_object()
                .and_then(|m| m.get("image"))
                .and_then(|m| m.as_object())
                .and_then(|m| m.get("sources"))
                .and_then(|v| v.as_array())
                .expect("sources array");
            assert_eq!(sources.len(), 2);

            // now disable: wallhaven entry is removed, rss stays
            ui.set_wallhaven_enabled(false);
            save_wallhaven_to_root(&mut root, &ui).expect("save should succeed");
            assert!(find_wallhaven_entry(&root).is_none());
            let sources = root
                .as_object()
                .and_then(|m| m.get("image"))
                .and_then(|m| m.as_object())
                .and_then(|m| m.get("sources"))
                .and_then(|v| v.as_array())
                .expect("sources array");
            assert_eq!(sources.len(), 1);
            assert_eq!(
                sources[0].as_object().and_then(|m| m.get("type")).and_then(|v| v.as_str()),
                Some("rss")
            );

            // Blank extras must not leak into the file: an absent key is the
            // only way the source can tell "no restriction" from "empty list".
            ui.set_wallhaven_enabled(true);
            ui.set_wallhaven_ratios("".into());
            ui.set_wallhaven_formats("   ".into());
            ui.set_wallhaven_colors("".into());
            ui.set_wallhaven_order_ascending(false);
            save_wallhaven_to_root(&mut root, &ui).expect("re-enable should succeed");

            let entry = find_wallhaven_entry(&root).expect("re-enabled wallhaven entry");
            for key in ["ratios", "formats", "colors", "order"] {
                assert!(!entry.contains_key(key), "{key} leaked into the saved source");
            }
        });
    }

    /// Every RSS-tab action rewrites the config file, so what lands there has to
    /// be readable by the very parser the main loop uses — otherwise "加入主要
    /// 来源" would report success while changing nothing.
    #[test]
    fn rss_feed_and_source_edits_survive_the_real_parser() {
        let tmp = tempdir().expect("tempdir");
        let config_path = tmp.path().join("nvdesk.hcl");
        let read = |path: &Path| {
            let text = std::fs::read_to_string(path).expect("read config");
            nvdesk_core::config::parse_from_str_with_warnings(&text, path).expect("parse config")
        };
        // The directory has to really exist: the parser warns about a missing one,
        // and a warning here would be the fixture's fault, not the writer's.
        let pool_dir = tmp.path().join("pool");
        std::fs::create_dir_all(&pool_dir).expect("pool dir");
        let pool_path = pool_dir.display().to_string().replace('\\', "/");
        std::fs::write(
            &config_path,
            format!(
                r#"renderer = "image"
image = {{
  timer = 300
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
                pool_path
            ),
        )
        .expect("seed config");

        // Control: the fixture itself has to be clean, otherwise a later warning
        // tells us nothing about the writer.
        let seeded = read(&config_path);
        assert!(
            seeded.warnings.is_empty(),
            "the seeded fixture should parse clean: {:?}",
            seeded.warnings
        );
        assert_eq!(seeded.config.image.sources.len(), 1);
        assert!(seeded.config.rss_feeds.is_empty());

        // An auxiliary feed lands in its own block, never in the rotation list.
        let added = edit_config(&config_path, |root| {
            append_rss_feed(root, "https://example.com/atv.xml", 12)
        })
        .expect("append feed");
        assert!(added, "a first feed should be added");
        let duplicate = edit_config(&config_path, |root| {
            append_rss_feed(root, "https://example.com/atv.xml", 99)
        })
        .expect("append the same feed again");
        assert!(!duplicate, "the same url must not be listed twice");

        let parsed = read(&config_path);
        assert_eq!(parsed.config.rss_feeds.len(), 1);
        assert_eq!(parsed.config.rss_feeds[0].url, "https://example.com/atv.xml");
        assert_eq!(parsed.config.rss_feeds[0].max_items, 12);
        assert_eq!(parsed.config.image.sources.len(), 1);
        assert!(
            !matches!(parsed.config.image.sources[0], SourceConfig::Rss { .. }),
            "a preview feed must not join the rotation"
        );
        assert!(
            parsed.warnings.is_empty(),
            "the written file should parse clean: {:?}",
            parsed.warnings
        );

        // Promoting makes it a source the rotation actually uses.
        assert!(
            promote_rss_source(&config_path, "https://example.com/atv.xml", 12).expect("promote")
        );
        assert_eq!(
            rss_source_urls(&config_path).expect("rss urls"),
            vec!["https://example.com/atv.xml".to_string()]
        );
        let parsed = read(&config_path);
        assert_eq!(parsed.config.image.sources.len(), 2);
        assert!(matches!(
            parsed.config.image.sources[1],
            SourceConfig::Rss { max_items: 12, .. }
        ));
        assert!(
            !promote_rss_source(&config_path, "https://example.com/atv.xml", 12)
                .expect("promote twice")
        );

        // Deleting the row by index removes exactly that source and leaves the
        // auxiliary list (which is what the tab shows) alone.
        assert!(remove_source_at(&config_path, 1).expect("remove row"));
        assert!(!remove_source_at(&config_path, 7).expect("remove a missing row"));
        let parsed = read(&config_path);
        assert_eq!(parsed.config.image.sources.len(), 1);
        assert_eq!(parsed.config.rss_feeds.len(), 1);
        assert!(rss_source_urls(&config_path).expect("rss urls").is_empty());

        assert!(
            edit_config(&config_path, |root| remove_rss_feed(
                root,
                "https://example.com/atv.xml"
            ))
            .expect("remove feed")
        );
        let parsed = read(&config_path);
        assert!(parsed.config.rss_feeds.is_empty());
        assert_eq!(
            parsed.config.image.sources.len(),
            1,
            "移出辅助清单 must leave image.sources alone"
        );
    }

    /// The card editor writes `organizer.groups`; the daemon reads it back
    /// through the normal config parser, so the two must agree on the shape.
    #[test]
    fn desktop_groups_save_roundtrips_through_the_real_parser() {
        use nvdesk_core::config::DesktopGroupKind;

        let tmp = tempdir().expect("tempdir");
        let config_path = tmp.path().join("nvdesk.hcl");
        let mut root: hcl::Value = hcl::from_str(r#"renderer = "image""#).expect("parse");
        let organizer = ensure_object(&mut root, "organizer").expect("organizer object");
        let rows = vec![
            DesktopGroupRow {
                title: "项目".into(),
                kind: 1,
                extensions: " .PSD, ai ".into(),
                color: 1,
                include: "我的项目, 报告.docx".into(),
                enabled: true,
            },
            DesktopGroupRow {
                title: "目录".into(),
                kind: 0,
                extensions: "".into(),
                color: 0,
                include: "".into(),
                enabled: true,
            },
            DesktopGroupRow {
                title: "杂物".into(),
                kind: 2,
                extensions: "".into(),
                color: 6,
                include: "".into(),
                enabled: false,
            },
        ];
        save_desktop_groups(organizer, &rows);
        std::fs::write(&config_path, hcl::to_string(&root).expect("serialize"))
            .expect("write config");

        let parsed = nvdesk_core::config::parse_from_str_with_warnings(
            &std::fs::read_to_string(&config_path).expect("read config"),
            &config_path,
        )
        .expect("parse config");
        let groups = &parsed.config.organizer.groups;
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].title, "项目");
        assert_eq!(groups[0].kind, DesktopGroupKind::Ext);
        assert_eq!(groups[0].extensions, vec!["psd".to_string(), "ai".to_string()]);
        assert_eq!(groups[0].color, Some([0x7F, 0xB4, 0xFF]));
        assert_eq!(groups[0].include, vec!["我的项目".to_string(), "报告.docx".to_string()]);
        assert_eq!(groups[1].kind, DesktopGroupKind::Dirs);
        assert!(groups[1].extensions.is_empty());
        assert_eq!(groups[2].kind, DesktopGroupKind::Other);
        assert_eq!(groups[2].color, Some([0xC9, 0xCE, 0xD6]));
        assert!(!groups[2].enabled);
    }

    #[test]
    fn source_rows_describe_each_entry_and_point_at_it() {
        let tmp = tempdir().expect("tempdir");
        let config_path = tmp.path().join("nvdesk.hcl");
        std::fs::write(
            &config_path,
            r#"
image = {
  sources = [
    { type = "directory", path = "Pictures" },
    { type = "rss", url = "https://example.com/a.xml", maxItems = 20 },
    { type = "nonsense" }
  ]
}
"#,
        )
        .expect("seed config");

        let root = read_root(&config_path).expect("root");
        let rows = sources_of(&root)
            .iter()
            .map(source_row_of)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].kind.as_str(), "目录");
        assert_eq!(rows[0].address.as_str(), "Pictures");
        assert!(rows[0].detail.as_str().contains("递归"), "got {}", rows[0].detail);
        assert_eq!(rows[1].kind.as_str(), "RSS");
        assert_eq!(rows[1].address.as_str(), "https://example.com/a.xml");
        assert_eq!(rows[1].detail.as_str(), "最多 20 项");
        assert_eq!(rows[2].kind.as_str(), "未知");
        assert!(rows[2].detail.as_str().contains("nonsense"));

        // Relative local paths resolve against the config file, remote rows hand
        // back their url, and a row the app cannot use opens nothing at all.
        assert_eq!(
            source_target_at(&config_path, 0).expect("directory target"),
            SourceTarget::LocalPath(config_path.parent().expect("parent").join("Pictures"))
        );
        assert_eq!(
            source_target_at(&config_path, 1).expect("rss target"),
            SourceTarget::Web("https://example.com/a.xml".to_string())
        );
        assert_eq!(
            source_target_at(&config_path, 2).expect("unknown target"),
            SourceTarget::Unknown
        );
        assert_eq!(
            source_target_at(&config_path, 9).expect("missing row"),
            SourceTarget::Unknown
        );
    }
}
