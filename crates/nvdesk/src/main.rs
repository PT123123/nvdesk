#![cfg_attr(windows, windows_subsystem = "windows")]

//! The nvdesk daemon: the long-lived backend. Tray, scheduler, image sources,
//! rotation and the wallpaper backends live here; the main window runs in the
//! `nvdesk-ui` process, spawned on demand (see `nvdesk_core::ipc`). None of the
//! UI stack is linked into this binary.

use anyhow::Context;
use std::collections::{HashMap, HashSet};
#[cfg(not(target_os = "macos"))]
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

use dirs as nvdesk_core_dirs;
use nvdesk_core::cache::CacheManager;
use nvdesk_core::config::{
    load_from_path_with_warnings, ConfigWarning, RendererMode, ShaderConfig,
};
use nvdesk_core::errors::Result;
use nvdesk_core::installer::{SquirrelEvent, StartupRegistrationStatus};
use nvdesk_core::renderer::{RendererEvent, ShaderRenderer};
use nvdesk_core::rotation::RotationManager;
use nvdesk_core::scheduler::{Scheduler, SchedulerEvent};
use nvdesk_core::slots::SlotStore;
use nvdesk_core::sources::{
    build_sources, ImageCandidate, ImageSource, Origin, RemoteCacheIndex, SourceKind,
};
use nvdesk_core::state::{PersistedState, StateStore};
use nvdesk_core::tray::{format_config_duration, SessionStats, TrayEvent};
use nvdesk_core::updater::{RestartContext, UpdateTrigger, UpdaterEvent, UpdaterStatus};

// The Windows-only sampler/formatter modules live in the `nvdesk` library
// crate so the criterion benches can exercise the real code paths.
#[cfg(windows)]
use nvdesk::{proc_snapshot, video_playlist, widget_formatters};
#[cfg(windows)]
use widget_formatters::{
    battery_line, calendar_date_line, calendar_month_grid, countdown_line, disk_lines,
    format_uptime, network_counters, network_line,
};
#[cfg(all(windows, test))]
use widget_formatters::{days_from_civil, first_weekday_of_month};

/// Mouse actions sent up from the desktop card chrome (boxbg worker thread).
#[derive(Debug, Clone)]
enum DesktopCardEvent {
    Rearrange,
    HideCards,
    MoveCard(String, i32, i32),
    /// A file dragged between cards (virtual mode): `label` joins `target`;
    /// `None` clears any explicit assignment (drop on 未归类 / desktop).
    MoveItem {
        label: String,
        target: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveMode {
    Image,
    Shader,
    /// The nvdesk C++ engine owns the desktop (video wallpaper + widgets).
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReloadRendererAction {
    KeepImageMode,
    KeepCurrentShader,
    StartShader(ShaderConfig),
    ApplyShaderConfig(ShaderConfig),
    StopShader,
    /// Video mode already active — re-push widget/media config.
    KeepVideoMode,
    StartVideo,
    StopVideo,
}

/// Daemon-side handle for the C++ `wallpaper-engine.exe` process.
///
/// One process owns the desktop window at a time (report route B): while the
/// video renderer is active, nvdesk's own shader/image renderers must not
/// attach. `stop()` unhooks the engine but the process stays resident so a
/// later `start()` re-hooks quickly.
#[cfg(windows)]
struct VideoRenderer {
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    /// Overlay session: the engine paints only the widget layers, the
    /// shell renderer keeps the wallpaper.
    overlay: bool,
    /// Mute state and volume (permille) currently applied to the engine.
    /// The playlist needs them when it swaps the media file, because
    /// `NV_SET_MEDIA` carries both. Atomics so a settings reload can
    /// update them through `&self`.
    muted: std::sync::atomic::AtomicBool,
    volume: std::sync::atomic::AtomicU32,
    /// Overlay effect id (NV_EFFECT_*) + drift speed (permille) for the still
    /// wallpaper. The playlist swaps the media file without a config reload,
    /// so the effect state has to travel with the renderer.
    effect: std::sync::atomic::AtomicU32,
    effect_speed: std::sync::atomic::AtomicU32,
    lyrics_options: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::lyrics::LyricsOptions>>,
    lyrics_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    weather_state: std::sync::Arc<std::sync::Mutex<WeatherState>>,
    weather_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Stock ticker service (Eastmoney quotes → NV_TEXT_FEED).
    stocks_state: std::sync::Arc<std::sync::Mutex<StocksState>>,
    stocks_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Combined sysmon/note/organizer service state (reloaded on apply_config).
    services_state: std::sync::Arc<std::sync::Mutex<ServicesState>>,
    widget_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Raised-desktop (24H2+/25H2) wallpaper covers the desktop icons: the
    /// shell hides them while it runs and restores them on stop.
    icons_prev_visible: std::sync::Arc<std::sync::atomic::AtomicBool>,
    icons_hidden_by_us: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The engine mounted on the raised topology this session (menu armed).
    raised_run: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Shuts down the input-latency monitor when the renderer stops.
    input_monitor_shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Blocks until the engine reports its first presented frame (media or demo
/// fallback). Returns false on timeout; callers then leave the desktop icons
/// alone instead of hiding them behind a possibly-black band.
#[cfg(windows)]
fn wait_for_first_frame(
    engine: &std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(stats) = engine
            .lock()
            .expect("nvdesk engine lock poisoned")
            .query_stats()
        {
            if stats.frames > 0 {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

#[cfg(windows)]
impl VideoRenderer {
    fn push_engine_config(
        engine: &std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
        config: &nvdesk_core::config::NvdeskConfig,
        overlay: bool,
    ) -> Result<()> {
        use nvdesk_bridge::abi::{
            NvCmd, NV_SET_MEDIA, NV_SET_MEDIA_FLAGS_CLOUDS, NV_SET_MEDIA_FLAGS_OVERLAY,
            NV_WIDGET_CLOCK, NV_WIDGET_LYRICS,
        };
        let mut engine = engine.lock().expect("nvdesk engine lock poisoned");
        engine.ensure_running()?;
        engine.send(
            &widget_upsert(
                NV_WIDGET_CLOCK,
                config.clock.enabled,
                config.clock.align.to_nv(),
                config.clock.font_scale,
                config.clock.monitor,
            ),
            false,
        )?;
        engine.send(
            &widget_upsert(
                NV_WIDGET_LYRICS,
                config.lyrics.enabled,
                config.lyrics.align.to_nv(),
                config.lyrics.font_scale,
                config.lyrics.monitor,
            ),
            false,
        )?;
        let mut cmd = NvCmd::new(NV_SET_MEDIA).with_path(config.video.path.to_string_lossy());
        cmd.a[1] = config.video.muted as i32;
        cmd.a[2] = config.video.volume as i32;
        // The still wallpaper keeps the picture static and drifts the cloud
        // layer over it (flags bit2); a[3] carries the drift speed.
        if config.video.effect == nvdesk_core::config::VideoEffect::Clouds {
            cmd.flags |= NV_SET_MEDIA_FLAGS_CLOUDS;
            cmd.a[3] = config.video.effect_speed as i32;
        }
        if overlay {
            // Overlay session: no media at all. The engine stays mounted and
            // paints ONLY its widget layers, on top of the wallpaper the
            // shell renderer owns (image/shader mode).
            cmd.path = [0u16; 2048];
            cmd.flags |= NV_SET_MEDIA_FLAGS_OVERLAY;
        } else if config.video.sources.is_empty() {
            // Still-wallpaper media mode: each display rotates its own slot,
            // so there is no single whole-desktop source to set here. Clear
            // every slot; the rotation loop fills them right after start.
            cmd = NvCmd::new(nvdesk_bridge::abi::NV_SET_MEDIA_SLOT);
            cmd.monitor = 0;
        } else if config.video.path.as_os_str().is_empty() {
            // Empty path + DEMO flag = the configured "demo gradient" mode
            // (README semantics); empty path WITHOUT the flag means detach.
            cmd.flags |= nvdesk_bridge::abi::NV_SET_MEDIA_FLAGS_DEMO;
        }
        engine.send(&cmd, false)?;
        Ok(())
    }

    fn start(config: &nvdesk_core::config::NvdeskConfig) -> Result<Self> {
        Self::start_with(config, false)
    }

    /// Overlay session: the engine owns no wallpaper, only the desktop widget
    /// layers (clock, stocks, weather, sysmon, note). Used by the image and
    /// shader renderers, which own the wallpaper themselves.
    fn start_overlay(config: &nvdesk_core::config::NvdeskConfig) -> Result<Self> {
        Self::start_with(config, true)
    }

    fn start_with(config: &nvdesk_core::config::NvdeskConfig, overlay: bool) -> Result<Self> {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let engine = Arc::new(Mutex::new(nvdesk_bridge::engine_client::EngineClient::new()));
        {
            let mut e = engine.lock().expect("nvdesk engine lock poisoned");
            e.ensure_running()?;
            // Raised-desktop (24H2+/25H2) gate, BEFORE any media is pushed:
            // the only composing render slot there costs ~50ms of quantized
            // input latency and blanks some screenshot tools (measured; ADR
            // 0001). Without the experimental opt-in, video mode refuses and
            // the caller falls back to image mode.
            //
            // The overlay session is exempt: it paints no wallpaper, so the
            // desktop widgets work in every renderer mode.
            let stats = e.query_stats()?;
            if !overlay
                && stats.topology == nvdesk_bridge::abi::NV_TOPOLOGY_LAYERED
                && !config.video.force_raised_render
            {
                return Err(anyhow::anyhow!(
                    "25H2 raised desktop: video render slot unavailable (input latency + capture breakage measured). \
                     Set video.force_raised_render = true to override."
                ));
            }
        }

        Self::push_engine_config(&engine, config, overlay)?;

        let lyrics_options = Arc::new(Mutex::new(nvdesk_bridge::lyrics::LyricsOptions {
            enabled: config.lyrics.enabled,
            offset_ms: config.lyrics.offset_ms,
        }));
        let lyrics_cancel = Arc::new(AtomicBool::new(false));
        let http = nvdesk_core::sources::rss::shared_client().clone();
        nvdesk_bridge::lyrics::spawn_service(
            http,
            engine.clone(),
            lyrics_options.clone(),
            lyrics_cancel.clone(),
        );

        let weather_state = Arc::new(Mutex::new(WeatherState::from_config(config)));
        let weather_cancel = Arc::new(AtomicBool::new(false));
        spawn_weather_service(
            engine.clone(),
            weather_state.clone(),
            weather_cancel.clone(),
        );

        let stocks_state = Arc::new(Mutex::new(StocksState::from_config(config)));
        let stocks_cancel = Arc::new(AtomicBool::new(false));
        spawn_stocks_service(engine.clone(), stocks_state.clone(), stocks_cancel.clone());

        // Opt-in diagnostic only: the probe moves the system cursor, which
        // makes the pointer pop up over fullscreen games. Never run it unless
        // NVDESK_INPUT_PROBE is explicitly set.
        let input_monitor_shutdown = Arc::new(AtomicBool::new(false));
        if std::env::var_os("NVDESK_INPUT_PROBE").is_some() {
            nvdesk_bridge::input_probe::spawn_input_monitor(
                std::time::Duration::from_secs(5),
                30.0,
                input_monitor_shutdown.clone(),
            );
        }

        // Raised-desktop wallpaper covers the desktop icons: hide them while
        // it runs and restore the previous visibility on stop. The nvdesk
        // desktop right-click menu is armed for the same window of time
        // (independent of the icon hide — icons may already be hidden from a
        // previous session that was killed without restoring).
        let icons_prev_visible = Arc::new(AtomicBool::new(false));
        let icons_hidden_by_us = Arc::new(AtomicBool::new(false));
        let raised_run = Arc::new(AtomicBool::new(false));
        // Bind the Result first: `match engine.lock()...query_stats()` would
        // hold the guard through the whole match body, and the arm below
        // re-locks the same mutex inside wait_for_first_frame (deadlock).
        // The engine has just been spawned and mounts asynchronously: the very
        // first stats query usually still reports topology NONE, which used to
        // skip the whole icon-hide path for the session. Poll briefly for the
        // layered topology instead of sampling it once.
        let mut startup_stats = engine
            .lock()
            .expect("nvdesk engine lock poisoned")
            .query_stats();
        if !overlay {
            // Measured boot-to-mount here: ~2 s, sometimes more; 6 s of polling
            // costs nothing because this runs once per session.
            for _ in 0..40 {
                let layered = matches!(
                    &startup_stats,
                    Ok(stats) if stats.topology == nvdesk_bridge::abi::NV_TOPOLOGY_LAYERED
                );
                if layered {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
                startup_stats = engine
                    .lock()
                    .expect("nvdesk engine lock poisoned")
                    .query_stats();
            }
        }
        match startup_stats {
            Ok(stats) if stats.topology == nvdesk_bridge::abi::NV_TOPOLOGY_LAYERED && !overlay => {
                raised_run.store(true, std::sync::atomic::Ordering::Relaxed);
                let was_visible = nvdesk_bridge::icons::icons_visible();
                icons_prev_visible.store(was_visible, std::sync::atomic::Ordering::Relaxed);
                // Only hide the icons once the engine actually presents a
                // frame. If decoding fails (or the media never opens), the
                // engine falls back to the demo gradient — hiding icons
                // before that point was how a "whole desktop is black and
                // empty" state became possible.
                if !wait_for_first_frame(&engine, std::time::Duration::from_secs(4)) {
                    warn!("engine presented no frame within 4s; desktop icons stay visible");
                } else if was_visible && nvdesk_bridge::icons::set_icons_visible(false).is_ok() {
                    icons_hidden_by_us.store(true, std::sync::atomic::Ordering::Relaxed);
                    info!("desktop icons hidden for the raised-desktop wallpaper");
                }
            }
            Ok(stats) if overlay => {
                // Overlay: the band is transparent, so the shell's wallpaper
                // and the desktop icons stay exactly where they are.
                info!(
                    topology = stats.topology,
                    "overlay session started (widgets only)"
                );
            }
            Ok(stats) => {
                info!(
                    topology = stats.topology,
                    "raised-desktop icon hide skipped (not layered)"
                );
            }
            Err(error) => {
                warn!(error = %error, "stats query failed; raised-desktop icon hide skipped");
            }
        }

        // Organizer (桌面格子) is INDEPENDENT of video mode now: it arranges
        // real desktop icons and paints panel backgrounds on a wallpaper-level
        // window (see apply_organizer). The widget services here cover the
        // sysmon/note text slots only.
        let services_state = Arc::new(Mutex::new(ServicesState::from_config(config)));
        let widget_cancel = Arc::new(AtomicBool::new(false));
        spawn_widget_services(
            engine.clone(),
            services_state.clone(),
            widget_cancel.clone(),
        );

        if overlay {
            info!("overlay session started (engine hooked, widgets only)");
        } else {
            info!("video renderer started (engine hooked)");
        }
        Ok(Self {
            engine,
            overlay,
            muted: std::sync::atomic::AtomicBool::new(config.video.muted),
            volume: std::sync::atomic::AtomicU32::new(config.video.volume),
            effect: std::sync::atomic::AtomicU32::new(effect_id(config.video.effect)),
            effect_speed: std::sync::atomic::AtomicU32::new(config.video.effect_speed),
            lyrics_options,
            lyrics_cancel,
            weather_state,
            weather_cancel,
            stocks_state,
            stocks_cancel,
            services_state,
            widget_cancel,
            icons_prev_visible,
            icons_hidden_by_us,
            raised_run,
            input_monitor_shutdown,
        })
    }

    fn apply_config(&self, config: &nvdesk_core::config::NvdeskConfig) -> Result<()> {
        Self::push_engine_config(&self.engine, config, self.overlay)?;
        self.muted
            .store(config.video.muted, std::sync::atomic::Ordering::Relaxed);
        self.volume
            .store(config.video.volume, std::sync::atomic::Ordering::Relaxed);
        self.effect.store(
            effect_id(config.video.effect),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.effect_speed.store(
            config.video.effect_speed,
            std::sync::atomic::Ordering::Relaxed,
        );
        {
            let mut options = self.lyrics_options.lock().expect("lyrics options lock");
            options.enabled = config.lyrics.enabled;
            options.offset_ms = config.lyrics.offset_ms;
        }
        *self.weather_state.lock().expect("weather state lock") = WeatherState::from_config(config);
        *self.stocks_state.lock().expect("stocks state lock") = StocksState::from_config(config);
        *self.services_state.lock().expect("services state lock") =
            ServicesState::from_config(config);
        Ok(())
    }

    /// Unhook the desktop but keep the engine resident for fast re-entry.
    fn stop(&mut self, reason: &str) {
        use nvdesk_bridge::abi::{NvCmd, NV_SET_MEDIA};
        {
            let mut engine = self.engine.lock().expect("nvdesk engine lock poisoned");
            if let Err(error) = engine.send(&NvCmd::new(NV_SET_MEDIA).with_path(""), false) {
                warn!(error = %error, "engine hide command failed during stop");
            }
        }
        self.lyrics_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.weather_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.stocks_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.widget_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.input_monitor_shutdown
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if self
            .raised_run
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            // The wallpaper covered the icons this whole session — bring them
            // back regardless of who hid them (us or a killed predecessor).
            if let Err(error) = nvdesk_bridge::icons::set_icons_visible(true) {
                warn!(error = %error, "failed to restore desktop icons on stop");
            } else {
                info!("desktop icons restored");
            }
        }
        let _ = &self.icons_prev_visible;
        let _ = &self.icons_hidden_by_us;
        if self.overlay {
            info!(reason, "overlay session stopped (engine idle, resident)");
        } else {
            info!(reason, "video renderer stopped (engine idle, resident)");
        }
    }

    /// Make sure the engine process is really gone.
    ///
    /// `EngineClient` lives in an `Arc` that the lyrics / weather / stocks
    /// services also hold, so dropping the renderer does NOT drop the client
    /// — its `Drop` impl (which sends `NV_EXIT`) usually never runs. Without
    /// this the engine outlives the daemon: it keeps the desktop band
    /// mounted and keeps painting the widget cards, which is exactly the
    /// "the tray icon is gone but the desktop still shows nvdesk" state.
    fn terminate_engine(&mut self) {
        let mut engine = self.engine.lock().expect("nvdesk engine lock poisoned");
        engine.shutdown();
    }
}

/// Shared state of the weather text widget (written by config reloads,
/// read by the service thread).
#[cfg(windows)]
#[derive(Debug, Clone)]
struct WeatherState {
    enabled: bool,
    align: i32,
    font_scale: u32,
    monitor: u32,
    location: String,
    refresh_min: u64,
}

#[cfg(windows)]
impl WeatherState {
    fn from_config(config: &nvdesk_core::config::NvdeskConfig) -> Self {
        Self {
            enabled: config.weather.enabled,
            align: config.weather.align.to_nv(),
            font_scale: config.weather.font_scale,
            monitor: config.weather.monitor,
            location: config.weather.location.clone(),
            refresh_min: config.weather.refresh_min,
        }
    }
}

/// Weather → NV_TEXT_FEED service (Open-Meteo, no API key). One dedicated OS
/// thread with a small current-thread runtime for the async fetches; the
/// engine keeps rendering whatever strings arrive.
#[cfg(windows)]
fn spawn_weather_service(
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    state: std::sync::Arc<std::sync::Mutex<WeatherState>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nvdesk-weather".into())
        .spawn(move || run_weather_service(engine, state, cancel))
        .expect("spawn weather thread")
}

#[cfg(windows)]
fn run_weather_service(
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    state: std::sync::Arc<std::sync::Mutex<WeatherState>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use nvdesk_bridge::abi::{NvCmd, NV_TEXT_FEED};
    use nvdesk_core::weather::{format_weather, WeatherFetcher};
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            warn!(%error, "weather thread: tokio runtime failed");
            return;
        }
    };
    // The shared client carries the user's proxy; the fetcher falls back to a
    // direct connection for hosts that don't need it (Open-Meteo doesn't).
    let fetcher = WeatherFetcher::new(nvdesk_core::sources::rss::shared_client().clone());

    let mut last_payload: Option<String> = None;
    let mut upsert_left: u32 = 0; // re-upsert periodically (engine restarts lose widget state)
    let mut last_upsert: Option<(bool, i32, u32, u32)> = None;
    let mut place: Option<nvdesk_core::weather::GeoPlace> = None;
    let mut geocoded_location = String::new();
    let mut last_geocode_try = Instant::now() - Duration::from_secs(3600);
    let mut next_fetch_at = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            info!("weather service cancelled; exiting thread");
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
        let cfg = state.lock().expect("weather state lock").clone();
        if !cfg.enabled {
            last_upsert = Some((false, cfg.align, cfg.font_scale, cfg.monitor));
            if last_payload.take().is_some() {
                // Widget was switched off: wipe what is on screen. Address the
                // text slot explicitly — leaving a[] at zero only reaches it via
                // the engine's clamp fallback.
                if let Ok(mut e) = engine.lock() {
                    let feed = NvCmd::new(NV_TEXT_FEED)
                        .with_a([nvdesk_bridge::abi::NV_WIDGET_WEATHER, 0, 0, 0])
                        .with_path("");
                    let _ = e.send(&feed, false);
                }
            }
            continue;
        }

        // Re-upsert on config change (align/font/monitor/enabled) and every
        // ~60s (2s cadence × 30) so an engine restart cannot leave it hidden.
        let style = (cfg.enabled, cfg.align, cfg.font_scale, cfg.monitor);
        if upsert_left == 0 || last_upsert.as_ref() != Some(&style) {
            upsert_left = 30;
            last_upsert = Some(style);
            if let Ok(mut e) = engine.lock() {
                let _ = e.send(
                    &widget_upsert(
                        nvdesk_bridge::abi::NV_WIDGET_WEATHER,
                        true,
                        cfg.align,
                        cfg.font_scale,
                        cfg.monitor,
                    ),
                    false,
                );
            }
        }
        upsert_left = upsert_left.saturating_sub(1);

        // Resolve the city (re-resolves on location change, retries ≤ 1/min).
        let need_geocode = geocoded_location != cfg.location
            || (place.is_none() && last_geocode_try.elapsed() >= Duration::from_secs(60));
        if need_geocode {
            last_geocode_try = Instant::now();
            geocoded_location = cfg.location.clone();
            next_fetch_at = Instant::now();
            match rt.block_on(fetcher.geocode(&cfg.location)) {
                Ok(p) => {
                    info!(city = %p.name, "weather location resolved");
                    place = Some(p);
                }
                Err(error) => {
                    warn!(%error, location = %cfg.location, "weather geocode failed");
                    place = None;
                }
            }
        }

        if Instant::now() < next_fetch_at {
            continue;
        }
        let Some(p) = place.clone() else {
            next_fetch_at = Instant::now() + Duration::from_secs(60);
            continue;
        };

        match rt.block_on(fetcher.current(&p)) {
            Ok(weather) => {
                let text = format_weather(&p.name, &weather);
                if last_payload.as_deref() != Some(text.as_str()) {
                    if let Ok(mut e) = engine.lock() {
                        // Address the weather slot explicitly — leaving a[] at
                        // zero would land the text in slot 0 via the engine's
                        // clamp fallback (the bug the disabled path avoids).
                        let feed = NvCmd::new(NV_TEXT_FEED)
                            .with_a([nvdesk_bridge::abi::NV_WIDGET_WEATHER, 0, 0, 0])
                            .with_path(&text);
                        let _ = e.send(&feed, false);
                    }
                    last_payload = Some(text);
                }
                next_fetch_at = Instant::now() + Duration::from_secs(cfg.refresh_min.max(5) * 60);
            }
            Err(error) => {
                warn!(%error, "weather fetch failed; retrying in 2 min");
                next_fetch_at = Instant::now() + Duration::from_secs(120);
            }
        }
    }
}

#[cfg(windows)]
fn widget_upsert(
    kind: i32,
    enabled: bool,
    align: i32,
    font_scale: u32,
    monitor: u32,
) -> nvdesk_bridge::abi::NvCmd {
    let mut cmd = nvdesk_bridge::abi::NvCmd::new(nvdesk_bridge::abi::NV_WIDGET_UPSERT);
    cmd.a[0] = kind;
    cmd.a[1] = enabled as i32;
    cmd.a[2] = align;
    cmd.monitor = monitor;
    cmd.rgba = font_scale;
    cmd
}

/// Shared state of the stock ticker widget (written by config reloads, read by
/// the service thread).
#[cfg(windows)]
#[derive(Debug, Clone)]
struct StocksState {
    enabled: bool,
    align: i32,
    font_scale: u32,
    monitor: u32,
    /// Comma-separated symbol list (`1.000001,600519,usAAPL`).
    symbols: String,
    refresh_sec: u64,
}

#[cfg(windows)]
impl StocksState {
    fn from_config(config: &nvdesk_core::config::NvdeskConfig) -> Self {
        Self {
            enabled: config.stocks.enabled,
            align: config.stocks.align.to_nv(),
            font_scale: config.stocks.font_scale,
            monitor: config.stocks.monitor,
            symbols: config.stocks.value.clone(),
            refresh_sec: config.stocks.refresh_sec,
        }
    }
}

/// Stock quotes → NV_TEXT_FEED (Eastmoney push2, no API key). One dedicated OS
/// thread with a small current-thread runtime for the async fetches; the
/// engine keeps rendering whatever strings arrive.
#[cfg(windows)]
fn spawn_stocks_service(
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    state: std::sync::Arc<std::sync::Mutex<StocksState>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nvdesk-stocks".into())
        .spawn(move || run_stocks_service(engine, state, cancel))
        .expect("spawn stocks thread")
}

#[cfg(windows)]
fn run_stocks_service(
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    state: std::sync::Arc<std::sync::Mutex<StocksState>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use nvdesk_bridge::abi::{NvCmd, NV_TEXT_FEED, NV_WIDGET_STOCKS};
    use nvdesk_core::stocks::{format_quotes, parse_symbols, QuoteFetcher};
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            warn!(%error, "stocks thread: tokio runtime failed");
            return;
        }
    };
    let fetcher = QuoteFetcher::new(nvdesk_core::sources::rss::shared_client().clone());

    let mut last_payload: Option<String> = None;
    let mut upsert_left: u32 = 0;
    let mut last_upsert: Option<(bool, i32, u32, u32)> = None;
    let mut next_fetch_at = Instant::now();
    // The floor keeps a 1-second refresh setting from hammering the endpoint.
    const MIN_FETCH_GAP_SEC: u64 = 10;

    loop {
        if cancel.load(Ordering::Relaxed) {
            info!("stocks service cancelled; exiting thread");
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
        let cfg = state.lock().expect("stocks state lock").clone();
        if !cfg.enabled {
            last_upsert = Some((false, cfg.align, cfg.font_scale, cfg.monitor));
            if last_payload.take().is_some() {
                if let Ok(mut e) = engine.lock() {
                    let feed = NvCmd::new(NV_TEXT_FEED).with_a([NV_WIDGET_STOCKS, 0, 0, 0]);
                    let _ = e.send(&feed, false);
                }
            }
            continue;
        }

        // Re-upsert on config change and every ~60s: the engine forgets widget
        // state when it restarts, and style edits must land immediately.
        let style = (cfg.enabled, cfg.align, cfg.font_scale, cfg.monitor);
        if upsert_left == 0 || last_upsert.as_ref() != Some(&style) {
            upsert_left = 30;
            last_upsert = Some(style);
            if let Ok(mut e) = engine.lock() {
                let _ = e.send(
                    &widget_upsert(
                        NV_WIDGET_STOCKS,
                        true,
                        cfg.align,
                        cfg.font_scale,
                        cfg.monitor,
                    ),
                    false,
                );
            }
        }
        upsert_left = upsert_left.saturating_sub(1);

        if Instant::now() < next_fetch_at {
            continue;
        }
        let symbols = parse_symbols(&cfg.symbols);
        if symbols.is_empty() {
            next_fetch_at = Instant::now() + Duration::from_secs(60);
            continue;
        }

        match rt.block_on(fetcher.quotes(&symbols)) {
            Ok(quotes) => {
                if quotes.is_empty() {
                    warn!(symbols = %cfg.symbols, "stock feed returned no quotes");
                    next_fetch_at = Instant::now() + Duration::from_secs(60);
                    continue;
                }
                let text = format_quotes(&quotes);
                if last_payload.as_deref() != Some(text.as_str()) {
                    if let Ok(mut e) = engine.lock() {
                        let feed = NvCmd::new(NV_TEXT_FEED)
                            .with_a([NV_WIDGET_STOCKS, 0, 0, 0])
                            .with_path(&text);
                        let _ = e.send(&feed, false);
                    }
                    last_payload = Some(text);
                }
                next_fetch_at = Instant::now()
                    + Duration::from_secs(cfg.refresh_sec.clamp(MIN_FETCH_GAP_SEC, 3600));
            }
            Err(error) => {
                warn!(%error, "stock fetch failed; retrying in 2 min");
                next_fetch_at = Instant::now() + Duration::from_secs(120);
            }
        }
    }
}

// --- widget services: sysmon + note --------------------------------------------// (the organizer 桌面格子 is NOT here: it moves real desktop icons through
// icons.rs and paints panel backgrounds via boxbg — it is applied from the
// config path / tray toggle and watched by the monitor poll, see
// `apply_organizer` below.)

/// Shared state for the combined widget service (config reloads write it,
/// the service thread reads it).
#[cfg(windows)]
#[derive(Debug, Clone)]
struct ServicesState {
    sysmon: SysmonState,
    note: NoteState,
    /// Six additional local-data widgets, keyed by their engine kind constant.
    /// The tuple is (engine kind, config) so the service loop can drive all of
    /// them uniformly.
    extra: Vec<(i32, nvdesk_core::config::DesktopWidgetConfig)>,
}

#[cfg(windows)]
impl ServicesState {
    fn from_config(config: &nvdesk_core::config::NvdeskConfig) -> Self {
        use nvdesk_bridge::abi::{
            NV_WIDGET_BATTERY, NV_WIDGET_CALENDAR, NV_WIDGET_COUNTDOWN, NV_WIDGET_DISK,
            NV_WIDGET_NETWORK, NV_WIDGET_PROCTOP, NV_WIDGET_UPTIME,
        };
        Self {
            sysmon: SysmonState {
                enabled: config.sysmon.enabled,
                align: config.sysmon.align.to_nv(),
                font_scale: config.sysmon.font_scale,
                monitor: config.sysmon.monitor,
                refresh_sec: config.sysmon.refresh_sec,
            },
            note: NoteState {
                enabled: config.note.enabled && !config.note.text.trim().is_empty(),
                align: config.note.align.to_nv(),
                font_scale: config.note.font_scale,
                monitor: config.note.monitor,
                text: config.note.text.clone(),
            },
            extra: vec![
                (NV_WIDGET_CALENDAR, config.calendar.clone()),
                (NV_WIDGET_NETWORK, config.network.clone()),
                (NV_WIDGET_DISK, config.disk.clone()),
                (NV_WIDGET_UPTIME, config.uptime.clone()),
                (NV_WIDGET_COUNTDOWN, config.countdown.clone()),
                (NV_WIDGET_BATTERY, config.battery.clone()),
                (NV_WIDGET_PROCTOP, config.proctop.clone()),
            ],
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone)]
struct SysmonState {
    enabled: bool,
    align: i32,
    font_scale: u32,
    monitor: u32,
    refresh_sec: u64,
}

#[cfg(windows)]
#[derive(Debug, Clone)]
struct NoteState {
    enabled: bool,
    align: i32,
    font_scale: u32,
    monitor: u32,
    text: String,
}

#[cfg(windows)]
fn spawn_widget_services(
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    state: std::sync::Arc<std::sync::Mutex<ServicesState>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nvdesk-widgets".into())
        .spawn(move || run_widget_services(engine, state, cancel))
        .expect("spawn widget services thread")
}

#[cfg(windows)]
fn run_widget_services(
    engine: std::sync::Arc<std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>>,
    state: std::sync::Arc<std::sync::Mutex<ServicesState>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use nvdesk_bridge::abi::{NvCmd, NV_TEXT_FEED};
    use std::sync::atomic::Ordering;

    // One 1s tick drives all three duties; each duty keeps its own cadence.
    let mut tick: u64 = 0;
    let mut sysmon_tick: u64 = 0;
    let mut last_sysmon_payload: Option<String> = None;
    let mut last_note_text: Option<String> = None;
    let mut last_sysmon_upsert: Option<(bool, i32, u32, u32)> = None;
    let mut last_note_upsert: Option<(bool, i32, u32, u32)> = None;
    let mut sysmon_sampler = SysmonSampler::new();

    // Per-widget runtime for the six additional local widgets, keyed by their
    // engine kind. `entry(kind).or_insert_with` keeps this decoupled from the
    // exact order of `ServicesState::extra`.
    use std::collections::HashMap;
    let mut extra_runtime: HashMap<i32, ExtraWidgetRuntime> = HashMap::new();
    // Network needs a cumulative-counter baseline to compute a rate.
    let mut net_prev: Option<(u64, u64)> = network_counters();
    let mut net_prev_time = std::time::Instant::now();
    // Process-top needs a prior snapshot to diff CPU times; first tick is warm-up.
    let mut proctop_sampler = proc_snapshot::ProcTopSampler::new();

    loop {
        if cancel.load(Ordering::Relaxed) {
            info!("widget services cancelled; exiting thread");
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
        tick += 1;
        let cfg = state.lock().expect("services state lock").clone();

        // --- CPU / RAM monitor (slot NV_WIDGET_SYSMON) ---------------------
        if !cfg.sysmon.enabled {
            if last_sysmon_payload.take().is_some() {
                if let Ok(mut e) = engine.lock() {
                    let feed = NvCmd::new(NV_TEXT_FEED).with_a([
                        nvdesk_bridge::abi::NV_WIDGET_SYSMON,
                        0,
                        0,
                        0,
                    ]);
                    let _ = e.send(&feed, false);
                }
            }
            sysmon_tick = 0;
        } else if sysmon_tick == 0 || sysmon_tick >= cfg.sysmon.refresh_sec.max(1) {
            sysmon_tick = 0;
            let upsert = (
                cfg.sysmon.enabled,
                cfg.sysmon.align,
                cfg.sysmon.font_scale,
                cfg.sysmon.monitor,
            );
            if last_sysmon_upsert.as_ref() != Some(&upsert) {
                last_sysmon_upsert = Some(upsert);
                if let Ok(mut e) = engine.lock() {
                    let _ = e.send(
                        &widget_upsert(
                            nvdesk_bridge::abi::NV_WIDGET_SYSMON,
                            true,
                            cfg.sysmon.align,
                            cfg.sysmon.font_scale,
                            cfg.sysmon.monitor,
                        ),
                        false,
                    );
                }
            }
            if let Some(text) = sysmon_sampler.sample() {
                if last_sysmon_payload.as_deref() != Some(text.as_str()) {
                    if let Ok(mut e) = engine.lock() {
                        let feed = NvCmd::new(NV_TEXT_FEED)
                            .with_a([nvdesk_bridge::abi::NV_WIDGET_SYSMON, 0, 0, 0])
                            .with_path(&text);
                        let _ = e.send(&feed, false);
                    }
                    last_sysmon_payload = Some(text);
                }
            }
        }
        sysmon_tick += 1;

        // --- sticky note (slot NV_WIDGET_NOTE): static, re-assert every 15s
        if tick % 15 == 0 || last_note_text.is_none() {
            let upsert = (
                cfg.note.enabled,
                cfg.note.align,
                cfg.note.font_scale,
                cfg.note.monitor,
            );
            if last_note_upsert.as_ref() != Some(&upsert) || tick % 15 == 0 {
                if let Ok(mut e) = engine.lock() {
                    let _ = e.send(
                        &widget_upsert(
                            nvdesk_bridge::abi::NV_WIDGET_NOTE,
                            cfg.note.enabled,
                            cfg.note.align,
                            cfg.note.font_scale,
                            cfg.note.monitor,
                        ),
                        false,
                    );
                }
            }
            last_note_upsert = Some(upsert);
            let feed_text = if cfg.note.enabled {
                cfg.note.text.clone()
            } else {
                String::new()
            };
            if last_note_text.as_deref() != Some(feed_text.as_str()) || tick % 15 == 0 {
                if let Ok(mut e) = engine.lock() {
                    let feed = NvCmd::new(NV_TEXT_FEED)
                        .with_a([nvdesk_bridge::abi::NV_WIDGET_NOTE, 0, 0, 0])
                        .with_path(&feed_text);
                    let _ = e.send(&feed, false);
                }
                last_note_text = Some(feed_text);
            }
        }

        // --- six additional local widgets ---------------------------------
        // Driven uniformly: refresh cadence per widget, text fed only on
        // change. Disabled widgets get a single clear feed then go idle.
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        let mut now_st = SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now_st) };

        // Network counters are sampled every tick so the rate baseline stays
        // fresh even when the widget's own refresh interval is longer.
        let net_curr = network_counters();
        let net_elapsed = net_prev_time.elapsed().as_secs_f64();
        if let Some(c) = net_curr {
            net_prev = Some(c);
            net_prev_time = std::time::Instant::now();
        }
        let net_elapsed = net_elapsed.max(0.0);

        for (kind, wcfg) in &cfg.extra {
            let rt = extra_runtime
                .entry(*kind)
                .or_insert_with(ExtraWidgetRuntime::new);
            // `new()` starts at u64::MAX so the first tick samples immediately;
            // saturate instead of wrapping (debug builds panic on overflow).
            rt.tick = rt.tick.saturating_add(1);

            let upsert = (
                wcfg.enabled,
                wcfg.align.to_nv(),
                wcfg.font_scale,
                wcfg.monitor,
            );
            // Re-assert periodically so an engine restart doesn't leave a
            // widget invisible (same pattern as sysmon/note).
            let upsert_due = rt.last_upsert.as_ref() != Some(&upsert) || tick % 30 == 0;
            if upsert_due {
                if let Ok(mut e) = engine.lock() {
                    let _ = e.send(
                        &widget_upsert(*kind, wcfg.enabled, upsert.1, upsert.2, upsert.3),
                        false,
                    );
                }
                rt.last_upsert = Some(upsert);
            }

            if !wcfg.enabled {
                if rt.last_payload.take().is_some() {
                    if let Ok(mut e) = engine.lock() {
                        let feed = NvCmd::new(NV_TEXT_FEED).with_a([*kind, 0, 0, 0]);
                        let _ = e.send(&feed, false);
                    }
                }
                if *kind == nvdesk_bridge::abi::NV_WIDGET_PROCTOP {
                    proctop_sampler.reset();
                }
                continue;
            }

            let interval = wcfg.refresh_sec.max(1);
            if rt.tick < interval && rt.last_payload.is_some() {
                continue;
            }
            rt.tick = 0;

            let text = match *kind {
                nvdesk_bridge::abi::NV_WIDGET_CALENDAR => {
                    if wcfg.value.trim() == "date" {
                        Some(calendar_date_line(&now_st))
                    } else {
                        Some(calendar_month_grid(&now_st))
                    }
                }
                nvdesk_bridge::abi::NV_WIDGET_NETWORK => net_curr
                    .zip(net_prev)
                    .map(|(curr, prev)| network_line(curr, prev, net_elapsed)),
                nvdesk_bridge::abi::NV_WIDGET_DISK => disk_lines(&wcfg.value),
                nvdesk_bridge::abi::NV_WIDGET_UPTIME => unsafe {
                    Some(format_uptime(
                        windows_sys::Win32::System::SystemInformation::GetTickCount64(),
                    ))
                },
                nvdesk_bridge::abi::NV_WIDGET_COUNTDOWN => {
                    Some(countdown_line(&wcfg.value, &now_st))
                }
                nvdesk_bridge::abi::NV_WIDGET_BATTERY => battery_line(),
                nvdesk_bridge::abi::NV_WIDGET_PROCTOP => {
                    // "auto" (or empty) asks for more rows than any portrait
                    // panel can show: the engine clips to the height that fits.
                    let raw = wcfg.value.trim();
                    let max_rows = if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
                        48
                    } else {
                        raw.parse::<usize>().unwrap_or(10).clamp(1, 64)
                    };
                    match proctop_sampler.sample(max_rows) {
                        Some((text, graphs)) => {
                            // Feed the chart history first so the card repaint
                            // triggered by the text below already has the data.
                            if let Ok(mut e) = engine.lock() {
                                let series = [
                                    (&graphs.cpu, graphs.levels[0], 0.0f64),
                                    (&graphs.mem, graphs.levels[1], 0.0),
                                    (&graphs.gpu, graphs.levels[2], 0.0),
                                    (&graphs.disk, graphs.levels[3], 0.0),
                                    (&graphs.vram, graphs.levels[4], graphs.vram_mb),
                                ];
                                for (idx, (values, level, value)) in series.iter().enumerate() {
                                    // An empty series tells the engine to drop
                                    // that row (GPU unsupported), so it never
                                    // shows a stale chart.
                                    let cmd = NvCmd::new(nvdesk_bridge::abi::NV_GRAPH_FEED)
                                        .with_a([
                                            idx as i32,
                                            values.len() as i32,
                                            *level,
                                            value.round() as i32,
                                        ])
                                        .with_values(values);
                                    let _ = e.send(&cmd, false);
                                }
                                // Ranking rows for the engine-painted table.
                                let count = graphs.rows.len().min(64);
                                for (i, r) in graphs.rows.iter().take(count).enumerate() {
                                    // path = "name\tpid\timage_path\tgpu_permille
                                    // \tgpu_dedicated_kb": the card's detail line,
                                    // context menu and the new GPU column need the
                                    // PID, the full image path and the per-process
                                    // GPU numbers; 0xffff marks "no data".
                                    const GPU_NA: i64 = 0xffff;
                                    let gpu_permille = r
                                        .gpu_pct
                                        .map(|v| (v * 10.0).round().clamp(0.0, 1000.0) as i64)
                                        .unwrap_or(GPU_NA);
                                    let gpu_kb = r
                                        .gpu_mem_mb
                                        .map(|v| (v * 1024.0).round().clamp(0.0, 8.0e9) as i64)
                                        .unwrap_or(GPU_NA);
                                    let row_path = format!(
                                        "{}\t{}\t{}\t{}\t{}",
                                        r.name, r.pid, r.image_path, gpu_permille, gpu_kb
                                    );
                                    let mut cmd = NvCmd::new(nvdesk_bridge::abi::NV_PROCTOP_ROW)
                                        .with_a([
                                            i as i32 | ((count as i32) << 8),
                                            r.category | (i32::from(r.hot) << 8),
                                            (r.cpu * 10.0).round().clamp(0.0, 1000.0) as i32,
                                            r.mem_mb.round().clamp(0.0, 4_000_000.0) as i32,
                                        ])
                                        .with_path(&row_path)
                                        .with_rgba(r.disk_kbps.round().clamp(0.0, 4e9) as u32)
                                        .with_reserved(
                                            (r.score * 10.0).round().clamp(0.0, 4e8) as u32
                                        );
                                    // Unused by this command otherwise: ship the
                                    // per-image thread / handle counts here.
                                    cmd.monitor = r.threads;
                                    cmd.flags = r.handles;
                                    let _ = e.send(&cmd, false);
                                }
                                if count == 0 {
                                    // No rows this tick: clear the table.
                                    let cmd = NvCmd::new(nvdesk_bridge::abi::NV_PROCTOP_ROW)
                                        .with_a([0, 0, 0, 0]);
                                    let _ = e.send(&cmd, false);
                                }
                                // Header strip: icons + gauges, no text lines.
                                let st = &graphs.stat;
                                let gpu = match st.gpu_pct {
                                    Some(v) => (v * 10.0).round().clamp(0.0, 1000.0) as u32,
                                    None => 0xffff,
                                };
                                let words = [
                                    st.procs,
                                    st.threads,
                                    st.handles,
                                    (st.cpu * 10.0).round().clamp(0.0, 1000.0) as u32,
                                    st.mem_used_mb.round() as u32,
                                    st.mem_total_mb.round() as u32,
                                    gpu,
                                    st.disk_kbps.round().min(4e9) as u32,
                                    st.net_in_kbps.round().min(4e9) as u32,
                                    st.net_out_kbps.round().min(4e9) as u32,
                                    (st.levels[0] as u32)
                                        | ((st.levels[1] as u32) << 4)
                                        | ((st.levels[2] as u32) << 8),
                                    // Extra system metrics (added after ABI 9;
                                    // older engines simply ignore the tail).
                                    st.disk_total_mb.min(4e9 as u64) as u32,
                                    st.disk_free_mb.min(4e9 as u64) as u32,
                                    st.commit_used_mb.min(4e9 as u64) as u32,
                                    st.commit_total_mb.min(4e9 as u64) as u32,
                                    st.uptime_sec.min(4e9 as u64) as u32,
                                ];
                                let cmd = NvCmd::new(nvdesk_bridge::abi::NV_PROCTOP_STAT)
                                    .with_words(&words);
                                let _ = e.send(&cmd, false);
                                // Per-core CPU load, chunked so even 128+ core
                                // machines fit one fixed-size NvCmd.
                                if graphs.core_load.is_empty() {
                                    let cmd = NvCmd::new(nvdesk_bridge::abi::NV_PROCTOP_CORES)
                                        .with_a([0, 0, 0, 0]);
                                    let _ = e.send(&cmd, false);
                                } else {
                                    for (chunk_index, chunk) in
                                        graphs.core_load.chunks(200).enumerate()
                                    {
                                        let words: Vec<u32> =
                                            chunk.iter().map(|v| u32::from(*v)).collect();
                                        let cmd = NvCmd::new(nvdesk_bridge::abi::NV_PROCTOP_CORES)
                                            .with_a([
                                                (chunk_index * 200) as i32,
                                                chunk.len() as i32,
                                                0,
                                                0,
                                            ])
                                            .with_words(&words);
                                        let _ = e.send(&cmd, false);
                                    }
                                }
                            }
                            Some(text)
                        }
                        None => None,
                    }
                }
                _ => None,
            };

            if let Some(text) = text {
                if rt.last_payload.as_deref() != Some(text.as_str()) || upsert_due {
                    if let Ok(mut e) = engine.lock() {
                        let feed = NvCmd::new(NV_TEXT_FEED)
                            .with_a([*kind, 0, 0, 0])
                            .with_path(&text);
                        let _ = e.send(&feed, false);
                    }
                    rt.last_payload = Some(text);
                }
            } else if rt.last_payload.take().is_some() {
                // Sampler produced no data (disk filter matches no volume,
                // no battery on a desktop, proctop query failed, network not
                // baselined yet). Wipe the stale text so the widget stops
                // showing the previous sample forever — same as the disabled
                // branch above.
                if let Ok(mut e) = engine.lock() {
                    let feed = NvCmd::new(NV_TEXT_FEED).with_a([*kind, 0, 0, 0]);
                    let _ = e.send(&feed, false);
                }
            }
        }
    }
}

/// System-wide CPU/RAM sampler. First `sample()` returns None (no baseline
/// yet); afterwards each call diffs GetSystemTimes against the previous one.
#[cfg(windows)]
struct SysmonSampler {
    last_idle: u64,
    last_kernel: u64,
}

#[cfg(windows)]
impl SysmonSampler {
    fn new() -> Self {
        Self {
            last_idle: 0,
            last_kernel: 0,
        }
    }

    fn sample(&mut self) -> Option<String> {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetSystemTimes;

        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        unsafe {
            if GetSystemTimes(&mut idle, &mut kernel, &mut user) == 0 {
                return None;
            }
        }
        let as_u64 =
            |ft: &FILETIME| -> u64 { (ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64 };
        let idle = as_u64(&idle);
        let kernel = as_u64(&kernel);

        let cpu = if self.last_kernel > 0 {
            let total = kernel - self.last_kernel;
            let busy = total.saturating_sub(idle - self.last_idle);
            if total > 0 {
                (busy as f32 / total as f32 * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u32
            } else {
                0
            }
        } else {
            // first call: no baseline, report without a CPU number
            self.last_idle = idle;
            self.last_kernel = kernel;
            return self.memory_line().map(|mem| mem);
        };
        self.last_idle = idle;
        self.last_kernel = kernel;

        let mem = self.memory_line()?;
        Some(format!("CPU {cpu}%  {mem}"))
    }

    fn memory_line(&self) -> Option<String> {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut ms = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut ms) } == 0 {
            return None;
        }
        let used_bytes = ms.ullTotalPhys.saturating_sub(ms.ullAvailPhys);
        let used_gb = used_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let total_gb = ms.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0);
        let pct = if ms.ullTotalPhys > 0 {
            ((used_bytes as f64 / ms.ullTotalPhys as f64 * 100.0).round() as u32).clamp(0, 100)
        } else {
            0
        };
        Some(format!("内存 {pct}%  {used_gb:.1}/{total_gb:.0} GB"))
    }
}

// --- additional local desktop widgets ----------------------------------------
// All six samplers are pure local data (no network, no external services).
// The service thread drives them on their own cadence and only pushes a
// NV_TEXT_FEED when the rendered string actually changes (zero idle traffic).

#[cfg(windows)]
struct ExtraWidgetRuntime {
    /// Seconds elapsed since this widget last sampled.
    tick: u64,
    /// Last pushed text (avoids redundant feeds).
    last_payload: Option<String>,
    /// Last (enabled, align, scale, monitor) pushed via NV_WIDGET_UPSERT.
    last_upsert: Option<(bool, i32, u32, u32)>,
}

#[cfg(windows)]
impl ExtraWidgetRuntime {
    fn new() -> Self {
        Self {
            tick: u64::MAX,
            last_payload: None,
            last_upsert: None,
        }
    }
}

// Widget text formatters now live in `widget_formatters` (imported above).

// Widget text formatters now live in `widget_formatters` (imported above).

#[cfg(windows)]
fn stop_engine_session(video: &mut Option<VideoRenderer>, reason: &str) {
    if let Some(renderer) = video.as_mut() {
        renderer.stop(reason);
    }
    *video = None;
}

/// Shut a session down AND take the engine process with it.
///
/// Used on the daemon's exit paths only: the desktop components belong to the
/// tray icon, so when the daemon goes away the engine has to go away too.
/// The mode-switch paths keep using `stop_engine_session`, where the engine
/// must survive for the next session.
#[cfg(windows)]
fn terminate_engine_session(video: &mut Option<VideoRenderer>, reason: &str) {
    if let Some(renderer) = video.as_mut() {
        renderer.stop(reason);
        renderer.terminate_engine();
    }
    *video = None;
}

/// Wait at most 2s for a blocking shutdown thread.
///
/// A stuck organizer / shell watchdog / playlist thread used to hold the
/// tray's Exit action forever. The process is terminating anyway, so leaving
/// a still-running thread behind is harmless — hanging the tray is not.
fn join_shutdown_thread(name: &str, handle: std::thread::JoinHandle<()>) {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        let _ = done_tx.send(());
    });
    if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
        warn!(
            thread = name,
            "shutdown thread did not stop within 2s; proceeding without it"
        );
    }
}

/// Fatal backstop for graceful shutdown: whatever wait point hangs, the
/// process must actually die after the user asks the tray to exit.
fn arm_exit_watchdog() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(6));
        warn!("graceful shutdown exceeded 6s; forcing process exit");
        std::process::exit(0);
    });
}

/// Hand a playlist decision to the engine.
///
/// The engine only ever plays one file, so switching clips is a plain
/// `NV_SET_MEDIA` with a new path — the engine re-opens the media in place
/// (`media_.open`), which is why the playlist needs no engine changes at
/// all.
///
/// The overlay session is deliberately skipped: it owns no wallpaper, and
/// pushing media into it would put a video behind the shell's own wallpaper.
#[cfg(windows)]
fn apply_playlist_action(
    action: video_playlist::PlaylistAction,
    video_renderer: &mut Option<VideoRenderer>,
    active_mode: ActiveMode,
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    config: &nvdesk_core::config::NvdeskConfig,
) {
    use nvdesk_bridge::abi::{NvCmd, NV_SET_MEDIA_SLOT};

    if active_mode != ActiveMode::Video {
        return;
    }
    let Some(renderer) = video_renderer.as_ref() else {
        return;
    };

    match action {
        video_playlist::PlaylistAction::Idle => {
            info!("video playlist has nothing to play; clearing every display slot");
            let mut cmd = NvCmd::new(NV_SET_MEDIA_SLOT);
            cmd.monitor = 0;
            if let Ok(mut engine) = renderer.engine.lock() {
                if let Err(error) = engine.send(&cmd, false) {
                    warn!(error = %error, "failed to clear the video wallpaper slots");
                }
            }
        }
        video_playlist::PlaylistAction::Play { monitor_key, path } => {
            // The playlist names the display by its stable id; the engine wants
            // the 1-based EnumDisplayMonitors index.
            let index = match backend.monitor_slots() {
                Ok(slots) => slots
                    .iter()
                    .find(|(key, _)| *key == monitor_key)
                    .map(|(_, index)| *index),
                Err(error) => {
                    warn!(error = %error, "failed to enumerate the displays");
                    None
                }
            };
            let Some(index) = index else {
                warn!(monitor = %monitor_key, "playlist display is gone");
                return;
            };
            let mut cmd = NvCmd::new(NV_SET_MEDIA_SLOT).with_path(path.to_string_lossy());
            cmd.monitor = index;
            cmd.a[1] = renderer.muted.load(std::sync::atomic::Ordering::Relaxed) as i32;
            cmd.a[2] = renderer.volume.load(std::sync::atomic::Ordering::Relaxed) as i32;
            // A still from the playlist must not become a dead frame: carry the
            // screen's overlay effect (per-screen override or global) and its
            // speed into the slot. Both are ignored for real video content.
            let effect_id = effect_id(effect_for_display(config, index));
            cmd.rgba = effect_id;
            if effect_id == nvdesk_bridge::abi::NV_EFFECT_CLOUDS {
                cmd.flags |= nvdesk_bridge::abi::NV_SET_MEDIA_FLAGS_CLOUDS;
            }
            if effect_id != nvdesk_bridge::abi::NV_EFFECT_NONE {
                cmd.a[3] = config.video.effect_speed.min(4000) as i32;
            }
            if let Ok(mut engine) = renderer.engine.lock() {
                if let Err(error) = engine.send(&cmd, false) {
                    warn!(error = %error, "failed to switch a display's video wallpaper");
                } else {
                    info!(monitor = %monitor_key, path = %path.display(), "video wallpaper switched");
                }
            }
        }
    }
}

/// Does the config ask for any desktop widget? The widgets live in the
/// engine's text layers, so without one there is no reason to keep the
/// engine mounted in overlay mode.
#[cfg(windows)]
fn desktop_widgets_enabled(config: &nvdesk_core::config::NvdeskConfig) -> bool {
    config.clock.enabled
        || config.lyrics.enabled
        || config.weather.enabled
        || config.stocks.enabled
        || config.sysmon.enabled
        || config.note.enabled
        || config.battery.enabled
        || config.calendar.enabled
        || config.countdown.enabled
        || config.disk.enabled
        || config.network.enabled
        || config.uptime.enabled
        || config.proctop.enabled
}

/// May the desktop engine run?
///
/// The engine paints the wallpaper band and the widget cards (资源热点, clock,
/// weather, ...). All of that is nvdesk furniture on somebody's desktop, and
/// the only way to control it is the tray icon — so the components follow the
/// tray: no tray icon, no desktop components.
#[cfg(windows)]
fn desktop_engine_allowed(tray_enabled: bool) -> bool {
    tray_enabled
}

/// Keep exactly ONE engine session alive: the video wallpaper when the video
/// renderer owns the desktop, otherwise the overlay session that carries the
/// desktop widgets. The two share one engine pipe, so they are exclusive.
#[cfg(windows)]
fn reconcile_engine_sessions(
    video: &mut Option<VideoRenderer>,
    overlay: &mut Option<VideoRenderer>,
    active_mode: ActiveMode,
    config: &nvdesk_core::config::NvdeskConfig,
    allow_engine: bool,
) {
    if !allow_engine {
        // No tray icon → no desktop components. The engine owns the widget
        // cards (资源热点, clock, weather, ...), so it must not run at all.
        if overlay.is_some() {
            stop_engine_session(overlay, "no tray icon: the desktop components stay off");
        }
        if video.is_some() {
            stop_engine_session(video, "no tray icon: the desktop components stay off");
        }
        return;
    }
    if active_mode == ActiveMode::Video {
        if overlay.is_some() {
            stop_engine_session(overlay, "video mode took over the engine");
        }
        return;
    }
    if desktop_widgets_enabled(config) {
        if video.is_some() {
            stop_engine_session(video, "left video mode for the overlay session");
        }
        match overlay.as_ref() {
            Some(session) => {
                if let Err(error) = session.apply_config(config) {
                    warn!(error = %error, "failed to apply the overlay session config");
                }
            }
            None => match VideoRenderer::start_overlay(config) {
                Ok(session) => {
                    *overlay = Some(session);
                    info!("overlay session started for the desktop widgets");
                }
                Err(error) => {
                    warn!(error = %error, "overlay session failed to start");
                }
            },
        }
    } else if overlay.is_some() {
        stop_engine_session(overlay, "every desktop widget is disabled");
    }
}

#[derive(Debug)]
struct CliOptions {
    config_path: PathBuf,
    tray_enabled: bool,
    debug_terminal: bool,
    print_version: bool,
    squirrel_event: Option<SquirrelEvent>,
}

#[cfg(not(target_os = "macos"))]
#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    // Per-monitor DPI awareness BEFORE any window/monitor query: the daemon
    // computes organizer-box layouts and hit-tests with GetCursorPos in the
    // same physical coordinate space the (PerMonitorV2) engine renders in.
    // Without this the OS virtualizes every coordinate by the system DPI and
    // the boxes land scaled away from their intended spot (measured: one
    // column off on a mixed-DPI multi-monitor setup).
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = env::args().skip(1).collect();
    let debug_requested = nvdesk_core::debug_capture::is_debug_requested(&args);
    let _debug_capture = if debug_requested {
        match nvdesk_core::debug_capture::DebugCapture::init() {
            Ok(capture) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "debug logging enabled: {}",
                    capture.path().display()
                );
                Some(capture)
            }
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "failed to initialize debug logging: {error:#}"
                );
                None
            }
        }
    } else {
        None
    };
    nvdesk_core::crash_ui::install_panic_hook(debug_requested);
    if let Err(error) = nvdesk_core::crash_capture::install() {
        let _ = writeln!(
            std::io::stderr(),
            "failed to initialize native crash capture: {error:#}"
        );
    }

    // Shell-menu worker mode: the native IContextMenu dance runs shell
    // extensions IN-PROCESS, and windows.storage.dll has proven it can AV
    // there (crash dump 2026-11-28) — an extension fault must take down only
    // this throwaway process, never the daemon. The boxbg worker spawns
    // `nvdesk.exe --shell-menu-worker <hwnd> <x> <y> <path>` and reads the
    // outcome from stdout.
    if args.len() == 5 && args[0] == "--shell-menu-worker" {
        let hwnd = args[1].parse::<isize>().unwrap_or(0);
        let x = args[2].parse::<i32>().unwrap_or(0);
        let y = args[3].parse::<i32>().unwrap_or(0);
        let path = std::path::PathBuf::from(&args[4]);
        let outcome = nvdesk_bridge::shell_menu::show_item_menu(
            hwnd as *mut core::ffi::c_void,
            &path,
            (x, y),
        );
        let tag = match outcome {
            nvdesk_bridge::shell_menu::ItemMenuOutcome::Invoked => "invoked",
            nvdesk_bridge::shell_menu::ItemMenuOutcome::Rename => "rename",
            nvdesk_bridge::shell_menu::ItemMenuOutcome::Dismissed => "dismissed",
        };
        println!("{tag}");
        std::process::exit(0);
    }

    if let Err(error) = run(args, debug_requested).await {
        let _ = writeln!(std::io::stderr(), "fatal error: {error:#}");
        nvdesk_core::crash_ui::show_fatal_error_dialog(&format!("{error:#}"));
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
fn main() {
    macos_app::run();
}

async fn run(args: Vec<String>, debug_requested: bool) -> Result<()> {
    write_startup_stage(debug_requested, "parse_cli_options");
    let options = parse_cli_options(&args)?;

    write_startup_stage(debug_requested, "handle_squirrel_event");
    let relaunch_args: Vec<String> = args
        .iter()
        .filter(|arg| SquirrelEvent::from_flag(arg).is_none())
        .cloned()
        .collect();
    let launched_from_squirrel_firstrun = options.squirrel_event == Some(SquirrelEvent::Firstrun);

    if nvdesk_core::installer::handle_squirrel_event(options.squirrel_event)? {
        return Ok(());
    }

    if !options.debug_terminal {
        ensure_debug_console(&options)?;
    }
    if options.print_version {
        print_version_banner();
        return Ok(());
    }

    let mut _single_instance_guard: Option<nvdesk_core::tray::SingleInstanceGuard> = None;
    #[cfg(target_os = "macos")]
    {
        _single_instance_guard = match nvdesk_core::tray::try_acquire_single_instance()? {
            Some(guard) => Some(guard),
            None => {
                let _ = writeln!(
                    std::io::stderr(),
                    "another nvdesk instance is already running; activating it"
                );
                macos_app::activate_existing_instance();
                return Ok(());
            }
        };
    }

    let config_path = options.config_path.clone();
    write_startup_stage(debug_requested, "ensure_config_exists");
    let created = ensure_config_exists(&config_path)?;

    write_startup_stage(debug_requested, "load_config");
    let loaded_config = load_from_path_with_warnings(&config_path)?;
    let mut config = loaded_config.config;
    write_startup_stage(debug_requested, "init_tracing");
    nvdesk_core::logging::init(&config.log_level);
    log_config_warnings(&loaded_config.warnings);
    // 桌面格子: real-icon arrangement is independent of the wallpaper mode —
    // applied eagerly here, on config reloads and from the tray toggle.
    apply_organizer_async(&config.organizer);
    write_startup_stage(debug_requested, "ensure_startup_registered");
    match nvdesk_core::installer::ensure_startup_registered() {
        Ok(StartupRegistrationStatus::SkippedNotInstalled) => {
            info!("startup registration check skipped: app is not running from a managed package install");
        }
        Ok(StartupRegistrationStatus::AlreadyRegistered) => {
            info!("startup registration already present");
        }
        Ok(StartupRegistrationStatus::RegisteredNow) => {
            info!("startup registration was missing and has been restored");
        }
        Ok(StartupRegistrationStatus::ApprovalRequired) => {
            warn!("login startup requires approval in System Settings");
        }
        Err(error) => {
            warn!(error = %error, "failed to enforce startup registration");
        }
    }
    write_startup_stage(debug_requested, "runtime_started");
    if created {
        info!(path = %config_path.display(), "created default config");
    }
    info!(path = %config_path.display(), "loaded config");

    // Must happen before the first remote request: the shared HTTP client is
    // memoized on first use and reads the proxy only once.
    nvdesk_core::sources::rss::configure_client_proxy(config.proxy.clone());

    let mut cache = Arc::new(CacheManager::new(&config)?);
    if let Err(error) = cache.cleanup() {
        warn!(error = %error, "cache cleanup failed");
    }

    let mut sources = build_sources(&config, cache.clone())?;
    let mut state_store = StateStore::new(config.state_file.clone());

    let persisted_state = match state_store.load() {
        Ok(state) => state,
        Err(error) => {
            warn!(error = %error, "failed to load state, starting fresh");
            PersistedState::default()
        }
    };
    let mut favorites: Vec<String> = persisted_state.favorites.clone();
    nvdesk_core::state::load_blocklist(&persisted_state.blocked_cache_keys);
    nvdesk_core::state::load_wallpaper_order(&persisted_state.wallpaper_order);
    nvdesk_core::state::load_usage(&persisted_state.wallpaper_usage);
    if !persisted_state.blocked_cache_keys.is_empty() {
        info!(
            count = persisted_state.blocked_cache_keys.len(),
            "restored deleted-wallpaper blocklist"
        );
    }
    nvdesk_core::state::load_monitor_profiles(&persisted_state.monitor_profiles);
    nvdesk_core::state::load_monitor_order(&persisted_state.monitor_order);
    if !persisted_state.monitor_order.is_empty() {
        info!(
            order = %persisted_state.monitor_order.join(" > "),
            "restored display order"
        );
    }
    if !persisted_state.monitor_profiles.is_empty() {
        info!(
            displays = persisted_state.monitor_profiles.len(),
            "restored per-display collections and switch history"
        );
    }

    let initial_candidates = refresh_all_sources(&mut sources).await?;
    let (mut local_images_count, mut remote_images_count) =
        count_images_by_origin(&initial_candidates);
    // Every display that follows collections rotates from its own queue;
    // displays the user never personalised keep sharing one pool.
    let mut slots = SlotStore::new();
    slots.rebuild_pools(initial_candidates);
    slots.restore_shared_queue(&persisted_state.remaining_queue, &persisted_state.shown_ids);
    slots.restore_slots(&persisted_state.slots);
    let mut updater_runtime =
        nvdesk_core::updater::initialize(&config.updater, relaunch_args.clone());
    let mut updater_event_rx = updater_runtime.take_event_receiver();
    let mut updater_restart_context = updater_runtime.restart_context();
    let mut updater_operation_in_progress = false;
    let mut restart_pending_on_next_switch = false;
    let mut startup_update_check_deadline = None;
    let mut updater_interval = updater_runtime.check_interval().map(|check_interval| {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + check_interval, check_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval
    });
    let initial_shader_name = if config.renderer == RendererMode::Shader {
        config
            .shader
            .as_ref()
            .map(|shader| shader.name.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let session_stats = Arc::new(SessionStats::new(
        format_config_duration(config.image.timer),
        format_config_duration(config.image.remote_update_timer),
        updater_runtime.status().label().to_string(),
        initial_shader_name,
    ));
    session_stats.set_total_images(local_images_count + remote_images_count);

    let (tray_event_tx, mut tray_event_rx) = tokio::sync::mpsc::unbounded_channel::<TrayEvent>();

    // Desktop-card mouse events (hover/click/drag) come from the boxbg worker
    // thread over a std channel. Bridge them into a tokio channel so the main
    // select loop can handle re-arrange / hide / card-move without blocking.
    let (_box_event_tx, mut box_event_rx) = {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<DesktopCardEvent>();
        #[cfg(windows)]
        {
            let (std_tx, std_rx) = std::sync::mpsc::channel::<nvdesk_bridge::boxbg::BoxEvent>();
            if let Err(error) = nvdesk_bridge::boxbg::set_event_sender(std_tx) {
                warn!(error = %error, "failed to register boxbg event sender");
            }
            let bridge_tx = tx.clone();
            std::thread::Builder::new()
                .name("nvdesk-boxevents".into())
                .spawn(move || {
                    while let Ok(ev) = std_rx.recv() {
                        let event = match ev {
                            nvdesk_bridge::boxbg::BoxEvent::Rearrange => {
                                DesktopCardEvent::Rearrange
                            }
                            nvdesk_bridge::boxbg::BoxEvent::HideCards => {
                                DesktopCardEvent::HideCards
                            }
                            nvdesk_bridge::boxbg::BoxEvent::MoveCard {
                                title,
                                dx_cells,
                                dy_cells,
                            } => DesktopCardEvent::MoveCard(title, dx_cells, dy_cells),
                            nvdesk_bridge::boxbg::BoxEvent::MoveItem { label, target } => {
                                DesktopCardEvent::MoveItem { label, target }
                            }
                        };
                        if bridge_tx.send(event).is_err() {
                            break;
                        }
                    }
                })
                .expect("spawn boxbg event bridge");
        }
        (tx, rx)
    };
    let mut _tray_controller: Option<nvdesk_core::tray::TrayController> = None;
    #[cfg(windows)]
    if options.tray_enabled {
        match nvdesk_core::tray::claim_single_instance()? {
            nvdesk_core::tray::ClaimOutcome::Primary(guard) => {
                _single_instance_guard = Some(guard);
            }
            nvdesk_core::tray::ClaimOutcome::AlreadyRunning { version } => {
                info!(
                    running_version = %version,
                    "a newer nvdesk instance is already running; exiting"
                );
                let _ = writeln!(
                    std::io::stderr(),
                    "nvdesk {version} is already running; this build stands down"
                );
                return Ok(());
            }
            nvdesk_core::tray::ClaimOutcome::ReplacedTimedOut => {
                warn!("the running instance did not release the single-instance lock in time; exiting");
                return Ok(());
            }
        }

        _tray_controller = Some(
            nvdesk_core::tray::spawn(
                config_path.clone(),
                tray_event_tx.clone(),
                session_stats.clone(),
            )
            .await?,
        );
        info!("tray mode enabled");
    }

    // The out-of-process main window (Windows): the daemon listens on an
    // ephemeral localhost port and spawns `--ui-worker` copies of itself when
    // the user asks for the window, so the Slint runtime's memory leaves with
    // the window instead of staying with the tray daemon. When the server or
    // the worker fails, the window falls back to opening in-process.
    #[cfg(windows)]
    let ui_ipc: Option<nvdesk_core::ipc::IpcEndpoint> = if options.tray_enabled {
        match nvdesk_core::ipc::start_server(tray_event_tx.clone()).await {
            Ok(endpoint) => {
                debug!(port = endpoint.port, token = %endpoint.token, "ui IPC endpoint ready");
                // Advertise it so `nvdesk-ui.exe` can open the picker/settings
                // window directly when the tray icon is not reachable.
                nvdesk_core::ipc::publish_endpoint(&endpoint);
                Some(endpoint)
            }
            Err(error) => {
                warn!(error = %error, "ui-worker IPC server failed to start; windows will open in-process");
                None
            }
        }
    } else {
        None
    };
    #[cfg(windows)]
    let mut ui_worker_handle: Option<nvdesk_core::ipc::WorkerHandle> = None;
    #[cfg(windows)]
    let mut ambient_screen_child: Option<std::process::Child> = None;

    #[cfg(target_os = "macos")]
    {
        if options.tray_enabled {
            _tray_controller = Some(
                nvdesk_core::tray::spawn(
                    config_path.clone(),
                    tray_event_tx.clone(),
                    session_stats.clone(),
                )
                .await?,
            );
            info!("macOS menu bar mode enabled");
        }
    }

    #[cfg(target_os = "linux")]
    {
        let session = linux_desktop::initialize(
            config_path.clone(),
            options.tray_enabled,
            tray_event_tx.clone(),
            session_stats.clone(),
        )
        .await?;
        if options.tray_enabled && session.desktop == linux_desktop::DesktopKind::Plasma {
            _tray_controller = Some(
                nvdesk_core::tray::spawn(
                    config_path.clone(),
                    tray_event_tx.clone(),
                    session_stats.clone(),
                )
                .await?,
            );
            info!("Plasma StatusNotifierItem tray enabled");
        }
    }

    let backend = nvdesk_core::wallpaper::default_backend();
    let mut last_image_id = persisted_state.last_image_id.clone();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut initial_image_applied = false;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let initial_image_applied = false;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if config.renderer == RendererMode::Shader {
        match try_switch_once(
            &mut slots,
            cache.as_ref(),
            &*backend,
            &Sink::Shell,
            &config,
            SwitchMode::CachedOnly,
            None,
        )
        .await?
        {
            Some(next_id) => {
                session_stats.inc_images_shown();
                last_image_id = Some(next_id);
                initial_image_applied = true;
                persist_state(&state_store, &slots, &favorites, last_image_id.clone())?;
                info!("prepared a persistent image fallback beneath the live shader");
            }
            None => {
                #[cfg(target_os = "macos")]
                return Err(anyhow::anyhow!(
                    "macOS shader mode requires at least one image for its crash-safe fallback"
                ));
                #[cfg(target_os = "linux")]
                warn!("no persistent image fallback was available beneath the Linux shader");
            }
        }
    }

    let mut renderer: Option<ShaderRenderer> = None;
    let mut renderer_event_rx: Option<tokio::sync::mpsc::UnboundedReceiver<RendererEvent>> = None;
    let mut active_mode = ActiveMode::Image;
    if config.renderer == RendererMode::Shader {
        if let Some(shader_config) = config.shader.clone() {
            let shader_name = shader_config.name.clone();
            match ShaderRenderer::start(shader_config) {
                Ok(mut shader_renderer) => {
                    renderer_event_rx = shader_renderer.take_event_receiver();
                    renderer = Some(shader_renderer);
                    active_mode = ActiveMode::Shader;
                    session_stats.set_shader_name(shader_name);
                    info!("shader renderer started");
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        "shader renderer startup failed, falling back to image mode"
                    );
                }
            }
        } else {
            warn!("renderer is set to shader but shader config is missing, using image mode");
        }
    }
    session_stats.set_shader_active(active_mode == ActiveMode::Shader);
    if active_mode != ActiveMode::Shader {
        session_stats.set_shader_name(String::new());
    }

    let mut video_renderer: Option<VideoRenderer> = None;
    if config.renderer == RendererMode::Video {
        if desktop_engine_allowed(options.tray_enabled) {
            match VideoRenderer::start(&config) {
                Ok(video) => {
                    video_renderer = Some(video);
                    active_mode = ActiveMode::Video;
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        "video renderer startup failed, falling back to image mode"
                    );
                }
            }
        } else {
            // The desktop engine is what draws the wallpaper band and the
            // widget cards. Without a tray icon there is no way to control
            // any of it, so the daemon stays headless instead of leaving
            // unattended nvdesk furniture on the desktop.
            info!("no tray icon: the desktop engine stays off (video wallpaper skipped)");
        }
    }

    // Video playlist: sources that feed the video wallpaper. The thread owns
    // the candidate pool and tells the main loop which file belongs on
    // screen; the main loop pushes that path to the engine.
    let playlist_state = video_playlist::new_state(&config);
    // Every attached display gets its own video queue.
    if let Ok(mut state) = playlist_state.lock() {
        state.monitors = nvdesk_core::wallpaper::monitor_keys_for(&*backend);
    }
    let (playlist_tx, playlist_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut playlist_rx: Option<
        tokio::sync::mpsc::UnboundedReceiver<video_playlist::PlaylistAction>,
    > = Some(playlist_rx);
    let playlist_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let playlist_thread = video_playlist::spawn(
        playlist_state.clone(),
        cache.clone(),
        playlist_cancel.clone(),
        playlist_tx,
    );

    // The desktop widgets (clock, stocks, weather, ...) live in the engine's
    // text layers, so they need the engine even when the shell renderer owns
    // the wallpaper. The overlay session mounts it without any media.
    let mut overlay_session: Option<VideoRenderer> = None;
    reconcile_engine_sessions(
        &mut video_renderer,
        &mut overlay_session,
        active_mode,
        &config,
        desktop_engine_allowed(options.tray_enabled),
    );

    if rotates_per_display(active_mode, &config) && !initial_image_applied {
        let sink = Sink::for_active_mode(active_mode, &video_renderer, &config);
        if let Some(next_id) = try_switch_once(
            &mut slots,
            cache.as_ref(),
            &*backend,
            &sink,
            &config,
            SwitchMode::CachedOnly,
            None,
        )
        .await?
        {
            session_stats.inc_images_shown();
            last_image_id = Some(next_id);
            persist_state(&state_store, &slots, &favorites, last_image_id.clone())?;
        }
    }

    let mut scheduler = Scheduler::new(config.image.remote_update_timer);
    arm_rotation_slots(&mut slots, backend.as_ref(), config.image.timer);
    let mut known_monitors = nvdesk_core::wallpaper::monitor_keys_for(&*backend);
    // Set after a successful slot re-push, cleared while the engine reports a
    // healthy set of slots (see `heal_engine_slots`).
    let mut last_slot_heal: Option<std::time::Instant> = None;
    let mut monitor_poll = tokio::time::interval(Duration::from_secs(2));
    monitor_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is immediate; wait for the first real poll instead.
    monitor_poll.tick().await;
    if updater_runtime.status() == UpdaterStatus::Idle {
        if launched_from_squirrel_firstrun {
            startup_update_check_deadline =
                Some(tokio::time::Instant::now() + Duration::from_secs(15));
            info!("delaying startup app update check because this is squirrel first run");
        } else if request_update_check(
            &updater_runtime,
            &mut updater_operation_in_progress,
            UpdateTrigger::Startup,
        ) {
            info!("startup app update check requested");
        }
    }
    info!("nvdesk is running");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("ctrl-c received, stopping nvdesk");
                arm_exit_watchdog();
                // Persist before any wait point: a forced exit must not lose state.
                if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                    warn!(error = %error, "failed to persist state during shutdown");
                }
                stop_renderer(&mut renderer, "ctrl-c shutdown").await;
                terminate_engine_session(&mut video_renderer, "ctrl-c shutdown");
                terminate_engine_session(&mut overlay_session, "ctrl-c shutdown");
                playlist_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(handle) = ORGANIZER_JOIN_HANDLE.lock().expect("organizer join-handle lock").take() {
                    join_shutdown_thread("organizer", handle);
                }
                if let Some(handle) = SHELL_WATCHDOG_JOIN_HANDLE.lock().expect("shell watchdog join-handle lock").take() {
                    join_shutdown_thread("shell watchdog", handle);
                }
                break;
            }
            playlist_action = async {
                if let Some(receiver) = playlist_rx.as_mut() {
                    receiver.recv().await
                } else {
                    std::future::pending::<Option<video_playlist::PlaylistAction>>().await
                }
            } => {
                if let Some(action) = playlist_action {
                    apply_playlist_action(action, &mut video_renderer, active_mode, backend.as_ref(), &config);
                }
            }
            _ = monitor_poll.tick() => {
                shell_watchdog_tick();
                organizer_watchdog_tick();
                heal_engine_slots(
                    active_mode,
                    &slots,
                    backend.as_ref(),
                    &video_renderer,
                    &config,
                    &mut last_slot_heal,
                );
                let current = nvdesk_core::wallpaper::monitor_keys_for(&*backend);
                if current != known_monitors {
                    info!(previous = ?known_monitors, current = ?current, "display topology changed; rematching wallpapers");
                    // A display that went away takes its queue and clock with it;
                    // a new one joins whatever group its collections give it.
                    for key in &known_monitors {
                        if !current.contains(key) {
                            slots.remove_display(key);
                        }
                    }
                    known_monitors = current;
                    arm_rotation_slots(&mut slots, backend.as_ref(), config.image.timer);
                    // A hot-plugged display gets its own video queue too.
                    if let Ok(mut state) = playlist_state.lock() {
                        state.monitors = nvdesk_core::wallpaper::monitor_keys_for(&*backend);
                    }
                    if active_mode == ActiveMode::Image {
                        match try_switch_once(
                            &mut slots,
                            cache.as_ref(),
                            &*backend,
                            &Sink::Shell,
                            &config,
                            SwitchMode::CachedOnly,
                            None,
                        ).await {
                            Ok(Some(next_id)) => {
                                session_stats.inc_images_shown();
                                last_image_id = Some(next_id);
                                if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                                    warn!(error = %error, "failed to persist state after display topology change");
                                }
                            }
                            Ok(None) => warn!("display topology changed but no cached wallpaper was available for rematching"),
                            Err(error) => warn!(error = %error, "failed to rematch wallpapers after display topology change"),
                        }
                    }
                }
            }
            _ = async {
                if let Some(deadline) = startup_update_check_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if startup_update_check_deadline.is_some() => {
                startup_update_check_deadline = None;
                if request_update_check(
                    &updater_runtime,
                    &mut updater_operation_in_progress,
                    UpdateTrigger::Startup,
                ) {
                    info!("delayed startup app update check requested");
                }
            }
            _ = async {
                if let Some(interval) = updater_interval.as_mut() {
                    interval.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if updater_interval.is_some() => {
                let _ = request_update_check(
                    &updater_runtime,
                    &mut updater_operation_in_progress,
                    UpdateTrigger::Periodic,
                );
            }
            updater_event = async {
                if let Some(receiver) = updater_event_rx.as_mut() {
                    receiver.recv().await
                } else {
                    std::future::pending::<Option<UpdaterEvent>>().await
                }
            }, if updater_event_rx.is_some() => {
                match updater_event {
                    Some(UpdaterEvent::Status(status)) => {
                        session_stats.set_app_update_status(status.label().to_string());
                        updater_operation_in_progress = updater_status_in_progress(status);
                    }
                    Some(UpdaterEvent::InstallReady) => {
                        restart_pending_on_next_switch = true;
                        if active_mode == ActiveMode::Shader
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &slots,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(
                                &mut renderer,
                                "update restart while shader mode is active",
                            )
                            .await;
                            break;
                        }
                    }
                    None => {
                        updater_event_rx = None;
                        updater_operation_in_progress = false;
                        session_stats.set_app_update_status(UpdaterStatus::Unsupported.label().to_string());
                    }
                }
            }
            renderer_event = async {
                if let Some(receiver) = renderer_event_rx.as_mut() {
                    receiver.recv().await
                } else {
                    std::future::pending::<Option<RendererEvent>>().await
                }
            } => {
                if let Some(renderer_event) = renderer_event {
                    match renderer_event {
                        RendererEvent::Ready => info!("shader renderer ready"),
                        RendererEvent::Running => info!("shader renderer running"),
                        RendererEvent::Stopped => info!("shader renderer stopped"),
                        RendererEvent::Fatal { message } => {
                            warn!(error = %message, "shader renderer failed, switching to image mode");
                            stop_renderer(&mut renderer, "shader fatal fallback").await;
                            renderer = None;
                            renderer_event_rx = None;
                            active_mode = ActiveMode::Image;
                            session_stats.set_shader_active(false);
                            session_stats.set_shader_name(String::new());
                            match try_switch_once(
                                &mut slots,
                                cache.as_ref(),
                                &*backend,
                                &Sink::Shell,
                                &config,
                                SwitchMode::CachedOnly,
                                None,
                            )
                            .await
                            {
                                Ok(Some(next_id)) => {
                                    session_stats.inc_images_shown();
                                    last_image_id = Some(next_id);
                                    if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                                        warn!(error = %error, "failed to persist state after shader fallback");
                                    }
                                }
                                Ok(None) => {
                                    #[cfg(target_os = "linux")]
                                    return Err(anyhow::anyhow!(
                                        "Linux shell renderer failed and no image was available for desktop fallback"
                                    ));
                                    #[cfg(not(target_os = "linux"))]
                                    warn!("shader fallback requested image mode but no image was available");
                                }
                                Err(error) => {
                                    return Err(error).context(
                                        "shader renderer failed and the Linux/Windows image fallback could not be applied",
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Some(box_event) = box_event_rx.recv() => {
                match box_event {
                    DesktopCardEvent::Rearrange => {
                        info!("card menu requested re-arrange");
                        // Clone the config OUT of the mutex first. The apply
                        // call re-locks ORGANIZER_CONFIG, and an `if let`
                        // scrutinee temporary (edition 2021) keeps the guard
                        // alive across the whole body — a guaranteed
                        // self-deadlock.
                        let current = ORGANIZER_CONFIG
                            .lock().expect("organizer config lock").clone();
                        if let Some(current) = current {
                            apply_organizer_async(&current);
                        }
                    }
                    DesktopCardEvent::HideCards => {
                        info!("card menu requested hide (restore icons)");
                        let had = ORGANIZER_CONFIG.lock().expect("organizer config lock").take();
                        if had.is_some() {
                            match set_hcl_section_enabled(&config_path, "organizer", false) {
                                Ok(()) => {
                                    // disable path restores the icons + hides the cards
                                    apply_organizer_async(&nvdesk_core::config::OrganizerConfig {
                                        enabled: false,
                                        ..Default::default()
                                    });
                                }
                                Err(error) => warn!(error = %error, "card menu hide failed to update config"),
                            }
                        }
                    }
                    DesktopCardEvent::MoveItem { label, target } => {
                        // "未归类" is the SYNTHETIC overflow card (no GroupSpec
                        // backs it) — a drop there means "clear my explicit
                        // assignment", not "persist an unresolvable override".
                        // A real user-configured card with that title stays a
                        // real target.
                        let synthetic = target.as_deref() == Some("未归类");
                        let has_real_card = ORGANIZER_CONFIG
                            .lock()
                            .expect("organizer config lock")
                            .as_ref()
                            .is_some_and(|config| {
                                config.groups.iter().any(|g| g.title == "未归类")
                            });
                        let target = if synthetic && !has_real_card { None } else { target };
                        match nvdesk_bridge::organizer::set_override(&label, target.as_deref()) {
                            Ok(()) => {
                                info!(
                                    label = %label,
                                    target = ?target,
                                    "card item regrouped"
                                );
                                let current = ORGANIZER_CONFIG
                                    .lock()
                                    .expect("organizer config lock")
                                    .clone();
                                if let Some(current) = current {
                                    apply_organizer_async(&current);
                                }
                            }
                            Err(error) => warn!(error = %error, "failed to persist item regroup"),
                        }
                    }
                    DesktopCardEvent::MoveCard(title, dx_cells, dy_cells) => {
                        match nvdesk_bridge::organizer::save_offset(&title, dx_cells, dy_cells) {
                            Ok(()) => {
                                info!(title = %title, dx = dx_cells, dy = dy_cells, "card moved");
                                // Same as the Rearrange arm: clone out of the
                                // mutex BEFORE applying. The old `if let`
                                // scrutinee kept the MutexGuard alive across
                                // apply_organizer_async — which re-locks the
                                // same mutex — so the box-event arm blocked
                                // forever on the first card drag: the offset
                                // was persisted, but arrange never ran, the
                                // icons stayed put and the glass snapped back.
                                let current = ORGANIZER_CONFIG
                                    .lock().expect("organizer config lock").clone();
                                if let Some(current) = current {
                                    apply_organizer_async(&current);
                                }
                            }
                            Err(error) => warn!(error = %error, "failed to persist card move"),
                        }
                    }
                }
            }
            tray_event = tray_event_rx.recv() => {
                match tray_event {
                    Some(TrayEvent::NextWallpaper) => {
                        if !rotates_per_display(active_mode, &config) {
                            warn!("下一张 ignored: this renderer owns the desktop");
                            continue;
                        }
                        let sink = Sink::for_active_mode(active_mode, &video_renderer, &config);
                        // Switch FIRST, from the in-memory pool and the files
                        // the prefetch pump already put on disk: the user is
                        // watching the desktop, and a directory rescan must not
                        // sit between the click and the wallpaper. The rescan
                        // runs right afterwards, so the next switch still sees
                        // fresh files.
                        match try_switch_once(
                            &mut slots,
                            cache.as_ref(),
                            &*backend,
                            &sink,
                            &config,
                            SwitchMode::CachedOnly,
                            None,
                        )
                        .await
                        {
                            Ok(Some(next_id)) => {
                                session_stats.inc_images_shown();
                                session_stats.inc_manual_skips();
                                last_image_id = Some(next_id);
                                if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                                    warn!(error = %error, "failed to persist state after tray wallpaper switch");
                                }
                            }
                            Ok(None) => warn!("tray requested switch but no image available"),
                            Err(error) => warn!(error = %error, "tray-requested wallpaper switch failed"),
                        }
                        // Refresh local sources AFTER the visible switch; this
                        // keeps the pool current for the next one without
                        // adding a directory walk to the click's latency.
                        match refresh_local_sources(&mut sources).await {
                            Ok(updated) => {
                                let (next_local_count, _) = count_images_by_origin(&updated);
                                local_images_count = next_local_count;
                                session_stats
                                    .set_total_images(local_images_count + remote_images_count);
                                let merged = merge_with_existing_remote_candidates(
                                    &slots.rss_candidates(),
                                    updated,
                                );
                                slots.rebuild_pools(merged);
                                info!(pool_size = slots.pool_size(), "local refresh complete after tray switch");
                            }
                            Err(error) => warn!(error = %error, "local refresh failed after tray switch"),
                        }
                        if restart_pending_on_next_switch
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &slots,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(&mut renderer, "restart after tray wallpaper switch").await;
                            break;
                        }
                    }
                    Some(TrayEvent::ReloadSettings) => {
                        info!("tray requested settings reload");

                        let loaded_config = match load_from_path_with_warnings(&config_path) {
                            Ok(loaded_config) => loaded_config,
                            Err(error) => {
                                warn!(error = %error, "failed to reload config; keeping current runtime settings");
                                continue;
                            }
                        };
                        log_config_warnings(&loaded_config.warnings);
                        let new_config = loaded_config.config;

                        let new_cache = match CacheManager::new(&new_config) {
                            Ok(new_cache) => Arc::new(new_cache),
                            Err(error) => {
                                warn!(error = %error, "failed to initialize cache from reloaded config; keeping current runtime settings");
                                continue;
                            }
                        };
                        if let Err(error) = new_cache.cleanup() {
                            warn!(error = %error, "cache cleanup failed after settings reload");
                        }

                        let mut new_sources = match build_sources(&new_config, new_cache.clone()) {
                            Ok(new_sources) => new_sources,
                            Err(error) => {
                                warn!(error = %error, "failed to build sources from reloaded config; keeping current runtime settings");
                                continue;
                            }
                        };

                        let refreshed_candidates = match refresh_all_sources(&mut new_sources).await {
                            Ok(candidates) => candidates,
                            Err(error) => {
                                warn!(error = %error, "failed to refresh sources after settings reload; keeping current runtime settings");
                                continue;
                            }
                        };

                        let (next_local_count, next_remote_count) =
                            count_images_by_origin(&refreshed_candidates);
                        // Keep every queue cursor across the reload: rebuild all
                        // pools from the refreshed candidates, then put each
                        // group's saved cursor back.
                        let preserved_state = slots.export_state();
                        slots.rebuild_pools(refreshed_candidates);
                        slots.restore_shared_queue(
                            &preserved_state.remaining_queue,
                            &preserved_state.shown_ids,
                        );
                        slots.restore_slots(&preserved_state.slots);

                        let current_shader_config = config.shader.clone();
                        let renderer_action = determine_reload_renderer_action(
                            active_mode,
                            renderer.is_some(),
                            current_shader_config.as_ref(),
                            &new_config,
                        );

                        config = new_config;
                        apply_organizer_async(&config.organizer);
                        cache = new_cache;
                        sources = new_sources;
                        // The playlist reads its source list from shared
                        // state, so a settings reload reaches it without
                        // restarting the thread.
                        let mut reloaded =
                            video_playlist::PlaylistState::from_config(&config);
                        reloaded.monitors = nvdesk_core::wallpaper::monitor_keys_for(&*backend);
                        *playlist_state.lock().expect("playlist state lock") = reloaded;
                        spawn_remote_prefetch(
                            slots.all_candidates(),
                            &cache,
                            config.image.format,
                            config.image.jpeg_quality,
                            0,
                        );
                        state_store = StateStore::new(config.state_file.clone());
                        scheduler = Scheduler::new(config.image.remote_update_timer);
                        arm_rotation_slots(&mut slots, backend.as_ref(), config.image.timer);
                        local_images_count = next_local_count;
                        remote_images_count = next_remote_count;
                        session_stats.set_total_images(local_images_count + remote_images_count);
                        session_stats.set_timer_display(format_config_duration(config.image.timer));
                        session_stats.set_remote_update_timer_display(format_config_duration(
                            config.image.remote_update_timer,
                        ));
                        nvdesk_core::logging::set_level(&config.log_level);

                        updater_runtime = nvdesk_core::updater::initialize(&config.updater, relaunch_args.clone());
                        updater_event_rx = updater_runtime.take_event_receiver();
                        updater_restart_context = updater_runtime.restart_context();
                        updater_operation_in_progress = false;
                        startup_update_check_deadline = None;
                        updater_interval = updater_runtime.check_interval().map(|check_interval| {
                            let mut interval = tokio::time::interval_at(
                                tokio::time::Instant::now() + check_interval,
                                check_interval,
                            );
                            interval
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            interval
                        });
                        session_stats
                            .set_app_update_status(updater_runtime.status().label().to_string());
                        if updater_runtime.status() == UpdaterStatus::Idle {
                            let _ = request_update_check(
                                &updater_runtime,
                                &mut updater_operation_in_progress,
                                UpdateTrigger::Startup,
                            );
                        }

                        match renderer_action {
                            ReloadRendererAction::KeepImageMode => {
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());
                            }
                            ReloadRendererAction::KeepCurrentShader => {
                                if config.shader.is_none() {
                                    config.shader = current_shader_config.clone();
                                    warn!("reloaded config omitted shader settings while shader mode is active; keeping current shader runtime");
                                }
                                session_stats.set_shader_active(true);
                                session_stats.set_shader_name(
                                    config
                                        .shader
                                        .as_ref()
                                        .map(|shader| shader.name.clone())
                                        .unwrap_or_default(),
                                );
                                info!("settings reload left live shader configuration unchanged");
                            }
                            ReloadRendererAction::StopShader => {
                                stop_renderer(&mut renderer, "settings reload switched runtime to image mode").await;
                                renderer = None;
                                renderer_event_rx = None;
                                active_mode = ActiveMode::Image;
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());
                                info!("settings reload switched runtime to image mode");
                            }
                            ReloadRendererAction::StartShader(shader_config) => {
                                stop_renderer(&mut renderer, "settings reload restarting shader mode").await;
                                stop_engine_session(&mut video_renderer, "settings reload switched to shader mode");
                                renderer = None;
                                renderer_event_rx = None;
                                active_mode = ActiveMode::Image;
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());

                                let shader_name = shader_config.name.clone();
                                match ShaderRenderer::start(shader_config) {
                                    Ok(mut new_renderer) => {
                                        renderer_event_rx = new_renderer.take_event_receiver();
                                        renderer = Some(new_renderer);
                                        active_mode = ActiveMode::Shader;
                                        session_stats.set_shader_active(true);
                                        session_stats.set_shader_name(shader_name);
                                        info!("settings reload switched runtime to shader mode");
                                    }
                                    Err(error) => {
                                        warn!(error = %error, "failed to start shader mode from reloaded settings");
                                    }
                                }
                            }
                            ReloadRendererAction::ApplyShaderConfig(shader_config) => {
                                let shader_name = shader_config.name.clone();
                                match renderer.as_ref() {
                                    Some(renderer) => match renderer.apply_config(shader_config).await {
                                        Ok(()) => {
                                            active_mode = ActiveMode::Shader;
                                            session_stats.set_shader_active(true);
                                            session_stats.set_shader_name(shader_name);
                                            info!("settings reload updated live shader configuration");
                                        }
                                        Err(error) => {
                                            config.shader = current_shader_config.clone();
                                            session_stats.set_shader_active(true);
                                            session_stats.set_shader_name(
                                                current_shader_config
                                                    .as_ref()
                                                    .map(|shader| shader.name.clone())
                                                    .unwrap_or_default(),
                                            );
                                            warn!(error = %error, "failed to apply reloaded shader settings; keeping current shader runtime");
                                        }
                                    },
                                    None => {
                                        warn!("shader reload requested a live config update but no renderer was active; attempting a fresh shader start");
                                        if let Some(shader_config) = config.shader.clone() {
                                            let shader_name = shader_config.name.clone();
                                            match ShaderRenderer::start(shader_config) {
                                                Ok(mut new_renderer) => {
                                                    renderer_event_rx = new_renderer.take_event_receiver();
                                                    renderer = Some(new_renderer);
                                                    active_mode = ActiveMode::Shader;
                                                    session_stats.set_shader_active(true);
                                                    session_stats.set_shader_name(shader_name);
                                                    info!("settings reload recovered shader mode with a fresh renderer start");
                                                }
                                                Err(error) => {
                                                    active_mode = ActiveMode::Image;
                                                    session_stats.set_shader_active(false);
                                                    session_stats.set_shader_name(String::new());
                                                    warn!(error = %error, "failed to recover shader mode after missing renderer during settings reload");
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            ReloadRendererAction::KeepVideoMode => {
                                if active_mode == ActiveMode::Video {
                                    if let Err(error) = video_renderer
                                        .as_ref()
                                        .map(|video| video.apply_config(&config))
                                        .unwrap_or(Err(anyhow::anyhow!("video renderer missing")))
                                    {
                                        warn!(error = %error, "failed to re-apply video config; stopping video mode");
                                        stop_engine_session(&mut video_renderer, "video apply failed");
                                        active_mode = ActiveMode::Image;
                                    }
                                }
                            }
                            ReloadRendererAction::StartVideo => {
                                stop_renderer(&mut renderer, "settings reload switched to video mode").await;
                                renderer = None;
                                renderer_event_rx = None;
                                stop_engine_session(&mut video_renderer, "settings reload restarting video mode");
                                // The video session owns the engine pipe; the
                                // overlay session has to let go of it first.
                                stop_engine_session(&mut overlay_session, "settings reload switched to video mode");
                                active_mode = ActiveMode::Image;
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());
                                if !desktop_engine_allowed(options.tray_enabled) {
                                    info!("no tray icon: the desktop engine stays off (video wallpaper skipped)");
                                } else {
                                    match VideoRenderer::start(&config) {
                                        Ok(video) => {
                                            video_renderer = Some(video);
                                            active_mode = ActiveMode::Video;
                                            info!("settings reload switched runtime to video mode");
                                        }
                                        Err(error) => {
                                            warn!(error = %error, "failed to start video mode from reloaded settings");
                                        }
                                    }
                                }
                            }                            ReloadRendererAction::StopVideo => {
                                stop_engine_session(&mut video_renderer, "settings reload switched runtime to image mode");
                                active_mode = ActiveMode::Image;
                                info!("settings reload switched runtime to image mode");
                            }
                        }

                        // The desktop widgets follow the renderer: they live
                        // in the engine, which the video session owns when the
                        // video renderer is active.
                        reconcile_engine_sessions(
                            &mut video_renderer,
                            &mut overlay_session,
                            active_mode,
                            &config,
                            desktop_engine_allowed(options.tray_enabled),
                        );

                        if active_mode == ActiveMode::Image {
                            match try_switch_once(
                                &mut slots,
                                cache.as_ref(),
                                &*backend,
                                &Sink::Shell,
                                &config,
                                SwitchMode::CachedOnly,
                                None,
                            )
                            .await
                            {
                                Ok(Some(next_id)) => {
                                    session_stats.inc_images_shown();
                                    last_image_id = Some(next_id);
                                }
                                Ok(None) => warn!("settings reload kept image mode but no image was available"),
                                Err(error) => warn!(error = %error, "failed to apply wallpaper after settings reload"),
                            }
                        }

                        if restart_pending_on_next_switch
                            && active_mode == ActiveMode::Shader
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &slots,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(&mut renderer, "restart after settings reload").await;
                            break;
                        }

                        if let Err(error) =
                            persist_state(&state_store, &slots, &favorites, last_image_id.clone())
                        {
                            warn!(error = %error, "failed to persist state after settings reload");
                        }
                        info!("settings reload complete");
                    }
                    Some(TrayEvent::CheckForUpdates) => {
                        let _ = request_update_check(
                            &updater_runtime,
                            &mut updater_operation_in_progress,
                            UpdateTrigger::Manual,
                        );
                    }
                    Some(TrayEvent::OpenSettings) | Some(TrayEvent::OpenWallpaperPicker) => {
                        #[cfg(windows)]
                        open_main_window(
                            &mut ui_worker_handle,
                            ui_ipc.as_ref(),
                            &config_path,
                        );
                        #[cfg(not(windows))]
                        if let Err(error) = nvdesk_core::tray::open_settings(&config_path) {
                            warn!(error = %error, path = %config_path.display(), "failed to open settings");
                        }
                    }
                    #[cfg(windows)]
                    Some(TrayEvent::ToggleAmbientScreen) => {
                        open_ambient_screen(&mut ambient_screen_child);
                    }
                    Some(TrayEvent::ApplyWallpaper(path)) => {
                        if !rotates_per_display(active_mode, &config) {
                            warn!("picked wallpaper ignored: this renderer owns the desktop");
                            continue;
                        }
                        if !path.is_file() {
                            warn!(path = %path.display(), "picked wallpaper no longer exists");
                            continue;
                        }
                        match apply_manual_wallpaper(
                            active_mode,
                            &path,
                            None,
                            backend.as_ref(),
                            &video_renderer,
                            &mut slots,
                            &config,
                        ) {
                            Ok(()) => {
                                info!(path = %path.display(), "picked wallpaper applied to every display");
                                nvdesk_core::state::record_wallpaper_use(&path);
                                session_stats.inc_images_shown();
                                last_image_id = Some(path.to_string_lossy().into_owned());
                                if let Err(error) = persist_state(
                                    &state_store,
                                    &slots,
                                    &favorites,
                                    last_image_id.clone(),
                                ) {
                                    warn!(error = %error, "failed to persist state after picked wallpaper");
                                }
                            }
                            Err(error) => warn!(
                                error = %error,
                                path = %path.display(),
                                "failed to apply picked wallpaper"
                            ),
                        }
                    }
                    Some(TrayEvent::ApplyWallpaperToMonitor(path, monitor_key)) => {
                        if !rotates_per_display(active_mode, &config) {
                            warn!("picked wallpaper ignored: this renderer owns the desktop");
                            continue;
                        }
                        if !path.is_file() {
                            warn!(path = %path.display(), "picked wallpaper no longer exists");
                            continue;
                        }
                        match apply_manual_wallpaper(
                            active_mode,
                            &path,
                            Some(&monitor_key),
                            backend.as_ref(),
                            &video_renderer,
                            &mut slots,
                            &config,
                        ) {
                            Ok(()) => {
                                info!(
                                    path = %path.display(),
                                    monitor = %monitor_key,
                                    "picked wallpaper applied to display"
                                );
                                nvdesk_core::state::record_wallpaper_use(&path);
                                session_stats.inc_images_shown();
                                last_image_id = Some(path.to_string_lossy().into_owned());
                                if let Err(error) = persist_state(
                                    &state_store,
                                    &slots,
                                    &favorites,
                                    last_image_id.clone(),
                                ) {
                                    warn!(error = %error, "failed to persist state after per-monitor wallpaper");
                                }
                            }
                            Err(error) => warn!(
                                error = %error,
                                path = %path.display(),
                                monitor = %monitor_key,
                                "failed to apply picked wallpaper to display"
                            ),
                        }
                    }
                    Some(TrayEvent::AddFavorite(path)) => {
                        let key = path.to_string_lossy().into_owned();
                        let toggled_on = if favorites.contains(&key) {
                            favorites.retain(|existing| existing != &key);
                            false
                        } else {
                            favorites.push(key);
                            true
                        };
                        if let Err(error) =
                            persist_state(&state_store, &slots, &favorites, last_image_id.clone())
                        {
                            warn!(error = %error, "failed to persist favorites");
                        }
                        info!(count = favorites.len(), toggled_on, "wallpaper favorite toggled");
                    }
                    Some(TrayEvent::RemoveWallpaper(path)) => {
                        let removed_from_pool = slots.remove_by_path(&path);
                        let path_key = path.to_string_lossy().to_string();
                        favorites.retain(|entry| entry != &path_key);
                        // Remember what the user removed, otherwise the next
                        // source refresh re-discover the URL and the prefetch
                        // pump downloads the file straight back.
                        let blocked = nvdesk_core::state::cache_key_of(&path).map(|key| {
                            nvdesk_core::state::block_cache_key(&key);
                            key
                        });

                        let mut deleted_file = false;
                        if path.exists() {
                            match std::fs::remove_file(&path) {
                                Ok(()) => deleted_file = true,
                                Err(error) => warn!(
                                    error = %error,
                                    path = %path.display(),
                                    "failed to delete wallpaper file"
                                ),
                            }
                        }
                        if let Err(error) = persist_state(
                            &state_store,
                            &slots,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after wallpaper removal");
                        }
                        info!(
                            path = %path.display(),
                            removed_from_pool,
                            deleted_file,
                            blocked_key = blocked.as_deref().unwrap_or("none"),
                            blocked_total = nvdesk_core::state::block_snapshot().len(),
                            "wallpaper removed from picker"
                        );
                    }
                    Some(TrayEvent::ClearBlocklist) => {
                        let cleared = nvdesk_core::state::clear_blocklist();
                        if let Err(error) = persist_state(
                            &state_store,
                            &slots,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after clearing the blocklist");
                        }
                        info!(
                            cleared,
                            "wallpaper blocklist cleared; those images return on the next source refresh"
                        );
                    }
                    Some(TrayEvent::ForgetMonitorCollections(monitor_key)) => {
                        let unbound = nvdesk_core::state::forget_monitor_collections(&monitor_key);
                        // The display keeps its own queue: unbinding only widens
                        // what rotation may pick from it again.
                        if let Err(error) = persist_state(
                            &state_store,
                            &slots,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after unbinding a display's collections");
                        }
                        info!(
                            monitor = %monitor_key,
                            unbound,
                            "display stopped following its collections; rotation falls back to the shared pool"
                        );
                    }
                    Some(TrayEvent::ClearMonitorHistory(monitor_key)) => {
                        let cleared = nvdesk_core::state::clear_monitor_history(&monitor_key);
                        if let Err(error) = persist_state(
                            &state_store,
                            &slots,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after clearing a display's history");
                        }
                        info!(
                            monitor = %monitor_key,
                            cleared,
                            "display switch history cleared"
                        );
                    }
                    Some(TrayEvent::ReorderMonitors(order)) => {
                        nvdesk_core::state::load_monitor_order(&order);
                        if let Err(error) = persist_state(
                            &state_store,
                            &slots,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after reordering displays");
                        }
                        info!(
                            order = %order.join(" > "),
                            "display order updated; chips, per-monitor apply and rotation follow it"
                        );
                    }
                    Some(TrayEvent::ReorderWallpapers(order)) => {
                        nvdesk_core::state::load_wallpaper_order(&order);
                        if let Err(error) = persist_state(
                            &state_store,
                            &slots,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after reordering wallpapers");
                        }
                        info!(
                            count = order.len(),
                            "wallpaper order updated; the picker's dragged order is kept across opens"
                        );
                    }
                    Some(TrayEvent::Exit) => {
                        info!("tray requested exit, stopping nvdesk");
                        arm_exit_watchdog();
                        // Persist before any wait point: a forced exit must not lose state.
                        if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                            warn!(error = %error, "failed to persist state during exit");
                        }
                        stop_renderer(&mut renderer, "tray exit").await;
                        terminate_engine_session(&mut video_renderer, "tray exit");
                        terminate_engine_session(&mut overlay_session, "tray exit");
                        if let Some(handle) = ORGANIZER_JOIN_HANDLE.lock().expect("organizer join-handle lock").take() {
                            join_shutdown_thread("organizer", handle);
                        }
                        if let Some(handle) = SHELL_WATCHDOG_JOIN_HANDLE.lock().expect("shell watchdog join-handle lock").take() {
                            join_shutdown_thread("shell watchdog", handle);
                        }
                        break;
                    }
                    None => {
                        info!("tray event channel closed, stopping nvdesk");
                        arm_exit_watchdog();
                        if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                            warn!(error = %error, "failed to persist state during shutdown");
                        }
                        stop_renderer(&mut renderer, "tray event channel closed").await;
                        terminate_engine_session(&mut video_renderer, "tray channel closed");
                        terminate_engine_session(&mut overlay_session, "tray channel closed");
                        if let Some(handle) = ORGANIZER_JOIN_HANDLE.lock().expect("organizer join-handle lock").take() {
                            join_shutdown_thread("organizer", handle);
                        }
                        if let Some(handle) = SHELL_WATCHDOG_JOIN_HANDLE.lock().expect("shell watchdog join-handle lock").take() {
                            join_shutdown_thread("shell watchdog", handle);
                        }
                        break;
                    }
                    Some(TrayEvent::ToggleDesktopIcons) => {
                        match nvdesk_bridge::icons::toggle_icons() {
                            Ok(visible) => info!(visible, "desktop icons toggled from tray"),
                            Err(error) => warn!(error = %error, "failed to toggle desktop icons"),
                        }
                    }
                    Some(TrayEvent::ToggleLyrics) => {
                        // Flip `lyrics.enabled` in the config file, then reload
                        // through the normal settings path so the engine, the
                        // lyrics service and the tray label stay consistent.
                        let enabled = !config.lyrics.enabled;
                        match set_hcl_section_enabled(&config_path, "lyrics", enabled) {
                            Ok(()) => {
                                info!(enabled, "lyrics toggled from tray");
                                let _ = tray_event_tx.send(TrayEvent::ReloadSettings);
                            }
                            Err(error) => warn!(error = %error, "failed to toggle lyrics"),
                        }
                    }
                    Some(TrayEvent::ToggleOrganizer) => {
                        // Same pattern as ToggleLyrics: rewrite the HCL, reload
                        // so the organizer service and the tray label agree.
                        let enabled = !config.organizer.enabled;
                        match set_hcl_section_enabled(&config_path, "organizer", enabled) {
                            Ok(()) => {
                                info!(enabled, "organizer toggled from tray");
                                let _ = tray_event_tx.send(TrayEvent::ReloadSettings);
                            }
                            Err(error) => warn!(error = %error, "failed to toggle organizer"),
                        }
                    }
                    Some(TrayEvent::ToggleWidget(widget)) => {
                        // One arm for every desktop widget: rewrite the widget's
                        // `enabled` flag in the config and reload, so the menu
                        // checkmark, the service and the engine stay in sync.
                        let section = widget.section();
                        let enabled = !desktop_widget_enabled(&config, section);
                        match set_hcl_section_enabled(&config_path, section, enabled) {
                            Ok(()) => {
                                info!(widget = widget.label(), enabled, "desktop widget toggled from the desktop menu");
                                let _ = tray_event_tx.send(TrayEvent::ReloadSettings);
                            }
                            Err(error) => warn!(
                                error = %error,
                                widget = widget.label(),
                                "failed to toggle desktop widget"
                            ),
                        }
                    }
                    Some(TrayEvent::WidgetHideFromDesktop(widget)) => {
                        // The engine's widget right-click menu asked to hide
                        // this widget (the engine already cleared it locally
                        // for instant feedback). Persist the hide by rewriting
                        // the config section and reloading, so the widget                        // stays hidden across restarts and every menu                        // checkmark agrees.
                        let section = widget.section();
                        match set_hcl_section_enabled(&config_path, section, false) {
                            Ok(()) => {
                                info!(widget = widget.label(), "desktop widget hidden from its own menu");
                                let _ = tray_event_tx.send(TrayEvent::ReloadSettings);
                            }
                            Err(error) => warn!(
                                error = %error,
                                widget = widget.label(),
                                "failed to hide desktop widget from its menu"
                            ),
                        }
                    }
                    Some(TrayEvent::ReorganizeOrganizer) => {
                        // Re-lay the icons with the config already in memory;
                        // new files and drag overrides are picked up.
                        let current = ORGANIZER_CONFIG
                            .lock()
                            .expect("organizer config lock")
                            .clone();
                        match current {
                            Some(current) => {
                                info!("organizer re-arrange requested from tray");
                                apply_organizer_async(&current);
                            }
                            None => info!("organizer re-arrange ignored: organizer is not active"),
                        }
                    }
                    Some(TrayEvent::TidyIcons) => match nvdesk_bridge::icons::tidy_icons() {
                        Ok(report) => info!(
                            total = report.total,
                            moved = report.moved,
                            grid = ?report.grid,
                            "desktop icons tidied from tray"
                        ),
                        Err(error) => warn!(error = %error, "failed to tidy desktop icons"),
                    },
                    Some(TrayEvent::RestoreIcons) => {
                        match nvdesk_bridge::icons::restore_icons() {
                            Ok(restored) => info!(restored, "desktop icons restored from tray"),
                            Err(error) => warn!(error = %error, "failed to restore desktop icons"),
                        }
                    }
                }
            }
            event = scheduler.next_event() => {
                match event {
                    SchedulerEvent::Tick => {
                        if !rotates_per_display(active_mode, &config) {
                            continue;
                        }
                        // Each rotation group advances on its own clock; a group
                        // whose queue is empty simply stays as it is.
                        let due_groups = slots.due_keys(std::time::Instant::now());
                        if due_groups.is_empty() {
                            continue;
                        }
                        match refresh_local_sources(&mut sources).await {
                            Ok(updated) => {
                                let (next_local_count, _) = count_images_by_origin(&updated);
                                local_images_count = next_local_count;
                                session_stats
                                    .set_total_images(local_images_count + remote_images_count);
                                let merged = merge_with_existing_remote_candidates(
                                    &slots.rss_candidates(),
                                    updated,
                                );
                                slots.rebuild_pools(merged);
                                info!(pool_size = slots.pool_size(), "local refresh complete before timer switch");
                            }
                            Err(error) => warn!(error = %error, "local refresh failed before timer switch"),
                        }
                        let interval = config.image.timer;
                        // The sink follows the renderer that owns the desktop:
                        // image mode paints through the shell, media mode pushes
                        // one engine slot per display.
                        let sink = Sink::for_active_mode(active_mode, &video_renderer, &config);
                        for key in due_groups {
                            let selection = vec![key.clone()];
                            match try_switch_once(
                                &mut slots,
                                cache.as_ref(),
                                &*backend,
                                &sink,
                                &config,
                                SwitchMode::CachedOnly,
                                Some(&selection),
                            )
                            .await
                            {
                                Ok(Some(next_id)) => {
                                    session_stats.inc_images_shown();
                                    last_image_id = Some(next_id);
                                    if let Err(error) = persist_state(&state_store, &slots, &favorites, last_image_id.clone()) {
                                        warn!(error = %error, "failed to persist state after wallpaper switch");
                                    }
                                }
                                Ok(None) => {
                                    warn!(display = %key, "no image available for switch");
                                }
                                Err(error) => {
                                    warn!(error = %error, display = %key, "failed to switch wallpaper");
                                }
                            }
                            if !interval.is_zero() {
                                slots.mark_advanced(&key, interval);
                            }
                        }
                        if restart_pending_on_next_switch
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &slots,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(&mut renderer, "restart after scheduled wallpaper switch").await;
                            break;
                        }
                    }
                    SchedulerEvent::RefreshRemote => {
                        match refresh_all_sources(&mut sources).await {
                            Ok(updated) => {
                                let (next_local_count, next_remote_count) =
                                    count_images_by_origin(&updated);
                                local_images_count = next_local_count;
                                remote_images_count = next_remote_count;
                                session_stats
                                    .set_total_images(local_images_count + remote_images_count);
                                slots.rebuild_pools(updated);
                                info!(pool_size = slots.pool_size(), "full refresh complete");
                                spawn_remote_prefetch(
                                    slots.all_candidates(),
                                    &cache,
                                    config.image.format,
                                    config.image.jpeg_quality,
                                    0,
                                );
                            }
                            Err(error) => warn!(error = %error, "source refresh failed"),
                        }
                    }
                }
            }
        }
    }

    // The playlist thread is a plain blocking thread. Never let it hold the
    // process open if it is stuck in a download or a media probe.
    playlist_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    join_shutdown_thread("playlist", playlist_thread);

    Ok(())
}

async fn stop_renderer(renderer: &mut Option<ShaderRenderer>, action: &str) {
    if let Some(renderer) = renderer.as_mut() {
        if let Err(error) = renderer.stop_async().await {
            warn!(error = %error, action, "failed to stop shader renderer");
        }
    }
}

fn determine_reload_renderer_action(
    active_mode: ActiveMode,
    has_renderer: bool,
    current_shader_config: Option<&ShaderConfig>,
    new_config: &nvdesk_core::config::NvdeskConfig,
) -> ReloadRendererAction {
    match new_config.renderer {
        RendererMode::Image => {
            if active_mode == ActiveMode::Shader && has_renderer {
                ReloadRendererAction::StopShader
            } else if active_mode == ActiveMode::Video {
                ReloadRendererAction::StopVideo
            } else {
                ReloadRendererAction::KeepImageMode
            }
        }
        RendererMode::Shader => {
            let Some(shader_config) = new_config.shader.clone() else {
                return if active_mode == ActiveMode::Shader && has_renderer {
                    ReloadRendererAction::KeepCurrentShader
                } else if active_mode == ActiveMode::Video {
                    // Shader config is incomplete; keep the engine on the desktop.
                    ReloadRendererAction::KeepVideoMode
                } else {
                    ReloadRendererAction::KeepImageMode
                };
            };

            if active_mode == ActiveMode::Shader && has_renderer {
                if current_shader_config == Some(&shader_config) {
                    ReloadRendererAction::KeepCurrentShader
                } else {
                    ReloadRendererAction::ApplyShaderConfig(shader_config)
                }
            } else {
                // StartShader also stops an active video renderer.
                ReloadRendererAction::StartShader(shader_config)
            }
        }
        RendererMode::Video => {
            if active_mode == ActiveMode::Video {
                ReloadRendererAction::KeepVideoMode
            } else {
                ReloadRendererAction::StartVideo
            }
        }
    }
}

/// Writes `<section>.enabled = enabled` into the HCL config file.
///
/// The shipped config carries a widget in one of three shapes: an inline
/// object (`stocks = { enabled = true, ... }`), a multi-line object
/// (`lyrics = { ... }`) or the commented-out template the config generator
/// writes. A commented template is uncommented in place, a section that is
/// missing entirely is appended. Only the boolean token of the `enabled` key
/// is rewritten, so the other settings of the section survive the edit.
fn set_hcl_section_enabled(config_path: &Path, section: &str, enabled: bool) -> Result<()> {
    let text = std::fs::read_to_string(config_path)?;
    let trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();

    let Some((start, commented)) = find_hcl_section(&lines, section) else {
        if !lines.is_empty() && !lines.last().map(|l| l.trim().is_empty()).unwrap_or(true) {
            lines.push(String::new());
        }
        lines.push(format!("{section} = {{ enabled = {enabled} }}"));
        let body = lines.join("\n");
        let body = if trailing_newline {
            format!("{body}\n")
        } else {
            body
        };
        std::fs::write(config_path, body)?;
        return Ok(());
    };

    let end = find_hcl_section_end(&lines, start, commented);
    if commented {
        for index in start..=end {
            lines[index] = uncomment_hcl_line(&lines[index]);
        }
    }

    let mut written = false;
    for index in start..=end {
        if lines[index].trim_start().starts_with('#') {
            continue;
        }
        if let Some((new_line, _previous)) = set_hcl_bool_token(&lines[index], "enabled", enabled) {
            lines[index] = new_line;
            written = true;
            break;
        }
    }
    if !written {
        if end == start {
            if let Some(brace) = lines[start].find('{') {
                let insert_at = brace + 1;
                let mut updated = String::with_capacity(lines[start].len() + 24);
                updated.push_str(&lines[start][..insert_at]);
                updated.push_str(&format!(" enabled = {enabled},"));
                updated.push_str(&lines[start][insert_at..]);
                lines[start] = updated;
            }
        } else {
            let indent: String = lines[start]
                .chars()
                .take_while(|c| c.is_whitespace())
                .collect();
            lines.insert(start + 1, format!("{indent}\tenabled = {enabled}"));
        }
    }

    let mut body = lines.join("\n");
    if trailing_newline {
        body.push('\n');
    }
    std::fs::write(config_path, body)?;
    Ok(())
}

/// Finds the header line of a top-level `section` object: the active one, or
/// the commented-out template when the section is not active yet.
fn find_hcl_section(lines: &[String], section: &str) -> Option<(usize, bool)> {
    let mut depth = 0i32;
    let mut commented: Option<usize> = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let is_comment = trimmed.starts_with('#');
        let payload = if is_comment {
            trimmed.trim_start_matches('#').trim_start()
        } else {
            trimmed
        };
        if depth == 0 && is_hcl_section_start(payload, section) {
            if is_comment {
                if commented.is_none() {
                    commented = Some(index);
                }
            } else {
                return Some((index, false));
            }
        }
        if is_comment {
            continue;
        }
        depth += hcl_brace_delta(line);
        if depth < 0 {
            depth = 0;
        }
    }
    commented.map(|index| (index, true))
}

/// Last line of the section object that starts at `start`.
fn find_hcl_section_end(lines: &[String], start: usize, commented: bool) -> usize {
    let mut depth = 0i32;
    for index in start..lines.len() {
        let line = &lines[index];
        let trimmed = line.trim_start();
        if commented {
            if !trimmed.starts_with('#') {
                return index.saturating_sub(1).max(start);
            }
            depth += hcl_brace_delta(trimmed.trim_start_matches('#').trim_start());
        } else {
            depth += hcl_brace_delta(line);
        }
        if depth <= 0 {
            return index;
        }
    }
    lines.len().saturating_sub(1)
}

/// True when `text` opens a top-level object named `section`.
fn is_hcl_section_start(text: &str, section: &str) -> bool {
    let Some(rest) = text.strip_prefix(section) else {
        return false;
    };
    let boundary = rest
        .chars()
        .next()
        .map(|c| c == ' ' || c == '\t' || c == '=' || c == '{')
        .unwrap_or(false);
    boundary && rest.contains('{')
}

/// Net brace depth of one line, ignoring braces inside strings and comments.
fn hcl_brace_delta(line: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_string = false;
    for ch in line.chars() {
        match ch {
            '"' => in_string = !in_string,
            '#' if !in_string => break,
            '{' if !in_string => depth += 1,
            '}' if !in_string => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// Drops the comment marker from a line. The whitespace after the marker is
/// kept: in the shipped template it is the indentation of the key.
fn uncomment_hcl_line(line: &str) -> String {
    let Some(hash) = line.find('#') else {
        return line.to_string();
    };
    format!("{}{}", &line[..hash], &line[hash + 1..])
}

/// Rewrites the boolean value of `key` in one line, e.g. `enabled = false`
/// becomes `enabled = true`. Returns the new line and the previous value.
fn set_hcl_bool_token(line: &str, key: &str, value: bool) -> Option<(String, bool)> {
    let (start, end) = find_hcl_bool_token(line, key)?;
    let previous = &line[start..end] == "true";
    let mut updated = String::with_capacity(line.len());
    updated.push_str(&line[..start]);
    updated.push_str(if value { "true" } else { "false" });
    updated.push_str(&line[end..]);
    Some((updated, previous))
}

/// Byte range of the boolean literal assigned to `key` on one line.
fn find_hcl_bool_token(line: &str, key: &str) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut from = 0usize;
    while from < line.len() {
        let relative = line[from..].find(key)?;
        let start = from + relative;
        let end = start + key.len();
        let before_ok = start == 0 || !is_hcl_ident_byte(bytes[start - 1]);
        let after_ok = end >= bytes.len() || !is_hcl_ident_byte(bytes[end]);
        if before_ok && after_ok {
            let rest = &line[end..];
            let trimmed = rest.trim_start();
            if let Some(after_eq) = trimmed.strip_prefix('=') {
                let _ = after_eq;
                let value_start = end + (rest.len() - trimmed.len()) + 1;
                let value_rest = &line[value_start..];
                let value_trimmed = value_rest.trim_start();
                let value_start = value_start + (value_rest.len() - value_trimmed.len());
                if value_trimmed.starts_with("true") {
                    return Some((value_start, value_start + 4));
                }
                if value_trimmed.starts_with("false") {
                    return Some((value_start, value_start + 5));
                }
                return None;
            }
        }
        from = end;
    }
    None
}

fn is_hcl_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Whether a desktop widget is currently on, read from the parsed config.
fn desktop_widget_enabled(config: &nvdesk_core::config::NvdeskConfig, section: &str) -> bool {
    match section {
        "clock" => config.clock.enabled,
        "lyrics" => config.lyrics.enabled,
        "weather" => config.weather.enabled,
        "note" => config.note.enabled,
        "sysmon" => config.sysmon.enabled,
        "calendar" => config.calendar.enabled,
        "network" => config.network.enabled,
        "disk" => config.disk.enabled,
        "uptime" => config.uptime.enabled,
        "countdown" => config.countdown.enabled,
        "battery" => config.battery.enabled,
        "stocks" => config.stocks.enabled,
        "proctop" => config.proctop.enabled,
        _ => false,
    }
}

// --- organizer (桌面格子) wiring ------------------------------------------------

/// Last applied organizer config. Kept so an Explorer restart can re-apply the
/// same cards without waiting for a config reload.
#[cfg(windows)]
static ORGANIZER_CONFIG: std::sync::Mutex<Option<nvdesk_core::config::OrganizerConfig>> =
    std::sync::Mutex::new(None);
/// JoinHandle for the nvdesk-organize thread (spawned when organizer is enabled).
/// Joined on shutdown to allow the thread to finish its icon-arranging work.
#[cfg(windows)]
static ORGANIZER_JOIN_HANDLE: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);
/// Monotonic id of the requested organize pass. Several sources can request a
/// pass (config reload / 2s watchdog / card menu / tray toggle) while a slow
/// arrange is still running (700ms+ of cross-process icon work). Without this
/// guard, a late worker could overwrite `ORGANIZER_PANELS` from one batch and
/// `ORGANIZER_VIRTUAL_ITEMS` from another, so cards drew empty or wrong.
#[cfg(windows)]
static ORGANIZER_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Last SHELLDLL_DefView host HWND: a new one means Explorer restarted and
/// re-flowed every desktop icon, so the panels must be laid out again.
#[cfg(windows)]
static ORGANIZER_SHELL: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Last applied panel layout (screen coords) — the watchdog repaints from it.
#[cfg(windows)]
static ORGANIZER_PANELS: std::sync::Mutex<Vec<nvdesk_bridge::organizer::Panel>> =
    std::sync::Mutex::new(Vec::new());
/// Last applied virtual item payloads (ADR 0002) — the watchdog repaints the
/// virtual cards from it (reassert must not drop them into real-icon mode).
#[cfg(windows)]
static ORGANIZER_VIRTUAL_ITEMS: std::sync::Mutex<
    Option<HashMap<String, Vec<nvdesk_bridge::organizer::VirtualItem>>>,
> = std::sync::Mutex::new(None);
/// Last desktop-directory fingerprint (0 = not sampled yet). A change means
/// files were added/removed while the virtual cards were on screen.
#[cfg(windows)]
static LAST_DESKTOP_FINGERPRINT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// JoinHandle for the nvdesk-shell-revive thread (spawned by watchdog).
/// Joined on shutdown to allow the thread to finish its Explorer-relaunch work.
#[cfg(windows)]
static SHELL_WATCHDOG_JOIN_HANDLE: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Map the editable config cards onto the bridge's planner structs.
#[cfg(windows)]
fn organizer_group_specs(
    config: &nvdesk_core::config::OrganizerConfig,
) -> Vec<nvdesk_bridge::organizer::GroupSpec> {
    use nvdesk_bridge::organizer::{GroupKind, GroupSpec};
    use nvdesk_core::config::DesktopGroupKind;
    config
        .groups
        .iter()
        .map(|group| GroupSpec {
            title: group.title.clone(),
            kind: match group.kind {
                DesktopGroupKind::Dirs => GroupKind::Dirs,
                DesktopGroupKind::Ext => GroupKind::Ext,
                DesktopGroupKind::Other => GroupKind::Other,
            },
            extensions: group.extensions.clone(),
            include: group.include.clone(),
            color: group
                .color
                .map(|[r, g, b]| ((b as u32) << 16) | ((g as u32) << 8) | r as u32),
            enabled: group.enabled,
        })
        .collect()
}

/// Apply the organizer config: arrange the REAL desktop icons into panels and
/// paint panel backgrounds on the wallpaper-level window, or restore the
/// icons and hide. Cross-process moves are slow (60ms per moved icon) so the
/// work runs on a worker thread — callers stay responsive.
#[cfg(windows)]
fn apply_organizer_async(config: &nvdesk_core::config::OrganizerConfig) {
    use std::sync::atomic::Ordering;
    // Invalidate every earlier pass at the very top, including the early
    // return paths: a stale worker must not repaint cards after we disabled
    // the organizer or switched routes.
    let generation = ORGANIZER_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let enabled = config.enabled;
    let monitor = config.monitor;
    let groups = organizer_group_specs(config);
    let options = nvdesk_bridge::organizer::OrganizerOptions {
        scale: 1.0, // arrange_real / arrange_virtual fill this from the target monitor
        fill_alpha: ((config.opacity as u32 * 255 / 100).clamp(8, 230)) as u8,
        ignored: config.ignore.clone(),
        overrides: nvdesk_bridge::organizer::load_overrides(),
    };
    // Ownership of the desktop is a state machine, not a property of the NEW
    // config: `config.virtual_icons` tells us where we are going, while the
    // live virtual payload tells us where we are coming from. Mixing the two
    // used to strand a hidden icon layer on virtual→real / virtual→off.
    let previous_route = {
        let configured = ORGANIZER_CONFIG.lock().expect("organizer config lock");
        if configured.is_none() {
            nvdesk_bridge::organizer::IconRoute::Disabled
        } else if ORGANIZER_VIRTUAL_ITEMS
            .lock()
            .expect("virtual items lock")
            .is_some()
        {
            nvdesk_bridge::organizer::IconRoute::Virtual
        } else {
            nvdesk_bridge::organizer::IconRoute::Real
        }
    };
    let next_route =
        nvdesk_bridge::organizer::IconRoute::from_config(enabled, config.virtual_icons);
    let transition = nvdesk_bridge::organizer::route_transition(previous_route, next_route);
    if !enabled {
        ORGANIZER_CONFIG
            .lock()
            .expect("organizer config lock")
            .take();
        if transition.hides_cards() {
            nvdesk_bridge::boxbg::hide();
        }
        *ORGANIZER_VIRTUAL_ITEMS.lock().expect("virtual items lock") = None;
        if transition.restores_icons() {
            // The route we are leaving hid the real icon layer (ADR 0002).
            if let Err(error) = nvdesk_bridge::icons::set_icons_visible_hardway(true) {
                warn!(error = %error, "failed to re-show the desktop icon layer");
            }
        }
        if nvdesk_bridge::organizer::has_journal() {
            let restore_handle = std::thread::Builder::new()
                .name("nvdesk-organize-restore".into())
                .spawn(|| match nvdesk_bridge::icons::restore_icons() {
                    Ok(restored) => {
                        ORGANIZER_PANELS.lock().expect("panels lock").clear();
                        info!(restored, "organizer disabled; desktop icons restored");
                    }
                    Err(error) => warn!(error = %error, "organizer icon restore failed"),
                })
                .expect("spawn organize-restore thread");
            *ORGANIZER_JOIN_HANDLE
                .lock()
                .expect("organizer join-handle lock") = Some(restore_handle);
        }
        return;
    }
    // No Explorer desktop shell (Progman/DefView gone) means the desktop is
    // already black — arranging REAL icons or painting panels over a dead
    // shell is meaningless. Virtual cards (ADR 0002) never touch the shell:
    // they ride on the engine's video layer and work without it.
    if !config.virtual_icons && !nvdesk_bridge::icons::shell_available() {
        info!("organizer skipped: Explorer desktop shell is not running");
        ORGANIZER_CONFIG
            .lock()
            .expect("organizer config lock")
            .take();
        *ORGANIZER_VIRTUAL_ITEMS.lock().expect("virtual items lock") = None;
        nvdesk_bridge::boxbg::hide();
        return;
    }
    // Leaving the virtual route: undo its icon hide BEFORE the visibility
    // guard. Otherwise the guard sees the still-hidden ListView and bails out,
    // clearing the live config and stranding a desktop with neither icons nor
    // cards. Try the WM_COMMAND route as a fallback when the direct hide fails.
    let restoring_for_real =
        transition == nvdesk_bridge::organizer::RouteAction::RestoreIconsAndArrange;
    if restoring_for_real {
        if let Err(error) = nvdesk_bridge::icons::set_icons_visible_hardway(true) {
            warn!(error = %error, "hard icon restore failed; trying the shell toggle");
            if let Err(error) = nvdesk_bridge::icons::set_icons_visible(true) {
                warn!(error = %error, "failed to re-show the desktop icon layer");
            }
        }
    }
    // Real-icon mode requires visible icons: in video mode the engine owns
    // the desktop and covers the panels anyway, so arranging is pointless
    // there. Virtual mode (ADR 0002) hides the icons itself and works in
    // every wallpaper mode. An in-flight virtual→real handover is exempt:
    // we just restored (or tried to) and must not drop the config again.
    if !config.virtual_icons && !restoring_for_real && !nvdesk_bridge::icons::icons_visible() {
        info!("organizer skipped: desktop icons are hidden (video mode owns the desktop)");
        ORGANIZER_CONFIG
            .lock()
            .expect("organizer config lock")
            .take();
        // Without this the old virtual payload survived, making the NEXT
        // route change think we were still virtual while the cards sat on
        // screen with no config to refresh them.
        *ORGANIZER_VIRTUAL_ITEMS.lock().expect("virtual items lock") = None;
        ORGANIZER_PANELS.lock().expect("panels lock").clear();
        nvdesk_bridge::boxbg::hide();
        return;
    }
    *ORGANIZER_CONFIG.lock().expect("organizer config lock") = Some(config.clone());
    ORGANIZER_SHELL.store(nvdesk_bridge::icons::shell_host_window(), Ordering::Relaxed);
    let virtual_mode = config.virtual_icons;
    let organize_handle = std::thread::Builder::new()
        .name("nvdesk-organize".into())
        .spawn(move || {
            let virtual_mode = virtual_mode;
            let result = if virtual_mode {
                // ADR 0002 route A: self-drawn cards, real icons hidden,
                // zero cross-process icon moves.
                nvdesk_bridge::organizer::arrange_virtual(monitor, &groups, &options)
            } else {
                nvdesk_bridge::organizer::arrange(monitor, &groups, &options)
            };
            // A newer request superseded this pass: its config/route is now
            // authoritative. Publishing our older geometry or virtual items
            // would mix two batches and make a card lose its icons.
            if ORGANIZER_GENERATION.load(Ordering::Acquire) != generation {
                info!(generation, current = ORGANIZER_GENERATION.load(Ordering::Acquire),
                    "discarding stale organizer pass");
                return;
            }
            match result {
                Ok(output) => {
                    *ORGANIZER_PANELS.lock().expect("panels lock") = output.panels.clone();
                    let shown = if virtual_mode {
                        *ORGANIZER_VIRTUAL_ITEMS.lock().expect("virtual items lock") =
                            Some(output.virtual_items.clone());
                        nvdesk_bridge::boxbg::show_virtual(&output.panels, output.virtual_items)
                    } else {
                        *ORGANIZER_VIRTUAL_ITEMS.lock().expect("virtual items lock") = None;
                        nvdesk_bridge::boxbg::show(&output.panels)
                    };
                    if let Err(error) = shown {
                        warn!(error = %error, "panel background show failed");
                    }
                    info!(
                        total = output.report.total,
                        moved = output.report.moved,
                        panels = output.report.panels,
                        unplaced = output.report.unplaced,
                        "organizer applied"
                    );
                }
                Err(error) => {
                    warn!(error = %error, "organizer arrange failed");
                    nvdesk_bridge::boxbg::hide();
                    *ORGANIZER_VIRTUAL_ITEMS.lock().expect("virtual items lock") = None;
                    ORGANIZER_CONFIG
                        .lock()
                        .expect("organizer config lock")
                        .take();
                }
            }
        })
        .expect("spawn organize thread");
    *ORGANIZER_JOIN_HANDLE
        .lock()
        .expect("organizer join-handle lock") = Some(organize_handle);
}

/// 2s monitor-poll watchdog: re-bottom + repaint the panel window after
/// display changes / Explorer restarts.
#[cfg(windows)]
fn organizer_watchdog_tick() {
    use std::sync::atomic::Ordering;
    let Some(config) = ORGANIZER_CONFIG
        .lock()
        .expect("organizer config lock")
        .clone()
    else {
        return;
    };
    // Explorer restarted (new DefView host): it re-flows every desktop icon,
    // so the panels must be measured and painted again.
    let shell = nvdesk_bridge::icons::shell_host_window();
    if shell != 0 {
        let previous = ORGANIZER_SHELL.swap(shell, Ordering::Relaxed);
        if previous != 0 && previous != shell {
            info!(
                previous,
                shell, "Explorer restarted; re-applying desktop panels"
            );
            apply_organizer_async(&config);
            return;
        }
    }
    // Sample BEFORE the empty-layout early return: after deleting the last
    // desktop file there are no panels, but creating a new one must still be
    // noticed (otherwise the cards can never come back without a manual nudge).
    if config.virtual_icons {
        let roots = [
            nvdesk_core_dirs::desktop_dir().unwrap_or_default(),
            PathBuf::from(r"C:\Users\Public\Desktop"),
        ];
        let fingerprint = nvdesk_bridge::organizer::desktop_fingerprint(&roots);
        let previous = LAST_DESKTOP_FINGERPRINT.swap(fingerprint, Ordering::Relaxed);
        if previous != 0 && previous != fingerprint && !nvdesk_bridge::boxbg::is_interacting() {
            info!(
                previous,
                fingerprint, "desktop files changed; rescanning virtual cards"
            );
            apply_organizer_async(&config);
            return;
        }
    }
    let panels = ORGANIZER_PANELS.lock().expect("panels lock").clone();
    if panels.is_empty() {
        return;
    }
    // Drag-to-regroup: an icon dropped inside another card permanently joins
    // it (the daemon re-arranges with the new override). Virtual mode has no
    // real icon moves to harvest — nothing in the list view ever moves.
    if !config.virtual_icons && !nvdesk_bridge::organizer::harvest_drag_moves(&panels).is_empty() {
        apply_organizer_async(&config);
        return;
    }
    // Cheap: the boxbg worker owns the windows and refreshes on its own short
    // cadence, so this is only a nudge (no thread needed). Virtual mode must
    // reassert through the virtual payload — a plain reassert would flip the
    // cards back to real-icon painting and drop every icon.
    if config.virtual_icons {
        let items = ORGANIZER_VIRTUAL_ITEMS
            .lock()
            .expect("virtual items lock")
            .clone()
            .unwrap_or_default();
        // Refresh, not show: a file arriving mid-drag must not cancel it.
        if let Err(error) = nvdesk_bridge::boxbg::refresh_virtual(&panels, items) {
            warn!(error = %error, "virtual panel reassert failed");
        }
    } else {
        nvdesk_bridge::boxbg::reassert(&panels);
    }
}

/// Shell watchdog (2s tick, rate-limited to one revive attempt per 15s):
/// when Explorer's desktop shell disappears, the whole screen (desktop +
/// taskbar) goes black. Relaunching explorer.exe restores it; without this
/// the daemon would just keep painting wallpaper into a dead shell.
#[cfg(windows)]
fn shell_watchdog_tick() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_ATTEMPT_MS: AtomicU64 = AtomicU64::new(0);
    if nvdesk_bridge::icons::shell_available() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if now.saturating_sub(LAST_ATTEMPT_MS.load(Ordering::Relaxed)) < 15_000 {
        return;
    }
    LAST_ATTEMPT_MS.store(now, Ordering::Relaxed);
    let shell_handle = std::thread::Builder::new()
        .name("nvdesk-shell-revive".into())
        .spawn(|| {
            if nvdesk_bridge::icons::ensure_shell_running(std::time::Duration::from_secs(8)) {
                warn!("Explorer desktop shell was missing; explorer.exe relaunched");
            } else {
                warn!("Explorer desktop shell is missing and could not be relaunched");
            }
        })
        .ok();
    *SHELL_WATCHDOG_JOIN_HANDLE
        .lock()
        .expect("shell watchdog join-handle lock") = shell_handle;
}

fn log_config_warnings(warnings: &[ConfigWarning]) {
    for warning in warnings {
        if let Some(raw_value) = warning.raw_value.as_deref() {
            warn!(
                config_key = %warning.key_path,
                issue = %warning.issue,
                fallback = %warning.fallback,
                raw_value = %raw_value,
                "config warning"
            );
        } else {
            warn!(
                config_key = %warning.key_path,
                issue = %warning.issue,
                fallback = %warning.fallback,
                "config warning"
            );
        }
    }
}

fn write_startup_stage(debug_requested: bool, stage: &str) {
    if !debug_requested {
        return;
    }
    let _ = writeln!(std::io::stderr(), "stage: {stage}");
    let _ = std::io::stderr().flush();
}

fn request_update_check(
    updater_runtime: &nvdesk_core::updater::UpdaterRuntime,
    updater_operation_in_progress: &mut bool,
    trigger: UpdateTrigger,
) -> bool {
    if *updater_operation_in_progress {
        return false;
    }
    if updater_runtime.request_check(trigger) {
        *updater_operation_in_progress = true;
        return true;
    }
    false
}

fn updater_status_in_progress(status: UpdaterStatus) -> bool {
    matches!(
        status,
        UpdaterStatus::Checking
            | UpdaterStatus::UpdateAvailable
            | UpdaterStatus::Installing
            | UpdaterStatus::InstalledPendingRestart
    )
}

fn restart_after_update(
    restart_context: Option<&RestartContext>,
    state_store: &StateStore,
    slots: &SlotStore,
    favorites: &[String],
    last_image_id: Option<String>,
    single_instance_guard: &mut Option<nvdesk_core::tray::SingleInstanceGuard>,
) -> bool {
    let Some(restart_context) = restart_context else {
        warn!("unable to restart after update: restart context is unavailable");
        return false;
    };
    if let Err(error) = persist_state(state_store, slots, &favorites, last_image_id) {
        warn!(error = %error, "failed to persist state before update restart");
        return false;
    }

    let released_tray_guard = single_instance_guard.take();
    if released_tray_guard.is_some() {
        info!("released tray single-instance guard before relaunch");
    }

    if let Err(error) = nvdesk_core::updater::restart_installed_app(restart_context) {
        warn!(error = %error, "failed to relaunch app after update install");
        if released_tray_guard.is_some() {
            match nvdesk_core::tray::try_acquire_single_instance() {
                Ok(Some(guard)) => {
                    *single_instance_guard = Some(guard);
                    warn!("reacquired tray single-instance guard after relaunch failure");
                }
                Ok(None) => {
                    warn!("failed to reacquire tray single-instance guard after relaunch failure: guard is already held");
                }
                Err(error) => {
                    warn!(error = %error, "failed to reacquire tray single-instance guard after relaunch failure");
                }
            }
        }
        return false;
    }

    info!("relaunch command succeeded; exiting current process for update handoff");
    true
}

fn print_version_banner() {
    let info = nvdesk_core::version::get_version();
    println!("{}", info.full_version_number(true));
}

#[cfg(windows)]
fn ensure_debug_console(options: &CliOptions) -> Result<()> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Console::AllocConsole;

    if !options.debug_terminal && !options.print_version {
        return Ok(());
    }

    if unsafe { AllocConsole() } != 0 {
        return Ok(());
    }

    let alloc_error = unsafe { GetLastError() };
    if alloc_error == ERROR_ACCESS_DENIED {
        return Ok(());
    }

    anyhow::bail!("failed to initialize debug console (alloc_error={alloc_error})");
}

#[cfg(not(windows))]
fn ensure_debug_console(_: &CliOptions) -> Result<()> {
    Ok(())
}

async fn refresh_all_sources(sources: &mut [Box<dyn ImageSource>]) -> Result<Vec<ImageCandidate>> {
    refresh_sources_filtered(sources, |_| true, "full").await
}

async fn refresh_local_sources(
    sources: &mut [Box<dyn ImageSource>],
) -> Result<Vec<ImageCandidate>> {
    refresh_sources_filtered(
        sources,
        |kind| matches!(kind, SourceKind::File | SourceKind::Directory),
        "local",
    )
    .await
}

async fn refresh_sources_filtered<F>(
    sources: &mut [Box<dyn ImageSource>],
    mut should_refresh: F,
    scope: &str,
) -> Result<Vec<ImageCandidate>>
where
    F: FnMut(SourceKind) -> bool,
{
    let mut candidates = Vec::new();
    let mut unique = HashSet::new();
    let blocked: HashSet<String> = nvdesk_core::state::BLOCKLIST
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    for source in sources.iter_mut() {
        if !should_refresh(source.kind()) {
            continue;
        }

        match source.refresh().await {
            Ok(items) => {
                info!(
                    scope = scope,
                    source = source.name(),
                    count = items.len(),
                    "source refresh"
                );
                for item in items {
                    if unique.insert(item.id.clone()) {
                        candidates.push(item);
                    }
                }
            }
            Err(error) => {
                warn!(source = source.name(), error = %error, "source refresh failed");
            }
        }
    }

    let blocked_count = nvdesk_core::sources::filter_blocked(&mut candidates, &blocked);
    if blocked_count > 0 {
        info!(
            scope = scope,
            skipped = blocked_count,
            "skipped wallpapers the user deleted from the picker"
        );
    }

    candidates.sort_by(|a, b| {
        let a_key = a
            .mtime
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let b_key = b
            .mtime
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        b_key
            .cmp(&a_key)
            .then_with(|| a.sort_key().cmp(b.sort_key()))
    });

    info!(scope = scope, count = candidates.len(), "merged candidates");
    Ok(candidates)
}

/// Give every attached display a starting rotation clock.
///
/// Without this nothing would ever be due: the schedule only exists for
/// displays something armed. A zero interval means "never rotate".
fn arm_rotation_slots(
    slots: &mut SlotStore,
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    interval: Duration,
) {
    if interval.is_zero() {
        return;
    }
    let keys = nvdesk_core::wallpaper::monitor_keys_for(backend);
    let count = keys.len().max(1) as f32;
    for (index, key) in keys.iter().enumerate() {
        // Stagger the first advance across the interval so the screens do not
        // all change on the same heartbeat. Their queues are independent either
        // way — this only makes that independence visible.
        slots.arm(key, interval.mul_f32(index as f32 / count));
    }
}

/// Where a switch is allowed to get its wallpaper from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchMode {
    /// Only wallpapers whose file is already on disk (local source, or remote
    /// image already sitting in the download cache). Never touches the
    /// network, so a click stays instant. Candidates that are not on disk yet
    /// are put back in the queue for a later pass.
    CachedOnly,
    /// Download whatever is needed. Only used where waiting is expected
    /// (first startup with an empty cache, picker "apply") or as the last
    /// resort when the cache holds nothing at all.
    AllowDownload,
}

/// The per-display slot command for one picked wallpaper.
///
/// `display_index` is the backend's enumeration index; the engine numbers its
/// slots by the same order. Without clouds the picture stays completely static.
/// The overlay effect for one engine display (1-based, `EnumDisplayMonitors`
/// order): that screen's own entry when it has one, otherwise the global one.
fn effect_for_display(
    config: &nvdesk_core::config::NvdeskConfig,
    engine_index: u32,
) -> nvdesk_core::config::VideoEffect {
    config
        .video
        .screen_effects
        .get((engine_index as usize).saturating_sub(1))
        .copied()
        .unwrap_or(config.video.effect)
}

/// The engine's overlay id for a configured effect (NV_EFFECT_*).
pub(crate) fn effect_id(effect: nvdesk_core::config::VideoEffect) -> u32 {
    use nvdesk_bridge::abi::{
        NV_EFFECT_CLOUDS, NV_EFFECT_DUST, NV_EFFECT_NONE, NV_EFFECT_RAIN, NV_EFFECT_SNOW,
    };
    match effect {
        nvdesk_core::config::VideoEffect::None => NV_EFFECT_NONE,
        nvdesk_core::config::VideoEffect::Clouds => NV_EFFECT_CLOUDS,
        nvdesk_core::config::VideoEffect::Rain => NV_EFFECT_RAIN,
        nvdesk_core::config::VideoEffect::Snow => NV_EFFECT_SNOW,
        nvdesk_core::config::VideoEffect::Dust => NV_EFFECT_DUST,
    }
}

fn media_slot_cmd(
    path: &Path,
    display_index: usize,
    effect: nvdesk_core::config::VideoEffect,
    speed: u32,
) -> nvdesk_bridge::abi::NvCmd {
    use nvdesk_bridge::abi::{NvCmd, NV_SET_MEDIA_FLAGS_CLOUDS, NV_SET_MEDIA_SLOT};
    let mut cmd = NvCmd::new(NV_SET_MEDIA_SLOT).with_path(path.to_string_lossy());
    cmd.monitor = display_index as u32 + 1;
    cmd.rgba = effect_id(effect);
    if effect == nvdesk_core::config::VideoEffect::Clouds {
        // The legacy bit stays set so older engines still show the drift.
        cmd.flags |= NV_SET_MEDIA_FLAGS_CLOUDS;
    }
    if effect.is_motion() {
        cmd.a[3] = speed.min(4000) as i32;
    }
    cmd
}

/// Push one picked wallpaper per display into the engine's slots.
///
/// `send` is injected so a test can record the commands; production passes the
/// engine client.
fn push_display_slots(
    send: &mut dyn FnMut(&nvdesk_bridge::abi::NvCmd) -> Result<()>,
    applied: &[(usize, PathBuf)],
    config: &nvdesk_core::config::NvdeskConfig,
) -> Result<()> {
    for (display, path) in applied {
        let effect = effect_for_display(config, *display as u32 + 1);
        let cmd = media_slot_cmd(path, *display, effect, config.video.effect_speed);
        send(&cmd).with_context(|| {
            format!(
                "failed to set the wallpaper slot of display {}",
                *display + 1
            )
        })?;
    }
    Ok(())
}

/// How long a slot re-push is suppressed after one succeeded, so a dead engine
/// cannot turn the 2-second poll into a hot loop.
const SLOT_HEAL_COOLDOWN: Duration = Duration::from_secs(30);

/// Whether a slot re-push should run right now.
///
/// Only when the engine holds no wallpaper at all, we still know something to
/// show, and the cooldown has elapsed — so a dead engine cannot turn the poll
/// into a hot loop of re-opened files.
fn should_heal(
    engine_slots_active: u32,
    assigned_displays: usize,
    last_heal: Option<std::time::Instant>,
) -> bool {
    if engine_slots_active > 0 || assigned_displays == 0 {
        return false;
    }
    match last_heal {
        None => true,
        Some(at) => at.elapsed() >= SLOT_HEAL_COOLDOWN,
    }
}

/// Put the per-display wallpapers back after the engine process went away.
///
/// The slots live inside the engine (crash, update, manual kill), while this
/// side remembers what each screen should show. When it reports none but we
/// have assignments, push them again — otherwise the desktop would sit empty
/// until the next scheduled rotation.
fn heal_engine_slots(
    active_mode: ActiveMode,
    slots: &SlotStore,
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    video_renderer: &Option<VideoRenderer>,
    config: &nvdesk_core::config::NvdeskConfig,
    last_heal: &mut Option<std::time::Instant>,
) {
    if active_mode != ActiveMode::Video || !config.video.sources.is_empty() {
        return;
    }
    let Some(renderer) = video_renderer.as_ref() else {
        return;
    };

    let stats = renderer
        .engine
        .lock()
        .ok()
        .and_then(|mut engine| engine.query_stats().ok());
    let Some(stats) = stats else {
        return; // the pipe is down; `send` will reconnect when it matters
    };

    let assigned = slots.assigned_paths(&nvdesk_core::wallpaper::monitor_keys_for(backend));
    if !should_heal(stats.slots_active, assigned.len(), *last_heal) {
        if stats.slots_active > 0 {
            *last_heal = None; // healthy: a later loss is a fresh event
        }
        return;
    }

    let assigned = slots.assigned_paths(&nvdesk_core::wallpaper::monitor_keys_for(backend));
    if assigned.is_empty() {
        return;
    }

    let speed = config.video.effect_speed;
    let mut restored = 0_usize;
    if let Ok(mut engine) = renderer.engine.lock() {
        for (key, path) in &assigned {
            let Some(index) = engine_slot_index(backend, key) else {
                continue;
            };
            let screen_effect = effect_for_display(config, index);
            let cmd = media_slot_cmd(Path::new(path), index as usize, screen_effect, speed);
            if engine.send(&cmd, false).map(|_| ()).is_ok() {
                restored += 1;
            }
        }
    }
    if restored > 0 {
        *last_heal = Some(std::time::Instant::now());
        info!(
            restored,
            displays = assigned.len(),
            "restored the engine's per-display slots"
        );
    }
}

/// The engine's 1-based slot index for a stable display id.
fn engine_slot_index(
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    key: &str,
) -> Option<u32> {
    let slots = backend.monitor_slots().ok()?;
    slots
        .into_iter()
        .find(|(known, _)| known == key)
        .map(|(_, index)| index)
}

/// Put one specific wallpaper on the given displays (a manual pick from the
/// picker or the tray).
///
/// The rotation queues are deliberately untouched: the user asked for *this*
/// picture, not for whatever was next in line. Both render paths go through
/// here — the shell's `IDesktopWallpaper` in image mode, one engine slot per
/// display in still-wallpaper media mode — so a pick behaves the same no matter
/// which renderer owns the desktop.
#[cfg(windows)]
fn apply_manual_wallpaper(
    active_mode: ActiveMode,
    path: &Path,
    // `None` = every attached display.
    only: Option<&str>,
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    video_renderer: &Option<VideoRenderer>,
    slots: &mut SlotStore,
    config: &nvdesk_core::config::NvdeskConfig,
) -> Result<()> {
    let identities = nvdesk_core::wallpaper::monitor_identities_for(backend);
    let targets: Vec<(String, String)> = match only {
        Some(key) => identities
            .iter()
            .filter(|(known, _)| known == key)
            .cloned()
            .collect(),
        None => identities.clone(),
    };
    if targets.is_empty() {
        anyhow::bail!("the display to apply on is no longer present");
    }

    match Sink::for_active_mode(active_mode, video_renderer, config) {
        Sink::Engine { client } => {
            let mut engine = client.lock().expect("nvdesk engine lock poisoned");
            for (key, _) in &targets {
                let Some(index) = engine_slot_index(backend, key) else {
                    warn!(monitor = %key, "display has no engine slot");
                    continue;
                };
                let screen_effect = effect_for_display(config, index);
                let cmd = media_slot_cmd(
                    path,
                    index as usize,
                    screen_effect,
                    config.video.effect_speed,
                );
                engine.send(&cmd, false)?;
            }
        }
        Sink::Shell => match only {
            Some(key) => {
                // `set_wallpaper_for_monitor` indexes the backend's own
                // enumeration, so resolve the key against that order — never
                // the user-arranged chip order.
                let ids = backend
                    .monitor_ids()
                    .context("failed to enumerate displays for a per-monitor apply")?;
                let index = ids.iter().position(|known| known == key);
                let Some(index) = index else {
                    anyhow::bail!("the display to apply on is no longer present")
                };
                backend.set_wallpaper_for_monitor(path, index)?;
            }
            None => backend.set_wallpapers(std::slice::from_ref(&path))?,
        },
    }

    // Every targeted display records the switch and restarts its clock, so the
    // manual pick becomes that display's current wallpaper everywhere else too
    // (history, collections, persisted state).
    let collection =
        nvdesk_core::monitor_collections::collection_id_for_path(path, &config.image.sources);
    for (key, name) in &targets {
        nvdesk_core::state::record_monitor_apply(
            key,
            name,
            &path.to_string_lossy(),
            Some(collection.clone()),
        );
        let _ = slots.manager_mut(key);
        slots.note_display_name(key, name);
        slots.set_last_path(key, &path.to_string_lossy());
        if !config.image.timer.is_zero() {
            slots.arm(key, config.image.timer);
        }
    }
    Ok(())
}

/// Where a picked wallpaper is delivered.
enum Sink<'a> {
    /// The shell's own wallpaper API (`renderer = "image"`).
    Shell,
    /// One slot per display in the C++ engine (`renderer = "video"`: a picture
    /// with a procedural overlay, or a real video).
    Engine {
        client: &'a std::sync::Mutex<nvdesk_bridge::engine_client::EngineClient>,
    },
}

/// True while the per-display image rotation should drive the desktop.
///
/// Shader mode owns its own rendering and a configured video playlist owns the
/// engine's single media path, so both are left alone; the still-wallpaper
/// ("image + optional cloud drift") flavour of media mode rotates per display
/// like image mode does.
fn rotates_per_display(
    active_mode: ActiveMode,
    config: &nvdesk_core::config::NvdeskConfig,
) -> bool {
    match active_mode {
        ActiveMode::Image => true,
        ActiveMode::Video => config.video.sources.is_empty(),
        ActiveMode::Shader => false,
    }
}

impl<'a> Sink<'a> {
    /// The sink for the renderer that currently owns the desktop: image mode
    /// paints through the shell, still-wallpaper media mode through the
    /// engine's per-display slots.
    fn for_active_mode(
        active_mode: ActiveMode,
        video_renderer: &'a Option<VideoRenderer>,
        config: &nvdesk_core::config::NvdeskConfig,
    ) -> Sink<'a> {
        if active_mode == ActiveMode::Video && config.video.sources.is_empty() {
            if let Some(renderer) = video_renderer.as_ref() {
                return Sink::Engine {
                    client: &renderer.engine,
                };
            }
        }
        Sink::Shell
    }
}

/// Advance the wallpaper of the given displays.
///
/// `only` is `None` for "every attached display" (the startup/tray/update
/// paths) and `Some(keys)` for one rotation group whose clock fired. A partial
/// pass applies per display so it never wraps a short list over screens it was
/// not asked to touch.
async fn try_switch_once(
    slots: &mut SlotStore,
    cache: &CacheManager,
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    sink: &Sink<'_>,
    config: &nvdesk_core::config::NvdeskConfig,
    mode: SwitchMode,
    only: Option<&[String]>,
) -> Result<Option<String>> {
    if let Some(id) = switch_pass(slots, cache, backend, sink, config, mode, only).await? {
        return Ok(Some(id));
    }

    // Nothing usable locally: rather than leaving the wallpaper untouched we
    // fall back to a download for this one switch. The background prefetch
    // pump normally keeps this branch cold.
    if mode == SwitchMode::CachedOnly {
        warn!("no cached wallpaper available for an instant switch, falling back to a download");
        return switch_pass(
            slots,
            cache,
            backend,
            sink,
            config,
            SwitchMode::AllowDownload,
            only,
        )
        .await;
    }

    Ok(None)
}

async fn switch_pass(
    slots: &mut SlotStore,
    cache: &CacheManager,
    backend: &dyn nvdesk_core::wallpaper::WallpaperBackend,
    sink: &Sink<'_>,
    config: &nvdesk_core::config::NvdeskConfig,
    mode: SwitchMode,
    only: Option<&[String]>,
) -> Result<Option<String>> {
    if slots.pool_size() == 0 {
        return Ok(None);
    }

    let started = std::time::Instant::now();

    // Display topology in the BACKEND's enumeration order: `set_wallpapers`
    // consumes its list positionally against exactly that order. The user-facing
    // chip order (`monitor_keys_for`, which applies the dragged arrangement) is
    // NOT this order on every machine — on the dev desktop the two differ, and
    // using the chip order silently put each screen's picture on its neighbour.
    let monitor_keys = backend
        .monitor_ids()
        .context("failed to enumerate displays for the wallpaper switch")?;
    let display_count = monitor_keys.len();
    let selected: Vec<usize> = match only {
        Some(keys) => keys
            .iter()
            .filter_map(|key| monitor_keys.iter().position(|known| known == key))
            .collect(),
        None => (0..display_count).collect(),
    };
    if selected.is_empty() {
        return Ok(None);
    }
    let bound_displays = monitor_keys
        .iter()
        .filter(|key| !nvdesk_core::state::monitor_binding(key).is_empty())
        .count();

    // (display index, processed file) so a partial pass can address the exact
    // screen it picked for instead of wrapping a short list over the desktop.
    let mut applied: Vec<(usize, PathBuf)> = Vec::with_capacity(selected.len());
    let mut applied_sources: Vec<PathBuf> = Vec::with_capacity(selected.len());
    let mut first_id: Option<String> = None;
    let mut skipped_not_cached = 0_usize;
    // One snapshot of the download caches for the whole scan: probing each
    // candidate on its own would re-list the directory every time.
    let mut cached_files = RemoteCacheIndex::default();

    for &display in &selected {
        let key = monitor_keys[display].clone();
        let binding = nvdesk_core::state::monitor_binding(&key);
        let manager = slots.manager_mut(&key);
        let max_attempts = manager.pool_size();
        let mut attempts = 0_usize;

        while attempts < max_attempts {
            attempts += 1;
            let candidate = match next_for_display(
                manager,
                &binding,
                &config.image.sources,
                &mut cached_files,
                mode,
                &mut skipped_not_cached,
            ) {
                Some(candidate) => candidate,
                None => break,
            };
            let source_input = candidate.display_source();

            // Instant path: take the file only if it is already on disk, otherwise
            // hand the candidate back to the queue (the background prefetch will
            // fetch it) and try the next one.
            let resolved = if mode == SwitchMode::CachedOnly {
                match cached_files.cached_path(&candidate) {
                    Some(path) => path,
                    None => {
                        let reason = if candidate.is_local() {
                            "local_image_missing"
                        } else {
                            "remote_image_not_cached"
                        };
                        tracing::debug!(
                            id = %candidate.id,
                            input = %source_input,
                            reason,
                            "wallpaper rotation skipped candidate"
                        );
                        manager.defer(&candidate.id);
                        skipped_not_cached += 1;
                        continue;
                    }
                }
            } else {
                match candidate.resolve_local_path().await {
                    Ok(Some(path)) => path,
                    Ok(None) if matches!(candidate.origin, Origin::Rss) => {
                        warn!(id = %candidate.id, input = %source_input, "skipping RSS image with no downloadable content");
                        continue;
                    }
                    Ok(None) => {
                        warn!(id = %candidate.id, input = %source_input, "skipping image candidate with no local path");
                        continue;
                    }
                    Err(error) if matches!(candidate.origin, Origin::Rss) => {
                        warn!(
                            id = %candidate.id,
                            input = %source_input,
                            error = %error,
                            "failed to resolve RSS image, skipping candidate"
                        );
                        continue;
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("failed to resolve {}", source_input));
                    }
                }
            };

            let processed = nvdesk_core::image_pipeline::prepare_for_output(
                &resolved,
                cache,
                config.image.format,
                config.image.jpeg_quality,
            );
            let processed = match processed {
                Ok(path) => path,
                Err(error) => {
                    warn!(
                        id = %candidate.id,
                        input = %source_input,
                        path = %resolved.display(),
                        error = %error,
                        reason = "image_processing_failed",
                        "skipping wallpaper candidate"
                    );
                    continue;
                }
            };

            slots.set_last_path(&key, &processed.to_string_lossy());
            let screen_number = display + 1;
            debug!(
                screen = screen_number,
                monitor = %key,
                path = %processed.display(),
                "wallpaper assigned to display"
            );
            if first_id.is_none() {
                first_id = Some(candidate.id.clone());
            }
            applied.push((display, processed));
            applied_sources.push(resolved);
            break;
        }
    }

    if applied.is_empty() {
        return Ok(None);
    }

    match sink {
        Sink::Shell => {
            if only.is_none() && applied.len() == display_count {
                // The whole desktop in one batch: a single COM call, and the
                // list maps positionally onto the backend's enumeration order.
                let refs: Vec<&Path> = applied.iter().map(|(_, path)| path.as_path()).collect();
                backend.set_wallpapers(&refs).with_context(|| {
                    format!("failed to set wallpapers across {} display(s)", refs.len())
                })?;
            } else {
                // A partial pass (one display's clock fired): address exactly
                // the displays a wallpaper was picked for, so a short list can
                // never wrap onto a screen this pass was not asked to touch.
                for (display, path) in &applied {
                    backend
                        .set_wallpaper_for_monitor(path, *display)
                        .with_context(|| {
                            format!("failed to set wallpaper on display {}", *display + 1)
                        })?;
                }
            }
        }
        Sink::Engine { client } => {
            let mut engine = client.lock().expect("nvdesk engine lock poisoned");
            push_display_slots(
                &mut |cmd| engine.send(cmd, false).map(|_| ()),
                &applied,
                config,
            )?;
        }
    }

    // Every applied image was "used" — rotation and manual picks both feed the
    // picker's 最常用 sort. Keyed by the source file, which is what the picker
    // lists; the applied file may be a transcode of it.
    for source in &applied_sources {
        nvdesk_core::state::record_wallpaper_use(source);
    }

    // Keep the download cache ahead of the rotation so the next switch also
    // finds a local file. Deliberately fire-and-forget: the switch above has
    // already been applied.
    spawn_remote_prefetch(
        slots.all_candidates(),
        cache,
        config.image.format,
        config.image.jpeg_quality,
        skipped_not_cached,
    );

    info!(
        id = %first_id.as_deref().unwrap_or(""),
        displays = applied.len(),
        bound_displays,
        mode = ?mode,
        skipped_not_cached,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "wallpaper updated across displays"
    );

    Ok(first_id)
}

/// Stable display ids for the collection bindings, one per display the switch
/// loop will fill.
///
/// When the backend cannot enumerate displays (or reports none), every display
/// collapses onto one shared `default` identity — the same case in which
/// `set_wallpapers` applies a single wallpaper to the whole desktop.
/// Open the main window by spawning the `nvdesk-ui` process. The daemon has no
/// UI code at all; a live window process absorbs repeated requests, and a
/// missing or unspawnable executable only logs (the user can retry).
#[cfg(windows)]
fn open_main_window(
    ui_worker_handle: &mut Option<nvdesk_core::ipc::WorkerHandle>,
    ui_ipc: Option<&nvdesk_core::ipc::IpcEndpoint>,
    config_path: &Path,
) {
    if let Some(handle) = ui_worker_handle {
        if handle.is_alive() {
            info!("main window is already open in the ui process; ignoring request");
            return;
        }
    }
    let Some(endpoint) = ui_ipc else {
        warn!("the ui IPC server is unavailable; cannot open the main window");
        return;
    };
    match nvdesk_core::ipc::spawn_ui_process(config_path, endpoint) {
        Some(handle) => *ui_worker_handle = Some(handle),
        None => warn!("failed to spawn nvdesk-ui; is nvdesk-ui.exe installed next to the daemon?"),
    }
}

/// Open or close the wallpaper-backed, non-secure ambient screen.
///
/// The screen lives in its own `nvdesk-ui` process, so the daemon can always
/// get rid of it. The child is retained so repeated requests toggle the one
/// overlay instead of stacking fullscreen windows.
#[cfg(windows)]
fn open_ambient_screen(child: &mut Option<std::process::Child>) {
    if let Some(existing) = child.as_mut() {
        match existing.try_wait() {
            Ok(None) => {
                info!("ambient screen is already open; closing it");
                close_ambient_screen(existing);
                return;
            }
            Ok(Some(_)) => *child = None,
            Err(error) => {
                warn!(error = %error, "could not check ambient screen process");
                *child = None;
            }
        }
    }

    let Some(executable) = nvdesk_core::ipc::ui_executable() else {
        warn!("nvdesk-ui.exe is missing; cannot open ambient screen");
        return;
    };
    match std::process::Command::new(executable)
        .arg("--ambient-screen")
        .spawn()
    {
        Ok(process) => *child = Some(process),
        Err(error) => warn!(error = %error, "failed to open ambient screen"),
    }
}

/// Asks the ambient screen to close so it can release the keep-awake request
/// on its own. The process is killed when it has no window yet — it may
/// still be starting up.
#[cfg(windows)]
fn close_ambient_screen(child: &mut std::process::Child) {
    if close_window_of(child.id()) {
        info!("asked the ambient screen to close");
        return;
    }
    warn!("the ambient screen has no window yet; terminating it");
    let _ = child.kill();
}

/// Posts `WM_CLOSE` to the first top-level window owned by `pid`.
///
/// Returns whether such a window was found.
#[cfg(windows)]
fn close_window_of(pid: u32) -> bool {
    use std::cell::Cell;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{FALSE, HWND, LPARAM, TRUE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    thread_local! {
        /// The `EnumWindows` callback cannot carry a return value, so the
        /// match is recorded here.
        static FOUND: Cell<bool> = const { Cell::new(false) };
    }

    unsafe extern "system" fn visit(hwnd: HWND, parameter: LPARAM) -> BOOL {
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner == parameter as u32 {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
            FOUND.with(|found| found.set(true));
            // Stop the enumeration: the first match is the overlay.
            return FALSE;
        }
        TRUE
    }

    FOUND.with(|found| found.set(false));
    unsafe { EnumWindows(Some(visit), pid as LPARAM) };
    FOUND.with(|found| found.get())
}

/// The next wallpaper for one display: from the display's own collections when
/// it follows any, otherwise the next entry of the shared queue.
///
/// In `CachedOnly` mode a collection pick must be on disk like any other; a
/// matching but not-yet-downloaded candidate goes back into the queue and the
/// scan moves on. When the display's collections hold nothing usable this
/// cycle, the shared queue takes over — "prefer the collection", not "only the
/// collection".
fn next_for_display(
    rotation: &mut RotationManager,
    binding: &[String],
    sources: &[nvdesk_core::config::SourceConfig],
    cached_files: &mut RemoteCacheIndex,
    mode: SwitchMode,
    skipped_not_cached: &mut usize,
) -> Option<ImageCandidate> {
    if binding.is_empty() {
        return rotation.next();
    }

    for candidate in rotation.candidates() {
        if !nvdesk_core::monitor_collections::candidate_in_collections(&candidate, binding, sources)
        {
            tracing::debug!(
                id = %candidate.id,
                input = %candidate.display_source(),
                reason = "collection_binding_mismatch",
                "wallpaper rotation skipped candidate"
            );
        }
    }

    for _ in 0..rotation.pool_size() {
        // No (more) queued entry matches the binding this cycle: fall through
        // to the shared queue instead of leaving the display untouched.
        let Some(candidate) = rotation.next_matching(|candidate| {
            nvdesk_core::monitor_collections::candidate_in_collections(candidate, binding, sources)
        }) else {
            break;
        };
        let on_disk = if mode == SwitchMode::CachedOnly {
            cached_files.cached_path(&candidate).is_some()
        } else {
            true
        };
        if on_disk {
            return Some(candidate);
        }
        let reason = if candidate.is_local() {
            "local_image_missing"
        } else {
            "remote_image_not_cached"
        };
        tracing::debug!(
            id = %candidate.id,
            input = %candidate.display_source(),
            reason,
            "wallpaper rotation skipped candidate"
        );
        rotation.defer(&candidate.id);
        *skipped_not_cached += 1;
    }

    // The display's collections are drained (or nothing in them is on disk
    // yet): fall through to the shared queue so the display still gets a
    // fresh wallpaper this pass.
    rotation.next()
}

/// How many upcoming wallpapers to keep sitting on disk. A switch consumes up
/// to one per display, so this is the buffer the instant switch lives off; it
/// also caps how much the background stream pulls per trigger.
const PREFETCH_WINDOW: usize = 40;
/// Fresh downloads started per pass.
const PREFETCH_PER_PASS: usize = 8;
/// Parallel downloads inside a pass.
const PREFETCH_CONCURRENCY: usize = 3;
/// Give up draining after this many consecutive passes that brought nothing in
/// (network down, proxy unreachable): the stream resumes on the next trigger.
const PREFETCH_MAX_EMPTY_PASSES: usize = 3;
const PREFETCH_EMPTY_BACKOFF: Duration = Duration::from_secs(20);

/// Background "pull the stream" worker.
///
/// The interactive switch only ever uses wallpapers that are already on disk,
/// so this is what fills that cache: it pulls the next candidates that still
/// need a download — queue order first, then the rest of the pool — and warms
/// their processed output as well so a click does not have to transcode either.
/// Runs off the switch path and never blocks it.
fn spawn_remote_prefetch(
    candidates: Vec<ImageCandidate>,
    cache: &CacheManager,
    output_format: nvdesk_core::config::OutputFormat,
    jpeg_quality: u8,
    freshly_skipped: usize,
) {
    // Snapshot on the caller thread (cheap clones), do the disk probing and
    // the downloads inside the spawned task.
    let cache = cache.clone();

    tokio::spawn(async move {
        let mut remaining = candidates;
        let mut pulled = 0_usize;
        let mut empty_passes = 0_usize;
        let mut announced = false;

        while !remaining.is_empty() && pulled < PREFETCH_WINDOW {
            let mut cached_files = RemoteCacheIndex::default();
            let mut pass: Vec<ImageCandidate> = Vec::new();
            let mut rest: Vec<ImageCandidate> = Vec::new();

            for candidate in remaining.drain(..) {
                // Local files and already downloaded images need no pulling.
                if !candidate.is_prefetchable() || cached_files.cached_path(&candidate).is_some() {
                    continue;
                }
                if pass.len() >= PREFETCH_PER_PASS {
                    rest.push(candidate);
                } else {
                    pass.push(candidate);
                }
            }

            if pass.is_empty() {
                break;
            }

            if !announced {
                announced = true;
                info!(
                    window = PREFETCH_WINDOW,
                    freshly_skipped, "pulling wallpapers into the local cache in the background"
                );
            }

            let fetched = prefetch_batch(
                pass,
                PREFETCH_CONCURRENCY,
                cache.clone(),
                output_format,
                jpeg_quality,
            )
            .await;

            if fetched == 0 {
                empty_passes += 1;
                if empty_passes >= PREFETCH_MAX_EMPTY_PASSES {
                    warn!(
                        pending = rest.len(),
                        "background wallpaper prefetch made no progress, pausing until the next switch"
                    );
                    break;
                }
                tokio::time::sleep(PREFETCH_EMPTY_BACKOFF).await;
            } else {
                empty_passes = 0;
                pulled += fetched;
            }

            remaining = rest;
        }

        if let Err(error) = cache.cleanup() {
            warn!(error = %error, "cache cleanup failed after remote prefetch");
        }
    });
}

/// Download `candidates` with at most `concurrency` in flight; returns how many
/// ended up on disk.
async fn prefetch_batch(
    candidates: Vec<ImageCandidate>,
    concurrency: usize,
    cache: CacheManager,
    output_format: nvdesk_core::config::OutputFormat,
    jpeg_quality: u8,
) -> usize {
    use tokio::task::JoinSet;

    let mut queue = candidates.into_iter();
    let mut tasks: JoinSet<bool> = JoinSet::new();
    let mut fetched = 0_usize;

    loop {
        while tasks.len() < concurrency.max(1) {
            let Some(candidate) = queue.next() else { break };
            let cache = cache.clone();
            tasks.spawn(async move {
                let source_input = candidate.display_source();
                match candidate.resolve_local_path().await {
                    Ok(Some(path)) => {
                        if let Err(error) = nvdesk_core::image_pipeline::prepare_for_output(
                            &path,
                            &cache,
                            output_format,
                            jpeg_quality,
                        ) {
                            warn!(
                                path = %path.display(),
                                error = %error,
                                "failed to prepare a prefetched wallpaper"
                            );
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(error) => {
                        warn!(
                            input = %source_input,
                            error = %error,
                            "background wallpaper prefetch failed"
                        );
                        false
                    }
                }
            });
        }

        if tasks.is_empty() {
            break;
        }
        if let Some(Ok(on_disk)) = tasks.join_next().await {
            if on_disk {
                fetched += 1;
            }
        }
    }

    fetched
}

fn count_images_by_origin(candidates: &[ImageCandidate]) -> (u64, u64) {
    let mut local_images_count = 0_u64;
    let mut remote_images_count = 0_u64;

    for candidate in candidates {
        match candidate.origin {
            Origin::File | Origin::Directory => local_images_count += 1,
            Origin::Rss => remote_images_count += 1,
        }
    }

    (local_images_count, remote_images_count)
}

fn merge_with_existing_remote_candidates(
    existing: &[ImageCandidate],
    mut local_candidates: Vec<ImageCandidate>,
) -> Vec<ImageCandidate> {
    let mut seen: HashSet<String> = local_candidates
        .iter()
        .map(|candidate| candidate.id.clone())
        .collect();
    for candidate in existing {
        if matches!(candidate.origin, Origin::Rss) && seen.insert(candidate.id.clone()) {
            local_candidates.push(candidate.clone());
        }
    }
    local_candidates
}

fn persist_state(
    state_store: &StateStore,
    slots: &SlotStore,
    favorites: &[String],
    last_image_id: Option<String>,
) -> Result<()> {
    let mut persisted = slots.export_state();
    persisted.favorites = favorites.to_vec();
    persisted.last_image_id = last_image_id;
    persisted.blocked_cache_keys = nvdesk_core::state::block_snapshot();
    persisted.monitor_profiles = nvdesk_core::state::monitor_profiles_snapshot();
    persisted.monitor_order = nvdesk_core::state::monitor_order_snapshot();
    persisted.wallpaper_order = nvdesk_core::state::wallpaper_order_snapshot();
    persisted.wallpaper_usage = nvdesk_core::state::usage_snapshot();
    state_store.save(&persisted)?;
    Ok(())
}

fn parse_cli_options(args: &[String]) -> Result<CliOptions> {
    let mut tray_enabled = true;
    let mut debug_terminal = false;
    let mut print_version = false;
    let mut squirrel_event = None;
    let mut config_arg: Option<String> = None;

    for arg in args {
        if arg == "--no-tray" {
            tray_enabled = false;
            continue;
        }
        if arg == "--debug" {
            debug_terminal = true;
            continue;
        }
        if arg == "--version" {
            print_version = true;
            continue;
        }
        if let Some(event) = SquirrelEvent::from_flag(arg) {
            if squirrel_event.is_some() {
                anyhow::bail!("only one squirrel lifecycle flag is supported");
            }
            squirrel_event = Some(event);
            continue;
        }

        if arg.starts_with('-') {
            anyhow::bail!("unknown flag: {arg}");
        }

        if config_arg.is_some() {
            anyhow::bail!("only one config path positional argument is supported");
        }
        config_arg = Some(arg.clone());
    }

    let config_path = if print_version {
        match config_arg {
            Some(config_arg) => expand_tilde(&config_arg)?,
            None => PathBuf::new(),
        }
    } else if let Some(config_arg) = config_arg {
        // Explicit --config is never redirected by path migration.
        nvdesk_core::migration::migrate_data_dir();
        expand_tilde(&config_arg)?
    } else {
        // One-time rename migration: move the old ~/.config/nvdesk.hcl and
        // %LOCALAPPDATA%\nvdesk into their new homes before anything reads
        // them. No-op for existing installs that are already migrated.
        nvdesk_core::migration::migrate_data_dir();
        let default = default_user_config_path()?;
        nvdesk_core::migration::migrate_config(&default)
    };

    Ok(CliOptions {
        config_path,
        tray_enabled,
        debug_terminal,
        print_version,
        squirrel_event,
    })
}

fn expand_tilde(path: &str) -> Result<PathBuf> {
    if path == "~" || path.starts_with("~/") || path.starts_with("~\\") {
        let home = nvdesk_core_dirs::home_dir().context("failed to resolve home directory")?;
        if path == "~" {
            return Ok(home);
        }
        let suffix = &path[2..];
        return Ok(home.join(suffix));
    }
    Ok(PathBuf::from(path))
}

fn default_user_config_path() -> Result<PathBuf> {
    let home = nvdesk_core_dirs::home_dir().context("failed to resolve home directory")?;
    Ok(home.join(".config").join("nvdesk.hcl"))
}

fn default_pictures_dir() -> Result<PathBuf> {
    if let Some(path) = nvdesk_core_dirs::picture_dir() {
        return Ok(path);
    }
    let home = nvdesk_core_dirs::home_dir()
        .context("failed to resolve home directory for Pictures path")?;
    Ok(home.join("Pictures"))
}

fn ensure_config_exists(config_path: &Path) -> Result<bool> {
    let pictures = default_pictures_dir()?;
    ensure_config_exists_with_pictures(config_path, &pictures)
}

fn ensure_config_exists_with_pictures(config_path: &Path, pictures_dir: &Path) -> Result<bool> {
    if config_path.exists() {
        return Ok(false);
    }

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }
    fs::create_dir_all(pictures_dir).with_context(|| {
        format!(
            "failed to create pictures directory {}",
            pictures_dir.display()
        )
    })?;

    let payload = nvdesk_core::config::default_hcl(pictures_dir);
    let tmp_path = config_path.with_extension("tmp");
    fs::write(&tmp_path, payload)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, config_path)
        .with_context(|| format!("failed to create config {}", config_path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
    use nvdesk_core::cache::CacheManager;
    use nvdesk_core::config::{
        ImageConfig, NvdeskConfig, OutputFormat, RendererMode, ShaderColorSpace, ShaderConfig,
        ShaderDesktopScope, UpdaterConfig,
    };
    use nvdesk_core::sources::rss::test_support::{ResponseSpec, TestServer};
    use nvdesk_core::state::PersistedSlot;
    use nvdesk_core::wallpaper::WallpaperBackend;
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;
    use tempfile::tempdir;

    #[cfg(windows)]
    #[test]
    fn widget_days_from_civil_is_consistent() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1970, 1, 2), 1);
        assert_eq!(
            days_from_civil(2024, 3, 1) - days_from_civil(2024, 1, 1),
            60
        ); // leap
        assert_eq!(
            days_from_civil(2027, 1, 1) - days_from_civil(2026, 1, 1),
            365
        );
    }

    #[cfg(windows)]
    #[test]
    fn widget_format_uptime_shapes() {
        assert_eq!(format_uptime(0), "已开机 00:00:00");
        assert_eq!(format_uptime(65_000), "已开机 00:01:05");
        assert_eq!(format_uptime(86_400_000 + 3_600_000), "已开机 1天 01:00:00");
    }

    #[cfg(windows)]
    #[test]
    fn widget_network_line_formats_rates() {
        let line = network_line((1_048_576, 524_288), (0, 0), 2.0);
        assert!(line.contains("512 KB/s"), "{line}");
        assert!(line.contains("256 KB/s"), "{line}");
        assert!(network_line((0, 0), (0, 0), 0.0).contains("采样中"));
    }

    #[cfg(windows)]
    #[test]
    fn widget_countdown_parses_target_and_handles_empty() {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        let today = SYSTEMTIME {
            wYear: 2026,
            wMonth: 11,
            wDayOfWeek: 0,
            wDay: 22,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        let line = countdown_line("2026-12-01 发版", &today);
        assert!(line.contains("9 天"), "{line}");
        assert!(line.contains("发版"), "{line}");
        assert!(countdown_line("2026-11-22 今天", &today).contains("今天就是"));
        assert!(countdown_line("2026-11-20 已过", &today).contains("已过去 2 天"));
        assert!(countdown_line("2026-11-20", &today).contains("目标已过去 2 天"));
        assert!(countdown_line("", &today).contains("countdown.value"));
        assert!(countdown_line("garbage", &today).contains("格式"));
        assert!(countdown_line("not-a-date", &today).contains("无效"));
    }

    #[test]
    fn calendar_first_weekday_backtracks_from_today() {
        // 2026-11-01 was a Sunday, 2026-11-22 a Sunday, 2026-11-23 a Monday.
        // All three must resolve the 1st to Monday-first column 6 (Sunday).
        assert_eq!(first_weekday_of_month(0, 22), 6); // today Sun, 22nd
        assert_eq!(first_weekday_of_month(1, 23), 6); // today Mon, 23rd
        assert_eq!(first_weekday_of_month(0, 1), 6); // today IS the 1st
                                                     // 2026-12-01 was a Tuesday -> Monday-first column 1.
                                                     // e.g. today 2026-12-24 is a Thursday (Sunday-based 4).
        assert_eq!(first_weekday_of_month(4, 24), 1);
        // Defensive: day 0 must not underflow.
        assert_eq!(first_weekday_of_month(0, 0), 6);
    }

    #[cfg(windows)]
    #[test]
    fn widget_calendar_month_grid_has_weekday_header_and_today_marker() {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        let st = SYSTEMTIME {
            wYear: 2026,
            wMonth: 11,
            wDayOfWeek: 0,
            wDay: 22,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        let grid = calendar_month_grid(&st);
        assert!(grid.contains("2026年11月22日"), "{grid}");
        assert!(grid.contains("星期日"), "{grid}");
        assert!(grid.contains("[22]"), "{grid}");
        assert!(grid.lines().count() >= 7);
    }

    #[cfg(windows)]
    #[test]
    fn widget_calendar_month_grid_keeps_every_row_the_same_width() {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        // Any month whose 1st is not Monday exercises the leading pad cells.
        let st = SYSTEMTIME {
            wYear: 2026,
            wMonth: 11,
            wDayOfWeek: 0,
            wDay: 22,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        let grid = calendar_month_grid(&st);
        // Header + weekday label, then the month rows. Every full row is
        // 7 cells × 4 columns + 6 separator spaces = 34 chars; only the final
        // row may be a short remainder.
        let rows: Vec<&str> = grid.lines().skip(2).collect();
        assert!(rows.len() >= 2, "{grid}");
        for row in &rows[..rows.len() - 1] {
            assert_eq!(
                row.chars().count(),
                34,
                "row width mismatch: {row:?}\n{grid}"
            );
        }
        assert!(rows[rows.len() - 1].chars().count() <= 34, "{grid}");
    }

    #[test]
    fn reload_keeps_current_shader_when_shader_config_is_unchanged() {
        let tmp = tempdir().unwrap();
        let shader_config = test_shader_config("gradient_glossy");
        let mut config = test_config(tmp.path());
        config.renderer = RendererMode::Shader;
        config.shader = Some(shader_config.clone());

        let action = determine_reload_renderer_action(
            ActiveMode::Shader,
            true,
            Some(&shader_config),
            &config,
        );

        assert_eq!(action, ReloadRendererAction::KeepCurrentShader);
    }

    #[test]
    fn reload_applies_shader_config_when_shader_settings_change() {
        let tmp = tempdir().unwrap();
        let current_shader = test_shader_config("gradient_glossy");
        let mut config = test_config(tmp.path());
        config.renderer = RendererMode::Shader;
        config.shader = Some(ShaderConfig {
            name: "silk".to_string(),
            ..current_shader.clone()
        });

        let action = determine_reload_renderer_action(
            ActiveMode::Shader,
            true,
            Some(&current_shader),
            &config,
        );

        assert_eq!(
            action,
            ReloadRendererAction::ApplyShaderConfig(config.shader.clone().unwrap())
        );
    }

    #[test]
    fn reload_starts_shader_when_switching_from_image_mode() {
        let tmp = tempdir().unwrap();
        let shader_config = test_shader_config("gradient_glossy");
        let mut config = test_config(tmp.path());
        config.renderer = RendererMode::Shader;
        config.shader = Some(shader_config.clone());

        let action = determine_reload_renderer_action(ActiveMode::Image, false, None, &config);

        assert_eq!(action, ReloadRendererAction::StartShader(shader_config));
    }

    #[test]
    fn reload_stops_shader_when_switching_to_image_mode() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());

        let action = determine_reload_renderer_action(ActiveMode::Shader, true, None, &config);

        assert_eq!(action, ReloadRendererAction::StopShader);
    }

    #[test]
    fn creates_missing_config_with_rss_source() {
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join(".config").join("nvdesk.hcl");
        let pictures = tmp.path().join("Pictures");

        let created = ensure_config_exists_with_pictures(&config_path, &pictures).unwrap();
        assert!(created);
        assert!(config_path.exists());
        assert!(pictures.exists());

        let text = fs::read_to_string(&config_path).unwrap();
        let parsed = nvdesk_core::config::parse_from_str(&text, &config_path).unwrap();
        assert_eq!(parsed.image.sources.len(), 1);
        match &parsed.image.sources[0] {
            nvdesk_core::config::SourceConfig::Rss {
                url,
                max_items,
                download_dir,
            } => {
                assert_eq!(url, "https://mrrtt.me/atv");
                assert_eq!(max_items, &1000);
                assert!(download_dir.is_none());
            }
            _ => panic!("expected RSS source in generated config"),
        }
    }

    #[test]
    fn does_not_overwrite_existing_config() {
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join(".config").join("nvdesk.hcl");
        let pictures = tmp.path().join("Pictures");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(&config_path, "image = { timer = 300, sources = [] }\n").unwrap();

        let created = ensure_config_exists_with_pictures(&config_path, &pictures).unwrap();
        assert!(!created);
    }

    #[test]
    fn cli_defaults_to_tray_with_default_path() {
        let options = parse_cli_options(&[]).unwrap();
        assert!(options.tray_enabled);
        assert!(!options.debug_terminal);
        assert!(!options.print_version);
        assert_eq!(options.squirrel_event, None);
        assert_eq!(options.config_path.file_name().unwrap(), "nvdesk.hcl");
    }

    #[test]
    fn cli_supports_no_tray_flag() {
        let options = parse_cli_options(&["--no-tray".to_string()]).unwrap();
        assert!(!options.tray_enabled);
        assert!(!options.debug_terminal);
        assert!(!options.print_version);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_debug_flag() {
        let options = parse_cli_options(&["--debug".to_string()]).unwrap();
        assert!(options.tray_enabled);
        assert!(options.debug_terminal);
        assert!(!options.print_version);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_version_flag() {
        let options = parse_cli_options(&["--version".to_string()]).unwrap();
        assert!(!options.debug_terminal);
        assert!(options.print_version);
        assert_eq!(options.squirrel_event, None);
        assert!(options.config_path.as_os_str().is_empty());
    }

    #[test]
    fn cli_supports_version_with_no_tray() {
        let options =
            parse_cli_options(&["--version".to_string(), "--no-tray".to_string()]).unwrap();
        assert!(options.print_version);
        assert!(!options.tray_enabled);
        assert!(!options.debug_terminal);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_debug_with_version_and_no_tray() {
        let options = parse_cli_options(&[
            "--debug".to_string(),
            "--version".to_string(),
            "--no-tray".to_string(),
        ])
        .unwrap();
        assert!(options.print_version);
        assert!(!options.tray_enabled);
        assert!(options.debug_terminal);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_squirrel_install_flag() {
        let options = parse_cli_options(&["--squirrel-install".to_string()]).unwrap();
        assert_eq!(options.squirrel_event, Some(SquirrelEvent::Install));
    }

    #[test]
    fn cli_supports_squirrel_firstrun_flag() {
        let options = parse_cli_options(&["--squirrel-firstrun".to_string()]).unwrap();
        assert_eq!(options.squirrel_event, Some(SquirrelEvent::Firstrun));
    }

    #[test]
    fn cli_rejects_multiple_squirrel_flags() {
        let result = parse_cli_options(&[
            "--squirrel-install".to_string(),
            "--squirrel-updated".to_string(),
        ]);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn try_switch_once_downloads_current_rss_and_prefetches_next() {
        let server = TestServer::start();
        server.set_response(
            "/current.png",
            ResponseSpec::ok("image/png", tiny_png_bytes()),
        );
        server.set_response("/next.png", ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");
        let current = ImageCandidate::rss(
            "current".to_string(),
            server.url("/current.png"),
            download_dir.clone(),
            None,
        );
        let next = ImageCandidate::rss(
            "next".to_string(),
            server.url("/next.png"),
            download_dir,
            None,
        );

        let mut slots =
            slots_with_display_queues(vec![current, next], &[("显示器 1", &["current", "next"])]);

        let backend = RecordingBackend::default();
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::AllowDownload,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("current".to_string()));
        assert_eq!(backend.calls(), 0, "the per-monitor path is always used");
        assert_eq!(backend.batches().len(), 1);
        assert_eq!(server.hits("/current.png"), 1);

        for _ in 0..200 {
            if server.hits("/next.png") > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        assert_eq!(server.hits("/next.png"), 1);
    }

    #[tokio::test]
    async fn try_switch_once_skips_failed_rss_candidate_and_uses_next() {
        let server = TestServer::start();
        server.set_response("/good.png", ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");
        let fallback_local = tmp.path().join("fallback.png");
        fs::write(&fallback_local, tiny_png_bytes()).unwrap();

        let failed = ImageCandidate::rss(
            "failed".to_string(),
            server.url("/missing.png"),
            download_dir.clone(),
            None,
        );
        let good = ImageCandidate::rss(
            "good".to_string(),
            server.url("/good.png"),
            download_dir,
            None,
        );
        let local =
            ImageCandidate::local("local".to_string(), Origin::Directory, fallback_local, None);

        let mut slots = slots_with_display_queues(
            vec![failed, good, local],
            &[("显示器 1", &["failed", "good", "local"])],
        );

        let backend = RecordingBackend::default();
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::AllowDownload,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("good".to_string()));
        assert_eq!(backend.calls(), 0, "the per-monitor path is always used");
        assert_eq!(backend.batches().len(), 1);
        assert_eq!(server.hits("/missing.png"), 1);
        assert_eq!(server.hits("/good.png"), 1);
    }

    #[tokio::test]
    async fn try_switch_once_applies_distinct_wallpapers_per_monitor() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let img_a = tmp.path().join("a.png");
        let img_b = tmp.path().join("b.png");
        let img_c = tmp.path().join("c.png");
        for path in [&img_a, &img_b, &img_c] {
            fs::write(path, tiny_png_bytes()).unwrap();
        }

        // Three screens, each with its own pinned queue, so the batch is
        // exactly one wallpaper per monitor and all three differ.
        let mut slots = slots_with_display_queues(
            vec![
                ImageCandidate::local("a".to_string(), Origin::Directory, img_a, None),
                ImageCandidate::local("b".to_string(), Origin::Directory, img_b, None),
                ImageCandidate::local("c".to_string(), Origin::Directory, img_c, None),
            ],
            &[
                ("显示器 1", &["a"]),
                ("显示器 2", &["b"]),
                ("显示器 3", &["c"]),
            ],
        );

        let backend = RecordingBackend::with_monitors(3);
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::AllowDownload,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("a".to_string()));
        assert_eq!(
            backend.calls(),
            0,
            "per-monitor mode must not use the legacy single-wallpaper path"
        );
        let batches = backend.batches();
        assert_eq!(batches.len(), 1, "one set_wallpapers call expected");
        assert_eq!(batches[0].len(), 3, "one wallpaper per monitor expected");
        assert!(batches[0].iter().all(|p| p.exists()));
    }

    /// One display's rotation clock firing changes only that display: the tick
    /// path applies a single wallpaper instead of re-batching the desktop.
    #[tokio::test]
    async fn one_displays_clock_changes_only_that_display() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let img_a = tmp.path().join("a.png");
        let img_b = tmp.path().join("b.png");
        for path in [&img_a, &img_b] {
            fs::write(path, tiny_png_bytes()).unwrap();
        }

        let mut slots = slots_with_display_queues(
            vec![
                ImageCandidate::local("a".to_string(), Origin::Directory, img_a, None),
                ImageCandidate::local("b".to_string(), Origin::Directory, img_b.clone(), None),
            ],
            &[("显示器 1", &["a"]), ("显示器 2", &["b"])],
        );

        let backend = RecordingBackend::with_monitors(2);
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::AllowDownload,
            Some(&["显示器 2".to_string()]),
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("b".to_string()));
        assert_eq!(backend.calls(), 1, "only the due display is applied");
        assert!(backend.batches().is_empty(), "no whole-desktop batch");
        assert_eq!(backend.single_calls(), vec![img_b]);
    }

    /// Two displays with their own cursors advance independently: every pass
    /// moves both screens and neither consumes the other's queue.
    #[tokio::test]
    async fn displays_advance_their_own_cursors() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let img_a = tmp.path().join("a.png");
        let img_b = tmp.path().join("b.png");
        let img_c = tmp.path().join("c.png");
        for path in [&img_a, &img_b, &img_c] {
            fs::write(path, tiny_png_bytes()).unwrap();
        }

        let mut slots = slots_with_display_queues(
            vec![
                ImageCandidate::local("a".to_string(), Origin::Directory, img_a.clone(), None),
                ImageCandidate::local("b".to_string(), Origin::Directory, img_b.clone(), None),
                ImageCandidate::local("c".to_string(), Origin::Directory, img_c.clone(), None),
            ],
            &[("显示器 1", &["a", "b"]), ("显示器 2", &["b", "c"])],
        );

        let backend = RecordingBackend::with_monitors(2);
        for expected in [
            vec![img_a.clone(), img_b.clone()],
            vec![img_b.clone(), img_c.clone()],
        ] {
            try_switch_once(
                &mut slots,
                &cache,
                &backend,
                &Sink::Shell,
                &config,
                SwitchMode::CachedOnly,
                None,
            )
            .await
            .unwrap();
            assert_eq!(backend.batches().last().cloned(), Some(expected));
        }
    }

    /// A backend with fixed, non-default display ids, so a test's collection
    /// binding cannot leak into the other tests' default-named displays.
    struct KeyedBackend {
        keys: Vec<String>,
        batches: Mutex<Vec<Vec<PathBuf>>>,
    }

    impl KeyedBackend {
        fn new(keys: &[&str]) -> Self {
            Self {
                keys: keys.iter().map(|key| (*key).to_string()).collect(),
                batches: Mutex::new(Vec::new()),
            }
        }

        fn batches(&self) -> Vec<Vec<PathBuf>> {
            self.batches.lock().unwrap().clone()
        }
    }

    impl WallpaperBackend for KeyedBackend {
        fn set_wallpaper(&self, path: &Path) -> Result<()> {
            assert!(path.exists());
            self.batches.lock().unwrap().push(vec![path.to_path_buf()]);
            Ok(())
        }

        fn monitor_count(&self) -> Result<usize> {
            Ok(self.keys.len())
        }

        fn monitor_ids(&self) -> Result<Vec<String>> {
            Ok(self.keys.clone())
        }

        fn set_wallpapers(&self, wallpapers: &[&Path]) -> Result<()> {
            for path in wallpapers {
                assert!(path.exists());
            }
            self.batches
                .lock()
                .unwrap()
                .push(wallpapers.iter().map(|p| p.to_path_buf()).collect());
            Ok(())
        }
    }

    /// A display bound to a collection must draw its wallpaper from that
    /// collection first, while an unbound display keeps drawing from the
    /// shared queue. PNG sources pass the pipeline through unchanged, so the
    /// applied batch names the exact source files.
    #[tokio::test]
    async fn switch_prefers_a_bound_displays_own_collection() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let collection_dir = tmp.path().join("collection");
        fs::create_dir_all(&collection_dir).unwrap();
        let in_a = collection_dir.join("in-a.png");
        let in_b = collection_dir.join("in-b.png");
        let outside = tmp.path().join("outside.png");
        for path in [&in_a, &in_b, &outside] {
            fs::write(path, tiny_png_bytes()).unwrap();
        }
        config.image.sources = vec![nvdesk_core::config::SourceConfig::Directory {
            path: collection_dir.clone(),
            recursive: true,
            extensions: None,
        }];

        // The bound display's own queue holds its collection; the other screen
        // draws from a queue of its own.
        let mut slots = slots_with_display_queues(
            vec![
                ImageCandidate::local("in-a".to_string(), Origin::Directory, in_a.clone(), None),
                ImageCandidate::local(
                    "outside".to_string(),
                    Origin::Directory,
                    outside.clone(),
                    None,
                ),
                ImageCandidate::local("in-b".to_string(), Origin::Directory, in_b, None),
            ],
            &[("bound-test-0", &["in-a"]), ("bound-test-1", &["outside"])],
        );

        // Display "bound-test-0" was manually switched to a wallpaper from the
        // collection folder before, so it follows that collection now; the
        // other display follows nothing.
        let collection =
            nvdesk_core::monitor_collections::collection_id_for_path(&in_a, &config.image.sources);
        nvdesk_core::state::record_monitor_apply(
            "bound-test-0",
            "测试屏",
            &in_a.to_string_lossy(),
            Some(collection),
        );

        let backend = KeyedBackend::new(&["bound-test-0", "bound-test-1"]);
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::AllowDownload,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("in-a".to_string()));
        let batches = backend.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0],
            vec![in_a.clone(), outside],
            "the bound display draws from its collection, the unbound one from the shared queue"
        );

        nvdesk_core::state::forget_monitor_collections("bound-test-0");
        nvdesk_core::state::clear_monitor_history("bound-test-0");
    }

    /// When a display's collection holds nothing on disk yet, the shared queue
    /// must still fill the display instead of leaving it untouched.
    #[tokio::test]
    async fn bound_display_falls_back_to_the_shared_queue() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let outside = tmp.path().join("outside.png");
        fs::write(&outside, tiny_png_bytes()).unwrap();
        config.image.sources = vec![nvdesk_core::config::SourceConfig::Directory {
            path: tmp.path().join("empty-collection"),
            recursive: true,
            extensions: None,
        }];

        let mut slots = slot_store_with_state(
            vec![ImageCandidate::local(
                "outside".to_string(),
                Origin::Directory,
                outside.clone(),
                None,
            )],
            &nvdesk_core::state::PersistedState {
                remaining_queue: vec!["outside".to_string()],
                shown_ids: Vec::new(),
                last_image_id: None,
                favorites: Vec::new(),
                blocked_cache_keys: Vec::new(),
                monitor_profiles: Vec::new(),
                monitor_order: Vec::new(),
                wallpaper_order: Vec::new(),
                wallpaper_usage: Vec::new(),
                slots: Vec::new(),
            },
        );

        // The display follows a collection with no candidates in the pool.
        nvdesk_core::state::record_monitor_apply(
            "fallback-test-0",
            "测试屏",
            "C:/nowhere/gone.png",
            Some("dir:c:/nowhere".to_string()),
        );

        let backend = KeyedBackend::new(&["fallback-test-0"]);
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::AllowDownload,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("outside".to_string()));
        let batches = backend.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0], vec![outside]);

        nvdesk_core::state::forget_monitor_collections("fallback-test-0");
        nvdesk_core::state::clear_monitor_history("fallback-test-0");
    }

    #[tokio::test]
    async fn instant_switch_uses_cached_files_without_touching_the_network() {
        let server = TestServer::start();
        server.set_response(
            "/fetched.png",
            ResponseSpec::ok("image/png", tiny_png_bytes()),
        );

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");
        fs::create_dir_all(&download_dir).unwrap();

        // One remote candidate whose file is already in the download cache ...
        let cached_url = server.url("/cached.png");
        fs::write(
            cached_wallpaper_path(&download_dir, &cached_url),
            tiny_png_bytes(),
        )
        .unwrap();
        let cached =
            ImageCandidate::rss("cached".to_string(), cached_url, download_dir.clone(), None);
        // ... and one that would need a download. It sits first in the queue.
        let uncached = ImageCandidate::rss(
            "uncached".to_string(),
            server.url("/fetched.png"),
            download_dir,
            None,
        );

        let mut slots = slots_with_display_queues(
            vec![uncached, cached],
            &[("显示器 1", &["uncached", "cached"])],
        );

        let backend = RecordingBackend::default();
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::CachedOnly,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("cached".to_string()));
        assert_eq!(
            server.hits("/fetched.png"),
            0,
            "an interactive switch must not download anything"
        );
        assert_eq!(
            backend.batches().len(),
            1,
            "the cached file is applied right away"
        );

        // The candidate that was skipped is not burnt: it is still queued for
        // that display, so a later switch picks it up once the prefetch has it.
        assert_eq!(
            slots.slot_upcoming_ids("显示器 1", 10),
            vec!["uncached".to_string()]
        );
    }

    #[tokio::test]
    async fn instant_switch_falls_back_to_download_when_nothing_is_cached() {
        let server = TestServer::start();
        server.set_response("/only.png", ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");

        let only = ImageCandidate::rss(
            "only".to_string(),
            server.url("/only.png"),
            download_dir,
            None,
        );
        let mut slots = slot_store_with_state(
            vec![only],
            &nvdesk_core::state::PersistedState {
                remaining_queue: vec!["only".to_string()],
                shown_ids: Vec::new(),
                last_image_id: None,
                favorites: Vec::new(),
                blocked_cache_keys: Vec::new(),
                monitor_profiles: Vec::new(),
                monitor_order: Vec::new(),
                wallpaper_order: Vec::new(),
                wallpaper_usage: Vec::new(),
                slots: Vec::new(),
            },
        );

        let backend = RecordingBackend::default();
        let selected = try_switch_once(
            &mut slots,
            &cache,
            &backend,
            &Sink::Shell,
            &config,
            SwitchMode::CachedOnly,
            None,
        )
        .await
        .unwrap();

        assert_eq!(selected, Some("only".to_string()));
        assert_eq!(server.hits("/only.png"), 1);
    }

    #[tokio::test]
    async fn background_prefetch_pulls_upcoming_wallpapers_off_the_switch_path() {
        let server = TestServer::start();
        for path in ["/one.png", "/two.png", "/three.png", "/already.png"] {
            server.set_response(path, ResponseSpec::ok("image/png", tiny_png_bytes()));
        }

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let _cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");

        // One candidate is already in the download cache: the pump must leave
        // it alone instead of re-fetching it.
        let cached_url = server.url("/already.png");
        fs::create_dir_all(&download_dir).unwrap();
        fs::write(
            cached_wallpaper_path(&download_dir, &cached_url),
            tiny_png_bytes(),
        )
        .unwrap();

        let slots = slot_store_with_state(
            ["/one.png", "/two.png", "/three.png", "/already.png"]
                .iter()
                .map(|path| {
                    ImageCandidate::rss(
                        path.trim_start_matches('/').to_string(),
                        server.url(path),
                        download_dir.clone(),
                        None,
                    )
                })
                .collect(),
            &nvdesk_core::state::PersistedState {
                remaining_queue: vec![
                    "one".to_string(),
                    "two".to_string(),
                    "three".to_string(),
                    "already".to_string(),
                ],
                shown_ids: Vec::new(),
                last_image_id: None,
                favorites: Vec::new(),
                blocked_cache_keys: Vec::new(),
                monitor_profiles: Vec::new(),
                monitor_order: Vec::new(),
                wallpaper_order: Vec::new(),
                wallpaper_usage: Vec::new(),
                slots: Vec::new(),
            },
        );

        spawn_remote_prefetch(
            slots.all_candidates(),
            &_cache,
            nvdesk_core::config::OutputFormat::Png,
            90,
            0,
        );

        for _ in 0..200 {
            if ["/one.png", "/two.png", "/three.png"]
                .iter()
                .all(|path| server.hits(path) > 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        for path in ["/one.png", "/two.png", "/three.png"] {
            assert_eq!(
                server.hits(path),
                1,
                "{path} should be prefetched exactly once"
            );
        }
        assert_eq!(
            server.hits("/already.png"),
            0,
            "an image that is already cached must not be downloaded again"
        );
    }

    /// Name the download cache gives a remote image: `blake3(url).<ext>`.
    fn cached_wallpaper_path(download_dir: &Path, image_url: &str) -> PathBuf {
        let hash = blake3::hash(image_url.as_bytes()).to_hex().to_string();
        download_dir.join(format!("{hash}.png"))
    }

    #[derive(Default)]
    struct RecordingBackend {
        calls: Mutex<Vec<PathBuf>>,
        batches: Mutex<Vec<Vec<PathBuf>>>,
        monitors: Mutex<Option<usize>>,
    }

    impl RecordingBackend {
        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn with_monitors(monitors: usize) -> Self {
            let backend = Self::default();
            *backend.monitors.lock().unwrap() = Some(monitors);
            backend
        }

        fn batches(&self) -> Vec<Vec<PathBuf>> {
            self.batches.lock().unwrap().clone()
        }

        fn single_calls(&self) -> Vec<PathBuf> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl WallpaperBackend for RecordingBackend {
        fn set_wallpaper(&self, path: &Path) -> Result<()> {
            assert!(path.exists());
            self.calls.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }

        fn monitor_count(&self) -> Result<usize> {
            Ok(self.monitors.lock().unwrap().unwrap_or(1))
        }

        fn set_wallpapers(&self, wallpapers: &[&Path]) -> Result<()> {
            for path in wallpapers {
                assert!(path.exists());
            }
            self.batches
                .lock()
                .unwrap()
                .push(wallpapers.iter().map(|p| p.to_path_buf()).collect());
            Ok(())
        }
    }

    #[test]
    fn media_slot_command_addresses_the_right_display() {
        use nvdesk_bridge::abi::{
            NV_EFFECT_CLOUDS, NV_EFFECT_NONE, NV_EFFECT_RAIN, NV_SET_MEDIA_FLAGS_CLOUDS,
            NV_SET_MEDIA_SLOT,
        };
        use nvdesk_core::config::VideoEffect;

        let cmd = media_slot_cmd(Path::new(r"C:\pics\a.jpg"), 2, VideoEffect::Clouds, 1500);
        assert_eq!(cmd.type_, NV_SET_MEDIA_SLOT);
        assert_eq!(cmd.monitor, 3, "slots are 1-based display indices");
        assert_eq!(cmd.path_str(), r"C:\pics\a.jpg");
        assert_eq!(cmd.rgba, NV_EFFECT_CLOUDS, "the effect id rides in rgba");
        assert_eq!(
            cmd.flags & NV_SET_MEDIA_FLAGS_CLOUDS,
            NV_SET_MEDIA_FLAGS_CLOUDS,
            "clouds also keep the legacy bit for older engines"
        );
        assert_eq!(cmd.a[3], 1500);

        // A different overlay travels by id alone.
        let rain = media_slot_cmd(Path::new(r"C:\pics\r.jpg"), 1, VideoEffect::Rain, 800);
        assert_eq!(rain.rgba, NV_EFFECT_RAIN);
        assert_eq!(rain.flags, 0);
        assert_eq!(rain.a[3], 800);

        // No effect at all: a deliberately still frame.
        let plain = media_slot_cmd(Path::new(r"C:\pics\b.jpg"), 0, VideoEffect::None, 900);
        assert_eq!(plain.monitor, 1);
        assert_eq!(plain.rgba, NV_EFFECT_NONE);
        assert_eq!(plain.flags, 0);
        assert_eq!(plain.a[3], 0);

        // An out-of-range speed is clamped instead of reaching the engine raw.
        assert_eq!(
            media_slot_cmd(Path::new("x"), 0, VideoEffect::Snow, 9000).a[3],
            4000
        );
    }

    fn healed(seconds_ago: u64) -> Option<std::time::Instant> {
        Some(std::time::Instant::now() - Duration::from_secs(seconds_ago))
    }

    #[test]
    fn a_lost_engine_with_known_wallpapers_is_healed_once() {
        let never = None;
        assert!(
            should_heal(0, 3, never),
            "an engine with no slots while we know three wallpapers"
        );
        assert!(
            !should_heal(2, 3, never),
            "a healthy engine must be left alone"
        );
        assert!(
            !should_heal(0, 0, never),
            "nothing to restore is not worth a pass"
        );
        // Cooldown: just restored, so the next poll waits.
        assert!(!should_heal(0, 3, healed(5)));
        assert!(
            should_heal(0, 3, healed(31)),
            "after the cooldown it retries"
        );
    }

    /// A manual pick reaches every display through the shell backend and is
    /// remembered per display (clock armed, history recorded).
    #[test]
    fn a_manual_pick_applies_to_every_display() {
        let tmp = tempdir().unwrap();
        let img = tmp.path().join("pick.png");
        fs::write(&img, tiny_png_bytes()).unwrap();
        let config = test_config(tmp.path());
        let backend = RecordingBackend::with_monitors(2);
        let no_renderer: Option<VideoRenderer> = None;
        let mut slots = SlotStore::new();

        apply_manual_wallpaper(
            ActiveMode::Image,
            &img,
            None,
            &backend,
            &no_renderer,
            &mut slots,
            &config,
        )
        .unwrap();

        assert_eq!(backend.batches().len(), 1, "one whole-desktop batch");
        assert_eq!(backend.batches()[0].len(), 1, "the same picture everywhere");
        let later = std::time::Instant::now() + Duration::from_secs(400);
        assert_eq!(
            slots.due_keys(later).len(),
            2,
            "both displays got their clock restarted"
        );
    }

    /// Addressing one display must not touch the others.
    #[test]
    fn a_manual_pick_on_one_display_leaves_the_other_alone() {
        let tmp = tempdir().unwrap();
        let img = tmp.path().join("pick.png");
        fs::write(&img, tiny_png_bytes()).unwrap();
        let config = test_config(tmp.path());
        let backend = RecordingBackend::with_monitors(2);
        let no_renderer: Option<VideoRenderer> = None;
        let mut slots = SlotStore::new();

        apply_manual_wallpaper(
            ActiveMode::Image,
            &img,
            Some("显示器 2"),
            &backend,
            &no_renderer,
            &mut slots,
            &config,
        )
        .unwrap();

        assert_eq!(backend.calls(), 1, "only the addressed display is applied");
        assert!(backend.batches().is_empty(), "no whole-desktop batch");
        let later = std::time::Instant::now() + Duration::from_secs(400);
        assert_eq!(slots.due_keys(later), vec!["显示器 2".to_string()]);
    }

    /// An unknown display id is an error, not a silent no-op.
    #[test]
    fn a_manual_pick_on_a_missing_display_is_an_error() {
        let tmp = tempdir().unwrap();
        let img = tmp.path().join("pick.png");
        fs::write(&img, tiny_png_bytes()).unwrap();
        let config = test_config(tmp.path());
        let backend = RecordingBackend::with_monitors(1);
        let no_renderer: Option<VideoRenderer> = None;
        let mut slots = SlotStore::new();

        assert!(apply_manual_wallpaper(
            ActiveMode::Image,
            &img,
            Some("gone"),
            &backend,
            &no_renderer,
            &mut slots,
            &config,
        )
        .is_err());
    }

    /// `screenEffects` is positional: entry i belongs to display i+1 in the
    /// engine's numbering, and screens past the list keep the global effect.
    #[test]
    fn each_screen_can_carry_its_own_effect() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        config.video.effect = nvdesk_core::config::VideoEffect::Clouds;
        config.video.screen_effects = vec![
            nvdesk_core::config::VideoEffect::Rain,
            nvdesk_core::config::VideoEffect::None,
        ];

        assert_eq!(
            effect_for_display(&config, 1),
            nvdesk_core::config::VideoEffect::Rain
        );
        assert_eq!(
            effect_for_display(&config, 2),
            nvdesk_core::config::VideoEffect::None
        );
        assert_eq!(
            effect_for_display(&config, 3),
            nvdesk_core::config::VideoEffect::Clouds,
            "screens without an entry fall back to the global effect"
        );
    }

    /// A switch pass pushes exactly one slot command per display it picked for,
    /// addressed by the display's 1-based index.
    #[test]
    fn engine_slots_get_one_command_per_display() {
        use nvdesk_bridge::abi::NV_SET_MEDIA_FLAGS_CLOUDS;

        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        config.video.effect = nvdesk_core::config::VideoEffect::Clouds;
        config.video.effect_speed = 1500;

        let applied = vec![(0, PathBuf::from("a.jpg")), (2, PathBuf::from("c.jpg"))];
        let mut sent = Vec::new();
        push_display_slots(
            &mut |cmd| {
                sent.push(*cmd);
                Ok(())
            },
            &applied,
            &config,
        )
        .unwrap();

        assert_eq!(sent.len(), 2, "one command per display, nothing else");
        assert_eq!(sent[0].type_, nvdesk_bridge::abi::NV_SET_MEDIA_SLOT);
        assert_eq!(sent[0].monitor, 1);
        assert_eq!(sent[0].path_str(), "a.jpg");
        assert_eq!(sent[1].monitor, 3, "the index is 1-based per display");
        assert_eq!(sent[1].path_str(), "c.jpg");
        for cmd in &sent {
            assert_eq!(
                cmd.flags & NV_SET_MEDIA_FLAGS_CLOUDS,
                NV_SET_MEDIA_FLAGS_CLOUDS
            );
            assert_eq!(cmd.a[3], 1500);
        }
    }

    /// A failing send stops the pass instead of silently skipping screens.
    #[test]
    fn a_failing_slot_send_reports_the_error() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let applied = vec![(0, PathBuf::from("a.jpg"))];
        let mut calls = 0_usize;
        let result = push_display_slots(
            &mut |_cmd| {
                calls += 1;
                Err(anyhow::anyhow!("pipe gone"))
            },
            &applied,
            &config,
        );
        assert!(result.is_err());
        assert_eq!(calls, 1, "the failing display was attempted");
    }

    #[test]
    fn per_display_rotation_follows_the_renderer() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        assert!(rotates_per_display(ActiveMode::Image, &config));
        assert!(!rotates_per_display(ActiveMode::Shader, &config));

        // Still-wallpaper media mode rotates; a configured video playlist owns
        // the single media path and must be left alone.
        assert!(rotates_per_display(ActiveMode::Video, &config));
        config
            .video
            .sources
            .push(nvdesk_core::config::VideoSourceConfig::Directory {
                path: PathBuf::from("videos"),
                recursive: true,
            });
        assert!(!rotates_per_display(ActiveMode::Video, &config));
    }

    /// A slot store with one shared queue: the shape these tests had before
    /// per-display slots existed (a single rotation manager).
    fn slot_store_with_state(candidates: Vec<ImageCandidate>, state: &PersistedState) -> SlotStore {
        let mut slots = SlotStore::new();
        slots.rebuild_pools(candidates);
        slots.restore_shared_queue(&state.remaining_queue, &state.shown_ids);
        slots
    }

    /// A slot store whose per-display queues are pinned, so a test says exactly
    /// what each screen shows instead of depending on the cycle shuffle.
    fn slots_with_display_queues(
        candidates: Vec<ImageCandidate>,
        queues: &[(&str, &[&str])],
    ) -> SlotStore {
        let mut slots = SlotStore::new();
        slots.rebuild_pools(candidates);
        let saved: Vec<PersistedSlot> = queues
            .iter()
            .map(|(key, queue)| PersistedSlot {
                monitor_key: (*key).to_string(),
                monitor_name: String::new(),
                remaining_queue: queue.iter().map(|id| (*id).to_string()).collect(),
                shown_ids: Vec::new(),
                last_path: None,
            })
            .collect();
        slots.restore_slots(&saved);
        slots
    }

    fn test_config(base: &Path) -> NvdeskConfig {
        NvdeskConfig {
            image: ImageConfig {
                timer: Duration::from_secs(300),
                remote_update_timer: Duration::from_secs(3600),
                sources: Vec::new(),
                format: OutputFormat::Png,
                jpeg_quality: 90,
            },
            updater: UpdaterConfig {
                enabled: false,
                check_interval: Duration::from_secs(6 * 3600),
                feed_url: "https://github.com/hmerritt/nvdesk/releases/latest/download".to_string(),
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

    fn test_shader_config(name: &str) -> ShaderConfig {
        ShaderConfig {
            name: name.to_string(),
            target_fps: 60,
            idle_fps: 15,
            resolution: 100,
            mouse_enabled: false,
            desktop_scope: ShaderDesktopScope::Virtual,
            color_space: ShaderColorSpace::Unorm,
        }
    }

    fn tiny_png_bytes() -> Vec<u8> {
        let image: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(1, 1, Rgba([10, 20, 30, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn hcl_editor_flips_an_inline_section_and_keeps_the_rest() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nvdesk.hcl");
        fs::write(
            &path,
            "updater = { enabled = true, checkInterval = \"6h\" }\nstocks = { enabled = false, align = \"top_right\", monitor = 0, value = \"1.000001\" }\n",
        )
        .expect("write config");

        set_hcl_section_enabled(&path, "stocks", true).expect("flip stocks");

        let text = fs::read_to_string(&path).expect("read config");
        assert!(text.contains("stocks = { enabled = true"), "{text}");
        assert!(text.contains("align = \"top_right\""), "{text}");
        assert!(text.contains("value = \"1.000001\""), "{text}");
        // the unrelated section keeps its own value
        assert!(text.contains("updater = { enabled = true"), "{text}");
    }

    #[test]
    fn hcl_editor_uncomments_a_template_block() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nvdesk.hcl");
        fs::write(
            &path,
            "#lyrics = {\n#\tenabled = false\n#\talign = \"bottom_center\"\n#}\n",
        )
        .expect("write config");

        set_hcl_section_enabled(&path, "lyrics", true).expect("flip lyrics");

        let text = fs::read_to_string(&path).expect("read config");
        assert!(text.contains("lyrics = {"), "{text}");
        assert!(text.contains("\tenabled = true"), "{text}");
        assert!(text.contains("align = \"bottom_center\""), "{text}");
        assert!(!text.contains("#lyrics"), "{text}");
        assert!(!text.contains("#\tenabled"), "{text}");
    }

    #[test]
    fn hcl_editor_appends_a_missing_section() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nvdesk.hcl");
        fs::write(&path, "updater = { enabled = true }\n").expect("write config");

        set_hcl_section_enabled(&path, "stocks", true).expect("add stocks");

        let text = fs::read_to_string(&path).expect("read config");
        assert!(text.contains("stocks = { enabled = true }"), "{text}");
    }

    #[test]
    fn hcl_editor_inserts_the_key_when_the_section_has_none() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nvdesk.hcl");
        fs::write(&path, "stocks = { align = \"top_right\" }\n").expect("write config");

        set_hcl_section_enabled(&path, "stocks", true).expect("flip stocks");

        let text = fs::read_to_string(&path).expect("read config");
        assert!(text.contains("enabled = true"), "{text}");
        assert!(text.contains("align = \"top_right\""), "{text}");
    }

    #[test]
    fn hcl_editor_result_parses_with_the_real_config_parser() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nvdesk.hcl");
        fs::write(
            &path,
            "#stocks = { enabled = false, align = \"top_right\", monitor = 0, refresh_sec = 60, value = \"1.000001\" }\n",
        )
        .expect("write config");

        set_hcl_section_enabled(&path, "stocks", true).expect("flip stocks");

        let loaded =
            nvdesk_core::config::load_from_path_with_warnings(&path).expect("parse config");
        assert!(loaded.config.stocks.enabled);
        assert_eq!(loaded.config.stocks.value, "1.000001");
        assert_eq!(loaded.config.stocks.refresh_sec, 60);
    }

    #[cfg(windows)]
    #[test]
    fn desktop_engine_follows_the_tray() {
        // The wallpaper band and the widget cards are nvdesk furniture on the
        // desktop: without the tray icon nobody can control them, so they
        // must not come up at all.
        assert!(desktop_engine_allowed(true));
        assert!(!desktop_engine_allowed(false));
    }

    #[cfg(windows)]
    #[test]
    fn no_tray_keeps_the_desktop_components_off() {
        let dir = tempdir().expect("tempdir");
        let mut config = test_config(dir.path());
        config.proctop.enabled = true;

        let mut video: Option<VideoRenderer> = None;
        let mut overlay: Option<VideoRenderer> = None;
        reconcile_engine_sessions(
            &mut video,
            &mut overlay,
            ActiveMode::Image,
            &config,
            desktop_engine_allowed(false),
        );

        assert!(overlay.is_none(), "the widget overlay must not start without a tray");
        assert!(video.is_none(), "the video session must not start without a tray");
    }
}
