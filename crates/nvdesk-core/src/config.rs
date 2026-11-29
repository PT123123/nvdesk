use crate::errors::Result;
use anyhow::{bail, Context};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_TIMER_SECS: u64 = 300;
const DEFAULT_REMOTE_UPDATE_TIMER_SECS: u64 = 3600;
const DEFAULT_UPDATER_CHECK_INTERVAL_SECS: u64 = 6 * 3600;
const MIN_TIMER_SECS: u64 = 5;
const MIN_REMOTE_UPDATE_SECS: u64 = 30;
const MIN_UPDATER_CHECK_INTERVAL_SECS: u64 = 10 * 60;
const DEFAULT_JPEG_QUALITY: u8 = 90;
/// How many images one auxiliary RSS feed surfaces in the preview tab.
const DEFAULT_RSS_FEED_ITEMS: usize = 24;
const MAX_RSS_FEED_ITEMS: usize = 200;
const DEFAULT_SHADER_TARGET_FPS: u16 = 30;
const DEFAULT_SHADER_IDLE_FPS: u16 = 15;
const DEFAULT_SHADER_RESOLUTION_PERCENT: u8 = 100;
const DEFAULT_SHADER_NAME: &str = "gradient_glossy";
const LEGACY_SHADER_NAME: &str = "gradient_shader";
const DEFAULT_SHADER_COLOR_SPACE: ShaderColorSpace = ShaderColorSpace::Unorm;
const DEFAULT_MAX_CACHE_MB: u64 = 1024;
const DEFAULT_MAX_CACHE_AGE_DAYS: u64 = 30;
const DEFAULT_UPDATER_FEED_URL: &str =
    "https://github.com/hmerritt/nvdesk/releases/latest/download";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    Jpg,
    Png,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Png => "png",
        }
    }
}

/// What a double-click on the tray icon does.
///
/// Defaults to `Picker` (open the main window); the other option, `Next`,
/// switches to the next wallpaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TrayDoubleClickAction {
    #[default]
    Picker,
    Next,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RendererMode {
    Image,
    Shader,
    /// nvdesk C++ engine drives the desktop (video wallpaper + widgets).
    Video,
}

/// Where a text widget (clock/lyrics) sits on the desktop. Values mirror the
/// engine's NvAlign so the bridge can forward them 1:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WidgetAlign {
    #[default]
    BottomCenter,
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl WidgetAlign {
    pub fn to_nv(self) -> i32 {
        match self {
            Self::BottomCenter => 0,
            Self::TopLeft => 1,
            Self::TopCenter => 2,
            Self::TopRight => 3,
            Self::BottomLeft => 4,
            Self::BottomRight => 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShaderDesktopScope {
    Virtual,
    Primary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShaderColorSpace {
    Unorm,
    Srgb,
}

#[derive(Debug, Clone, Deserialize)]
struct RawShaderConfig {
    name: Option<Lenient<String>>,
    target_fps: Option<Lenient<u16>>,
    idle_fps: Option<Lenient<u16>>,
    resolution: Option<Lenient<u8>>,
    mouse_enabled: Option<Lenient<bool>>,
    desktop_scope: Option<Lenient<ShaderDesktopScope>>,
    color_space: Option<Lenient<ShaderColorSpace>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

fn default_recursive() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RawSourceConfig {
    File {
        path: PathBuf,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
    Directory {
        path: PathBuf,
        #[serde(default = "default_recursive")]
        recursive: bool,
        extensions: Option<Vec<String>>,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
    Rss {
        url: String,
        /// Both `max_items` and the `maxItems` the UI writes are accepted; the
        /// wallhaven source has always used the camelCase key.
        #[serde(alias = "maxItems")]
        max_items: Option<usize>,
        download_dir: Option<PathBuf>,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
    Wallhaven {
        query: Option<String>,
        categories: Option<String>,
        purity: Option<String>,
        sorting: Option<String>,
        #[serde(rename = "topRange")]
        top_range: Option<String>,
        atleast: Option<String>,
        /// Aspect ratios accepted by the API as a comma list, e.g. `16x9,32x9`.
        ratios: Option<String>,
        /// File formats accepted by the API as a comma list, e.g. `jpeg,webp`.
        formats: Option<String>,
        /// Dominant colour as a hex code (`0066cc`) or `random`.
        colors: Option<String>,
        /// Result order: `desc` or `asc`.
        order: Option<String>,
        #[serde(rename = "maxItems")]
        max_items: Option<usize>,
        #[serde(rename = "apiKey")]
        api_key: Option<String>,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
    Bing {
        /// Both `max_items` and the `maxItems` the UI writes are accepted.
        #[serde(alias = "maxItems")]
        max_items: Option<usize>,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
    Pixabay {
        query: Option<String>,
        /// `latest` or `popular`; anything else degrades to `latest`.
        order: Option<String>,
        #[serde(rename = "maxItems", alias = "max_items")]
        max_items: Option<usize>,
        #[serde(rename = "apiKey", alias = "api_key")]
        api_key: Option<String>,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum DurationInput {
    Seconds(u64),
    Text(String),
}

#[derive(Debug, Clone, Deserialize)]
struct RawImageConfig {
    timer: Option<Lenient<DurationInput>>,
    #[serde(rename = "remoteUpdateTimer")]
    remote_update_timer: Option<Lenient<DurationInput>>,
    sources: Option<Lenient<Vec<Lenient<RawSourceConfig>>>>,
    format: Option<Lenient<OutputFormat>>,
    jpeg_quality: Option<Lenient<u8>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawRssFeed {
    url: String,
    title: Option<String>,
    #[serde(rename = "maxItems")]
    max_items: Option<usize>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawUpdaterConfig {
    enabled: Option<Lenient<bool>>,
    #[serde(rename = "checkInterval")]
    check_interval: Option<Lenient<DurationInput>>,
    #[serde(rename = "feedUrl")]
    feed_url: Option<Lenient<String>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawConfig {
    image: Option<Lenient<RawImageConfig>>,
    updater: Option<Lenient<RawUpdaterConfig>>,
    /// Auxiliary feeds used by the RSS tab for previewing; they only join the
    /// rotation once promoted into `image.sources`.
    #[serde(rename = "rssFeeds")]
    rss_feeds: Option<Lenient<Vec<Lenient<RawRssFeed>>>>,
    cache_dir: Option<Lenient<PathBuf>>,
    state_file: Option<Lenient<PathBuf>>,
    log_level: Option<Lenient<String>>,
    max_cache_mb: Option<Lenient<u64>>,
    max_cache_age_days: Option<Lenient<u64>>,
    renderer: Option<Lenient<RendererMode>>,
    shader: Option<Lenient<RawShaderConfig>>,
    video: Option<Lenient<RawVideoConfig>>,
    lyrics: Option<Lenient<RawLyricsConfig>>,
    clock: Option<Lenient<RawClockConfig>>,
    weather: Option<Lenient<RawWeatherConfig>>,
    organizer: Option<Lenient<RawOrganizerConfig>>,
    note: Option<Lenient<RawNoteConfig>>,
    sysmon: Option<Lenient<RawSysmonConfig>>,
    // Additional desktop widgets (all share one config shape).
    calendar: Option<Lenient<RawDesktopWidgetConfig>>,
    network: Option<Lenient<RawDesktopWidgetConfig>>,
    disk: Option<Lenient<RawDesktopWidgetConfig>>,
    uptime: Option<Lenient<RawDesktopWidgetConfig>>,
    countdown: Option<Lenient<RawDesktopWidgetConfig>>,
    battery: Option<Lenient<RawDesktopWidgetConfig>>,
    stocks: Option<Lenient<RawDesktopWidgetConfig>>,
    proctop: Option<Lenient<RawDesktopWidgetConfig>>,
    proxy: Option<Lenient<String>>,
    tray_double_click: Option<Lenient<TrayDoubleClickAction>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawVideoConfig {
    path: Option<Lenient<PathBuf>>,
    muted: Option<Lenient<bool>>,
    volume: Option<Lenient<u32>>,
    pause_fullscreen: Option<Lenient<bool>>,
    pause_lock: Option<Lenient<bool>>,
    pause_monitor_off: Option<Lenient<bool>>,
    pause_battery: Option<Lenient<bool>>,
    pause_remote: Option<Lenient<bool>>,
    force_raised_render: Option<Lenient<bool>>,
    /// Playlist sources for the video wallpaper. Each entry is a tagged
    /// object (`{ type = "directory" | "pixabay", … }`), mirroring the shape
    /// of `image.sources`.
    sources: Option<Lenient<Vec<Lenient<RawVideoSourceConfig>>>>,
    /// Minutes between automatic playlist advances; 0 disables the timer.
    #[serde(rename = "rotateMin", alias = "rotate_min")]
    rotate_min: Option<Lenient<u32>>,
    /// Prefer real video files over the still images that ride the same
    /// playlist. Stills stay reachable as a fallback (and through manual
    /// applies), so a folder of photos does not freeze the desktop.
    #[serde(rename = "preferMotion", alias = "prefer_motion")]
    prefer_motion: Option<Lenient<bool>>,
    /// Overlay effect drawn on top of the still wallpaper: "none" |
    /// "clouds" | "rain" | "snow" | "dust".
    effect: Option<Lenient<String>>,
    /// Per-screen overrides of `effect`, listed by the 1-based display index in
    /// `EnumDisplayMonitors` order (the same numbering the engine slots and the
    /// widgets' `monitor = N` use). An entry replaces `effect` for that screen;
    /// screens past the end keep the global value.
    #[serde(rename = "screenEffects", alias = "screen_effects")]
    screen_effects: Option<Lenient<Vec<Lenient<String>>>>,
    /// Effect drift speed in permille (1000 = 1.0x reference speed).
    #[serde(rename = "effectSpeed", alias = "effect_speed")]
    effect_speed: Option<Lenient<u32>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

/// A video wallpaper source. Local directories hold files the user already
/// has; remote sources are pulled from the network into the media cache.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RawVideoSourceConfig {
    Directory {
        path: PathBuf,
        #[serde(default = "default_recursive")]
        recursive: bool,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
    Pixabay {
        query: Option<String>,
        /// `latest` or `popular`; anything else degrades to `popular`.
        order: Option<String>,
        /// `all`, `film` or `animation`.
        #[serde(rename = "videoType", alias = "video_type")]
        video_type: Option<String>,
        /// Pixabay category filter, e.g. `nature` or `backgrounds`.
        category: Option<String>,
        /// Age filter. `sfw` keeps the API's SafeSearch on; `nsfw` turns it
        /// off, which is the adult-content switch the picture sources expose
        /// through Wallhaven's `purity`.
        purity: Option<String>,
        /// Minimum video width in pixels; short clips are filtered out.
        #[serde(rename = "minWidth", alias = "min_width")]
        min_width: Option<u32>,
        #[serde(rename = "maxItems", alias = "max_items")]
        max_items: Option<usize>,
        #[serde(rename = "apiKey", alias = "api_key")]
        api_key: Option<String>,
        #[serde(flatten)]
        extra: hcl::Map<String, hcl::Value>,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct RawLyricsConfig {
    enabled: Option<Lenient<bool>>,
    offset_ms: Option<Lenient<i64>>,
    align: Option<Lenient<WidgetAlign>>,
    font_scale: Option<Lenient<u32>>,
    monitor: Option<Lenient<u32>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawClockConfig {
    enabled: Option<Lenient<bool>>,
    align: Option<Lenient<WidgetAlign>>,
    font_scale: Option<Lenient<u32>>,
    monitor: Option<Lenient<u32>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawWeatherConfig {
    enabled: Option<Lenient<bool>>,
    align: Option<Lenient<WidgetAlign>>,
    font_scale: Option<Lenient<u32>>,
    monitor: Option<Lenient<u32>>,
    location: Option<Lenient<String>>,
    refresh_min: Option<Lenient<u64>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawOrganizerConfig {
    enabled: Option<Lenient<bool>>,
    monitor: Option<Lenient<u32>>,
    /// Editable desktop cards; absent means "use the built-in set".
    groups: Option<Lenient<Vec<Lenient<RawDesktopGroup>>>>,
    /// Card fill opacity in percent.
    opacity: Option<Lenient<u8>>,
    /// Virtual cards (ADR 0002 route A): self-drawn icons, real icons hidden.
    /// Absent means true — the virtual layer is the default now.
    virtual_icons: Option<Lenient<bool>>,
    /// Comma/space separated names and extensions to leave alone.
    ignore: Option<Lenient<String>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawDesktopGroup {
    title: Option<Lenient<String>>,
    /// "dirs" | "ext" | "other"; omitted when `extensions` makes it obvious.
    kind: Option<Lenient<String>>,
    /// Comma/space separated, with or without leading dots.
    extensions: Option<Lenient<String>>,
    /// "#RRGGBB" accent colour.
    color: Option<Lenient<String>>,
    /// Comma separated names that always join this card.
    include: Option<Lenient<String>>,
    enabled: Option<Lenient<bool>>,
    /// Target monitor (1-based EnumDisplayMonitors order); omitted = primary.
    monitor: Option<Lenient<u32>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}


#[derive(Debug, Clone, Deserialize)]
struct RawNoteConfig {
    enabled: Option<Lenient<bool>>,
    align: Option<Lenient<WidgetAlign>>,
    font_scale: Option<Lenient<u32>>,
    monitor: Option<Lenient<u32>>,
    text: Option<Lenient<String>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawSysmonConfig {
    enabled: Option<Lenient<bool>>,
    align: Option<Lenient<WidgetAlign>>,
    font_scale: Option<Lenient<u32>>,
    monitor: Option<Lenient<u32>>,
    refresh_sec: Option<Lenient<u64>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

/// Shared raw shape for the additional local-data text widgets. `value` is a
/// widget-specific string (countdown target date, calendar style, disk filter…)
/// so all six can reuse one parser. Aliases keep hand-written HCL readable.
#[derive(Debug, Clone, Deserialize)]
struct RawDesktopWidgetConfig {
    enabled: Option<Lenient<bool>>,
    align: Option<Lenient<WidgetAlign>>,
    font_scale: Option<Lenient<u32>>,
    monitor: Option<Lenient<u32>>,
    refresh_sec: Option<Lenient<u64>>,
    #[serde(
        alias = "style",
        alias = "target",
        alias = "format",
        alias = "symbols",
        alias = "codes"
    )]
    value: Option<Lenient<String>>,
    #[serde(flatten)]
    extra: hcl::Map<String, hcl::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Lenient<T> {
    Valid(T),
    Invalid(hcl::Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceConfig {
    File {
        path: PathBuf,
    },
    Directory {
        path: PathBuf,
        recursive: bool,
        extensions: Option<Vec<String>>,
    },
    Rss {
        url: String,
        max_items: usize,
        download_dir: Option<PathBuf>,
    },
    Wallhaven {
        query: Option<String>,
        categories: Option<String>,
        purity: Option<String>,
        sorting: Option<String>,
        top_range: Option<String>,
        atleast: Option<String>,
        ratios: Option<String>,
        formats: Option<String>,
        colors: Option<String>,
        order: Option<String>,
        max_items: usize,
        api_key: Option<String>,
    },
    Bing {
        max_items: usize,
    },
    Pixabay {
        query: Option<String>,
        order: Option<String>,
        max_items: usize,
        api_key: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct NvdeskConfig {
    pub image: ImageConfig,
    pub updater: UpdaterConfig,
    /// Auxiliary feeds shown by the RSS tab. They are preview-only until the
    /// user promotes one into `image.sources`.
    pub rss_feeds: Vec<RssFeed>,
    pub cache_dir: PathBuf,
    pub state_file: PathBuf,
    pub log_level: String,
    pub max_cache_bytes: u64,
    pub max_cache_age: Duration,
    pub renderer: RendererMode,
    pub shader: Option<ShaderConfig>,
    /// nvdesk engine settings (renderer = "video").
    pub video: VideoConfig,
    /// nvdesk lyrics widget (SMTC + LRCLIB).
    pub lyrics: LyricsConfig,
    /// nvdesk clock widget.
    pub clock: ClockConfig,
    /// nvdesk text widget driven by the weather service (Open-Meteo).
    pub weather: WeatherConfig,
    /// nvdesk organizer boxes (桌面格子) — engine-rendered desktop grouping.
    pub organizer: OrganizerConfig,
    /// nvdesk sticky-note text widget (slot kind NV_WIDGET_NOTE).
    pub note: NoteConfig,
    /// nvdesk CPU/RAM monitor text widget (slot kind NV_WIDGET_SYSMON).
    pub sysmon: SysmonConfig,
    /// Additional local-data desktop widgets (engine text slots 3..8).
    pub calendar: DesktopWidgetConfig,
    pub network: DesktopWidgetConfig,
    pub disk: DesktopWidgetConfig,
    pub uptime: DesktopWidgetConfig,
    pub countdown: DesktopWidgetConfig,
    pub battery: DesktopWidgetConfig,
    /// Stock/index quotes fetched by the daemon (Eastmoney push2).
    pub stocks: DesktopWidgetConfig,
    /// Top-N process CPU snapshot (resource hotspot digest), sampled locally.
    pub proctop: DesktopWidgetConfig,
    /// Optional HTTP(S) proxy used by every remote source (RSS, Wallhaven).
    ///
    /// Remote sources are unreachable on networks where those hosts are
    /// blocked, so a local proxy can be configured explicitly instead of
    /// relying on the `HTTPS_PROXY` environment variables alone.
    pub proxy: Option<String>,
    /// What a double-click on the tray icon does. Defaults to `Next`.
    pub tray_double_click: TrayDoubleClickAction,
}

/// One entry of the auxiliary `rssFeeds` list.
#[derive(Debug, Clone)]
pub struct RssFeed {
    pub url: String,
    pub title: Option<String>,
    pub max_items: usize,
}

#[derive(Debug, Clone)]
pub struct ImageConfig {
    pub timer: Duration,
    pub remote_update_timer: Duration,
    pub sources: Vec<SourceConfig>,
    pub format: OutputFormat,
    pub jpeg_quality: u8,
}

#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    pub enabled: bool,
    pub check_interval: Duration,
    pub feed_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaderConfig {
    pub name: String,
    pub target_fps: u16,
    /// Frame rate to fall back to when the desktop has been idle for a
    /// while; `0` disables the fallback and always renders at `target_fps`.
    /// A wallpaper only needs to look alive while someone is watching it.
    pub idle_fps: u16,
    pub resolution: u8,
    pub mouse_enabled: bool,
    pub desktop_scope: ShaderDesktopScope,
    pub color_space: ShaderColorSpace,
}

/// A video wallpaper source.
///
/// The engine only ever plays a **local file**, so remote sources resolve to
/// a cached file on disk before the path reaches it. That keeps the C++
/// engine free of any download logic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoSourceConfig {
    /// A local directory of video files.
    Directory { path: PathBuf, recursive: bool },
    /// The Pixabay video API (`/api/videos/`), pulled over the network.
    Pixabay {
        query: Option<String>,
        order: String,
        video_type: String,
        category: Option<String>,
        /// `sfw` keeps the API's SafeSearch filter on, `nsfw` turns it off.
        purity: String,
        min_width: u32,
        max_items: usize,
        api_key: Option<String>,
    },
}

/// Overlay effect drawn on top of the still wallpaper.
///
/// The picture itself never moves; the effect is a separate layer painted
/// over it. `Clouds` is a procedural, seamlessly tileable cloud texture that
/// drifts slowly across the frame (engine-side, pure D2D — no decoder, no
/// shader runtime, no XML).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoEffect {
    /// No effect: the wallpaper is a completely static picture.
    #[default]
    None,
    /// Slow drifting clouds over the static picture.
    Clouds,
    /// Falling rain streaks.
    Rain,
    /// Slowly drifting snow flakes.
    Snow,
    /// Soft out-of-focus dust motes in the light.
    Dust,
}

impl VideoEffect {
    /// Parses the HCL value. Unknown names fall back to `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "false" => Some(Self::None),
            "clouds" | "cloud" => Some(Self::Clouds),
            "rain" | "rainfall" => Some(Self::Rain),
            "snow" | "snowfall" => Some(Self::Snow),
            "dust" | "bokeh" | "motes" => Some(Self::Dust),
            _ => None,
        }
    }

    /// Canonical name used in warnings and the README.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Clouds => "clouds",
            Self::Rain => "rain",
            Self::Snow => "snow",
            Self::Dust => "dust",
        }
    }

    /// True when this effect paints something at all — i.e. the screen is not a
    /// deliberately still frame.
    pub fn is_motion(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// `renderer = "video"` settings, pushed to the C++ engine over the pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoConfig {
    /// Media file for the desktop (mp4/mkv/webm/gif/jpg/png...). Empty = demo
    /// gradient, which proves the desktop mount is alive.
    pub path: PathBuf,
    pub muted: bool,
    /// 0..1000 permille; ignored while `muted`.
    pub volume: u32,
    pub pause_fullscreen: bool,
    pub pause_lock: bool,
    pub pause_monitor_off: bool,
    pub pause_battery: bool,
    pub pause_remote: bool,
    /// Win11 24H2+/25H2 "raised desktop": the only composing render slot costs
    /// ~50ms of quantized input latency and blanks some screenshot tools
    /// (measured; see ADR 0001). Video mode therefore REFUSES to start on the
    /// raised topology unless this experimental switch is set explicitly.
    pub force_raised_render: bool,
    /// Playlist sources for the video wallpaper. Empty keeps the single-file
    /// `path` behaviour.
    pub sources: Vec<VideoSourceConfig>,
    /// Minutes between automatic playlist advances; 0 disables the timer.
    pub rotate_min: u32,
    /// Prefer real video files when the pool holds both videos and stills.
    /// Stills remain a fallback so a photo-only folder keeps rotating.
    pub prefer_motion: bool,
    /// Overlay effect painted over the still wallpaper.
    pub effect: VideoEffect,
    /// Per-screen overrides, 1-based display index in `EnumDisplayMonitors`
    /// order; missing entries fall back to [`VideoConfig::effect`].
    pub screen_effects: Vec<VideoEffect>,
    /// Effect drift speed in permille (1000 = 1.0x reference speed).
    pub effect_speed: u32,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            muted: true,
            volume: 300,
            pause_fullscreen: true,
            pause_lock: true,
            pause_monitor_off: true,
            pause_battery: false,
            pause_remote: true,
            force_raised_render: false,
            sources: Vec::new(),
            rotate_min: 0,
            // No tilt either way: the rotation plays what is next, while every
            // still carries the procedural overlay so it is never a dead
            // frame. Set `preferMotion = true` to give real videos priority.
            prefer_motion: false,
            // The still wallpaper ships with the cloud overlay on: the picture
            // is static, the drifting clouds supply the motion.
            effect: VideoEffect::Clouds,
            screen_effects: Vec::new(),
            effect_speed: 1000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsConfig {
    pub enabled: bool,
    /// Positive values sing the lyrics earlier; applied to the SMTC position.
    pub offset_ms: i64,
    pub align: WidgetAlign,
    /// Font scale in ppm (1000 = 1.0x of the engine default).
    pub font_scale: u32,
    /// Display anchor: 0 = whole virtual desktop, 1..N = monitor index.
    pub monitor: u32,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            offset_ms: 0,
            align: WidgetAlign::BottomCenter,
            font_scale: 1000,
            monitor: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockConfig {
    pub enabled: bool,
    pub align: WidgetAlign,
    pub font_scale: u32,
    /// Display anchor: 0 = whole virtual desktop, 1..N = monitor index.
    pub monitor: u32,
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            align: WidgetAlign::TopRight,
            font_scale: 1000,
            monitor: 0,
        }
    }
}

/// nvdesk text widget fed by the weather service (Open-Meteo, no API key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeatherConfig {
    pub enabled: bool,
    pub align: WidgetAlign,
    /// City name for Open-Meteo geocoding ("Beijing" / "北京"). Empty = no fetch.
    pub location: String,
    /// Refresh interval in minutes (clamped to >= 5).
    pub refresh_min: u64,
    pub font_scale: u32,
    /// Display anchor: 0 = whole virtual desktop, 1..N = monitor index.
    pub monitor: u32,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            align: WidgetAlign::TopLeft,
            location: String::new(),
            refresh_min: 30,
            font_scale: 1000,
            monitor: 0,
        }
    }
}

/// nvdesk organizer boxes (桌面格子): the daemon scans the Desktop folder,
/// categorizes files and streams translucent panels to the engine. Only
/// meaningful while video mode owns the desktop (raised topology).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizerConfig {
    pub enabled: bool,
    /// Anchor display: 0 = primary monitor, 1..N = monitor index.
    pub monitor: u32,
    /// Editable cards: title + what belongs in it. Order here is the order the
    /// cards are laid out on the desktop.
    pub groups: Vec<DesktopGroupConfig>,
    /// Card fill opacity in percent (clamped to 0..=90). The cards are dark
    /// graphite glass now; at the old 45 % a photo wallpaper washed them out,
    /// so the default is 70 % — still translucent, but text/icons keep contrast.
    pub opacity: u8,
    /// Names/extensions the organizer must leave alone (`*.tmp`, `desktop.ini`).
    pub ignore: Vec<String>,
    /// Virtual cards (ADR 0002 route A, fallback route): the cards draw their
    /// own icons and labels, the real desktop icon layer is hidden, and NO
    /// cross-process icon moves happen at all. The rework default is FALSE —
    /// real icons with native interaction; set true to go back.
    pub virtual_icons: bool,
}

impl Default for OrganizerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            monitor: 0,
            groups: default_desktop_groups(),
            opacity: 70,
            ignore: Vec::new(),
            virtual_icons: false,
        }
    }
}

/// What a desktop card collects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopGroupKind {
    /// Folders on the desktop.
    Dirs,
    /// Files whose extension is in `extensions`.
    Ext,
    /// Everything not claimed by an earlier card.
    Other,
}

/// One editable desktop card ("文件夹 · 36 项"). Users can rename it, change
/// its kind, reorder it, disable it, add new cards or remove them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopGroupConfig {
    pub title: String,
    pub kind: DesktopGroupKind,
    /// Lowercase extensions without the dot; only used by [`DesktopGroupKind::Ext`].
    pub extensions: Vec<String>,
    /// Optional accent colour for the card (RGB); `None` keeps the glass look.
    pub color: Option<[u8; 3]>,
    /// Labels that always join this card (manual override, like dragging a file
    /// into a Fences box).
    pub include: Vec<String>,
    pub enabled: bool,
    /// Target monitor (1-based EnumDisplayMonitors order); None = primary.
    pub monitor: Option<u32>,
}

/// The cards a fresh config starts with — same categories the hard-coded
/// organizer used to have, now editable.
pub fn default_desktop_groups() -> Vec<DesktopGroupConfig> {
    let ext = |title: &str, extensions: &[&str], color: [u8; 3]| DesktopGroupConfig {
        title: title.to_string(),
        kind: DesktopGroupKind::Ext,
        extensions: extensions.iter().map(|e| e.to_string()).collect(),
        color: Some(color),
        include: Vec::new(),
        enabled: true,
        monitor: None,
    };
    vec![
        ext(
            "文档",
            &[
                "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf", "txt", "md", "rtf", "csv",
                "epub", "wps",
            ],
            [127, 180, 255],
        ),
        ext(
            "图片",
            &[
                "png", "jpg", "jpeg", "gif", "bmp", "webp", "heic", "tif", "tiff", "svg", "ico",
            ],
            [127, 224, 138],
        ),
        ext(
            "视频",
            &[
                "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "ts",
            ],
            [255, 159, 127],
        ),
        ext(
            "音乐",
            &["mp3", "wav", "flac", "m4a", "aac", "ogg", "wma"],
            [199, 159, 255],
        ),
        ext(
            "压缩包",
            &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso"],
            [255, 217, 127],
        ),
        ext(
            "安装包",
            &["exe", "msi", "msix", "appx", "bat", "cmd", "ps1"],
            [127, 212, 255],
        ),
        ext("快捷方式", &["lnk", "url"], [184, 196, 208]),
        DesktopGroupConfig {
            title: "文件夹".to_string(),
            kind: DesktopGroupKind::Dirs,
            extensions: Vec::new(),
            color: Some([255, 180, 127]),
            include: Vec::new(),
            enabled: true,
            monitor: None,
        },
        DesktopGroupConfig {
            title: "其他".to_string(),
            kind: DesktopGroupKind::Other,
            extensions: Vec::new(),
            color: Some([216, 216, 224]),
            include: Vec::new(),
            enabled: true,
            monitor: None,
        },
    ]
}

/// nvdesk sticky-note widget: static multi-line text fed to slot kind
/// NV_WIDGET_NOTE (engine re-asserts it periodically to survive restarts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteConfig {
    pub enabled: bool,
    pub align: WidgetAlign,
    pub font_scale: u32,
    /// Display anchor: 0 = whole virtual desktop, 1..N = monitor index.
    pub monitor: u32,
    /// Note body; `\n` breaks lines in the engine renderer.
    pub text: String,
}

impl Default for NoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            align: WidgetAlign::TopLeft,
            font_scale: 1000,
            monitor: 0,
            text: String::new(),
        }
    }
}

/// nvdesk CPU/RAM monitor widget fed to slot kind NV_WIDGET_SYSMON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysmonConfig {
    pub enabled: bool,
    pub align: WidgetAlign,
    pub font_scale: u32,
    /// Display anchor: 0 = whole virtual desktop, 1..N = monitor index.
    pub monitor: u32,
    /// Sampling interval in seconds (clamped to 1..=60).
    pub refresh_sec: u64,
}

impl Default for SysmonConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            align: WidgetAlign::TopRight,
            font_scale: 1000,
            monitor: 0,
            refresh_sec: 2,
        }
    }
}

/// Common configuration for the additional desktop text widgets. All six
/// (calendar / network / disk / uptime / countdown / battery) render through
/// the engine's generic text slots and differ only in their data source and a
/// widget-specific `value` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopWidgetConfig {
    pub enabled: bool,
    pub align: WidgetAlign,
    /// Font scale in ppm (1000 = 1.0x).
    pub font_scale: u32,
    /// Display anchor: 0 = whole virtual desktop, 1..N = monitor index.
    pub monitor: u32,
    /// Sampling interval in seconds (clamped to 1..=3600).
    pub refresh_sec: u64,
    /// Widget-specific value:
    /// - calendar: `date` (single line) or `month` (full month grid, default)
    /// - countdown: target date `YYYY-MM-DD` (optionally `YYYY-MM-DD label`)
    /// - disk: comma-separated drive filter (`C:,D:`; empty = all fixed drives)
    /// - stocks: comma-separated symbol list (`1.000001,600519,usAAPL`)
    /// - proctop: max process rows to show (`1..=64`, `auto` = fill the panel)
    /// - network/battery/uptime: unused (kept for a uniform config shape)
    pub value: String,
}

impl Default for DesktopWidgetConfig {
    fn default() -> Self {
        Self::with_defaults(WidgetAlign::TopLeft, 60, "")
    }
}

impl DesktopWidgetConfig {
    fn with_defaults(align: WidgetAlign, refresh_sec: u64, value: &str) -> Self {
        Self {
            enabled: false,
            align,
            font_scale: 1000,
            monitor: 0,
            refresh_sec,
            value: value.to_string(),
        }
    }

    pub fn default_calendar() -> Self {
        Self::with_defaults(WidgetAlign::TopLeft, 60, "month")
    }
    pub fn default_network() -> Self {
        Self::with_defaults(WidgetAlign::TopRight, 2, "")
    }
    pub fn default_disk() -> Self {
        Self::with_defaults(WidgetAlign::TopLeft, 60, "")
    }
    pub fn default_uptime() -> Self {
        Self::with_defaults(WidgetAlign::BottomLeft, 60, "")
    }
    pub fn default_countdown() -> Self {
        Self::with_defaults(WidgetAlign::TopCenter, 60, "")
    }
    pub fn default_battery() -> Self {
        Self::with_defaults(WidgetAlign::TopRight, 30, "")
    }
    /// Default watchlist: 上证指数 + 深证成指 (both A-share indices, no key).
    pub fn default_stocks() -> Self {
        Self::with_defaults(WidgetAlign::TopRight, 60, "1.000001,0.399001")
    }
    /// Resource hotspot digest: top 10 CPU processes, refreshed every 2s.
    /// Anchored to the portrait display by default — a tall side panel fits
    /// a top-N list far better than the wide primary screen.
    pub fn default_proctop() -> Self {
        let monitor = crate::displays::preferred_monitor();
        let mut config = Self::with_defaults(WidgetAlign::TopRight, 2, "10");
        config.monitor = monitor;
        config
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWarning {
    pub key_path: String,
    pub issue: String,
    pub fallback: String,
    pub raw_value: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ConfigWithWarnings {
    pub config: NvdeskConfig,
    pub warnings: Vec<ConfigWarning>,
}

impl ConfigWarning {
    fn unknown_key(key_path: String, raw_value: &hcl::Value) -> Self {
        Self {
            key_path,
            issue: "unknown key".to_string(),
            fallback: "ignored".to_string(),
            raw_value: Some(raw_value.to_string()),
        }
    }

    fn invalid_value(
        key_path: impl Into<String>,
        issue: impl Into<String>,
        fallback: impl Into<String>,
        raw_value: Option<&hcl::Value>,
    ) -> Self {
        Self {
            key_path: key_path.into(),
            issue: issue.into(),
            fallback: fallback.into(),
            raw_value: raw_value.map(ToString::to_string),
        }
    }
}

pub fn load_from_path_with_warnings(path: &Path) -> Result<ConfigWithWarnings> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read config from {}", path.display()))?;
    parse_from_str_with_warnings(&content, path)
}

/// Reads only the tray double-click action from disk.
///
/// The tray thread uses this on each double-click so it always acts on the
/// latest setting without a full config reload (which lives on the main loop).
/// Returns the default (`Next`) when the file is missing or unparsable.
pub fn read_tray_double_click(path: &Path) -> TrayDoubleClickAction {
    match load_from_path_with_warnings(path) {
        Ok(parsed) => parsed.config.tray_double_click,
        Err(_) => TrayDoubleClickAction::default(),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn parse_from_str(content: &str, path: &Path) -> Result<NvdeskConfig> {
    Ok(parse_from_str_with_warnings(content, path)?.config)
}

pub fn parse_from_str_with_warnings(content: &str, path: &Path) -> Result<ConfigWithWarnings> {
    let raw: RawConfig =
        hcl::from_str(content).with_context(|| format!("invalid HCL in {}", path.display()))?;
    NvdeskConfig::from_raw(raw, path)
}

pub fn default_hcl(pictures_dir: &Path) -> String {
    let pictures = hcl_path(pictures_dir);
    format!(
        r#"# nvdesk (Wallpaper Manager) configuration file

# Runtime renderer mode: "image" | "shader"
renderer = "image"

# Image mode options (used when renderer = "image")
image = {{
	# Image sources. Multiple sources will be combined together to pick the next wallpaper from.
	# Supported source types: "file" | "directory" | "rss" | "wallhaven" | "bing" | "pixabay"
	sources = [
        # RSS feed of ambient-tv images (~120 high-quality images)
        {{ type = "rss", url = "https://mrrtt.me/atv" }}

        # Wallhaven search results (https://wallhaven.cc)
        #{{ type = "wallhaven", query = "aurora", categories = "general", purity = "sfw", sorting = "toplist", topRange = "1M", atleast = "2560x1440", maxItems = 24 }}
        # categories: general (landscapes / photography / digital art), people, anime - comma separated, omitted means all three.
        # purity: sfw (everywhere safe), sketchy (risqué but not explicit), nsfw (adult; needs apiKey plus "show adult content" on the wallhaven.cc account).
        # sorting: date_added | relevance | random | views | favorites | toplist, plus topRange 1d/3d/1w/1M/3M/6M/1y.
        # Extras passed straight to the site: ratios = "16x9,32x9", formats = "jpeg,webp", colors = "0066cc" or "random", order = "asc" for oldest first.

        # Bing daily wallpapers of the last days (no API key needed; UHD when available)
        #{{ type = "bing", maxItems = 16 }}

        # Pixabay photos (free API key from pixabay.com/api/docs/)
        #{{ type = "pixabay", query = "aurora", order = "latest", maxItems = 24, apiKey = "your-key" }}

        # Your own directory of images
        #{{ type = "directory", path = "{}" }}
    ]
    timer = "3h"                     # "40s" | "12m" | "3h"
	remoteUpdateTimer = "2h"         # "40s" | "12m" | "3h"
	format = "jpg"                   # "jpg" | "png"
	jpeg_quality = 90                # 1-100
}}

# Shader mode options (used when renderer = "shader")
shader = {{
	name = "gradient_glossy"         # shader core: "gradient_glossy" | "limestone_cave" | "dither_asci_1" | "dither_asci_2" | "dither_warp" | "silk"
	                                 # scene preset (themed): "alpine_dawn" | "amber_grove" | "aurora_glass" | "aurora_night" | "black_hole" | "cave_glow" | "deep_ocean" | "deep_space" | "firefly_dusk" | "moon_tide" | "mono_dither" | "plasma_flow" | "rain_glass" | "sky_cycle" | "star_drift" | "star_nest" | "storm_night" | "sunset_tide"
	target_fps = 30                  # 1-240 (30fps looks identical for ambient scenes; 60 doubles GPU)
	idle_fps = 15                    # 0-240: drop to this fps after 60s of no input (0 = always target_fps)
	resolution = 100                 # 1-100 (% internal shader render resolution; output stays full-screen)
	mouse_enabled = false            # false | true
	desktop_scope = "virtual"        # "virtual" | "primary"
	color_space = "unorm"            # "unorm" | "srgb"
}}

# Video mode options (used when renderer = "video"): the nvdesk C++ engine
# mounts a DComp layer UNDER the desktop icons and plays media there.
# video.path accepts mp4/mkv/webm/gif/jpg/png; an empty path renders a demo
# gradient (useful to verify the desktop mount). HTML/JS web wallpapers are
# intentionally not supported (no browser runtime in this project).
#video = {{
#	path = ""                        # media file, e.g. "C:/wallpapers/loop.mp4"
#	muted = true                     # desktop audio off by default
#	volume = 300                     # 0-1000 (used when muted = false)
#	pause_fullscreen = true          # pause while any app is fullscreen
#	pause_lock = true                # pause while the session is locked
#	pause_monitor_off = true         # pause when the monitor power is off
#	pause_battery = false            # pause below 25% on battery
#	pause_remote = true              # pause inside remote sessions
#	sources = [ {{ type = "directory", path = "C:/Videos" }} ]
#	rotateMin = 30                   # minutes between clips, 0 = stay on one
#	preferMotion = false             # opt-in: give real videos priority over
#	                                 # stills in a mixed pool (default: no tilt,
#	                                 # every still carries the cloud overlay)
#	effect = "clouds"                # overlay motion on a still picture:
#	                                 # none | clouds | rain | snow | dust
#	                                 # (the picture itself never moves)
#	screenEffects = ["rain", "clouds"]  # optional per-screen overrides,
#	                                 # 1-based EnumDisplayMonitors order
#}}

# Lyrics widget (nvdesk engine): SMTC → LRCLIB, drawn on the desktop layer.
#lyrics = {{
#	enabled = false
#	offset_ms = 0                    # +500 sings lyrics 0.5s earlier
#	align = "bottom_center"          # bottom_center|top_left|top_center|top_right|bottom_left|bottom_right
#	font_scale = 1000                # ppm; 1200 = 1.2x bigger
#	monitor = 0                      # display anchor: 0 = whole desktop, 1..N = that monitor
#}}

# Clock widget (nvdesk engine, hh:mm).
#clock = {{
#	enabled = false
#	align = "top_right"
#	font_scale = 1000
#	monitor = 0                      # display anchor: 0 = whole desktop, 1..N = that monitor
#}}

# Weather widget (nvdesk engine, Open-Meteo, no API key).
# `location` is any city name Open-Meteo geocoding understands ("北京", "Shanghai").
# Requires `renderer = "video"` (the engine renders it) and network access
# (goes through `proxy` when set).
#weather = {{
#	enabled = false
#	align = "top_left"
#	location = ""                    # empty = no fetch
#	refresh_min = 30                 # clamped to >= 5
#	font_scale = 1000
#	monitor = 0                      # display anchor: 0 = whole desktop, 1..N = that monitor
#}}

# Organizer boxes (桌面格子): the daemon scans the Desktop folder and groups
# files into translucent panels rendered by the engine (double-click opens,
# hover highlights). Requires `renderer = "video"` — desktop icons are hidden
# while the engine owns the desktop, and the boxes replace them.
# `groups` is editable in the settings window ("视频" tab): each card has a
# title, a kind ("dirs" | "ext" | "other") and, for "ext", a comma separated
# extension list. Remove the key to fall back to the built-in cards.
#organizer = {{
#	enabled = false
#	monitor = 0                      # 0 = primary monitor, 1..N = that monitor
#	opacity = 70                     # card fill opacity, 0..90 %
#	ignore = "*.tmp, desktop.ini"    # names/extensions left where they are
#	groups = [
#		{{ title = "文件夹", kind = "dirs" }},
#		{{ title = "文档", kind = "ext", extensions = "doc,docx,xls,xlsx,ppt,pptx,pdf,txt,md", color = "7FB4FF", include = "我的报告.docx" }},
#		{{ title = "其他", kind = "other" }},
#	]
#}}

# Sticky note widget (multi-line text on the desktop; \n breaks lines).
#note = {{
#	enabled = false
#	align = "top_left"
#	text = ""
#	font_scale = 1000
#	monitor = 0
#}}

# CPU / RAM monitor widget.
#sysmon = {{
#	enabled = false
#	align = "top_right"
#	refresh_sec = 2                  # sampling interval, clamped to 1..=60
#	font_scale = 1000
#	monitor = 0
#}}

# Additional desktop widgets (require renderer = "video"; the first six are
# collected locally, `stocks` is fetched from Eastmoney by the daemon).
# All render through engine text slots; `value` holds a widget-specific
# string (calendar style, countdown target, disk drive filter, symbol list).
#calendar  = {{ enabled = true, align = "top_left",    monitor = 0, value = "month" }}       # "month" | "date"
#network   = {{ enabled = true, align = "top_right",   monitor = 0, refresh_sec = 2 }}       # live up/down throughput
#disk      = {{ enabled = true, align = "top_left",    monitor = 0, refresh_sec = 60, value = "C:,D:" }}  # empty = all fixed drives
#uptime    = {{ enabled = true, align = "bottom_left", monitor = 0, refresh_sec = 60 }}
#countdown = {{ enabled = true, align = "top_center",  monitor = 0, value = "2027-01-01 元旦" }}
#battery   = {{ enabled = true, align = "top_right",   monitor = 0, refresh_sec = 30 }}
#stocks    = {{ enabled = true, align = "top_right",   monitor = 0, refresh_sec = 60, value = "1.000001,0.399001,600519,usAAPL" }}
#proctop   = {{ enabled = true, align = "top_right",   monitor = 0, refresh_sec = 2, value = "auto" }}  # value = max rows (1..64) | "auto"

# App update settings
updater = {{
    enabled = true
    checkInterval = "6h"
    feedUrl = "https://github.com/hmerritt/nvdesk/releases/latest/download"
}}

# Optional HTTP(S) proxy shared by every remote source (RSS / Wallhaven).
# Remote hosts can be unreachable without one; falls back to the
# HTTPS_PROXY / HTTP_PROXY environment variables when unset.
#proxy = "http://127.0.0.1:10809"

# Tray icon double-click action: "picker" (open the main window) | "next" (switch to the next wallpaper).
# Uncomment to change; reload settings for it to take effect.
#tray_double_click = "picker"


# Auxiliary RSS feeds, listed on the "RSS" tab of the main window.
# These are preview only: nothing here is downloaded into the rotation pool.
# Right-click a feed (or a preview image) on that tab to copy it into
# image.sources above, which is what makes it rotate.
#rssFeeds = [
#    {{ url = "https://mrrtt.me/atv", title = "ambient tv", maxItems = 24 }}
#]
"#,
        pictures
    )
}

impl NvdeskConfig {
    fn from_raw(raw: RawConfig, config_path: &Path) -> Result<ConfigWithWarnings> {
        let mut warnings = Vec::new();
        warn_unknown_keys("", &raw.extra, &mut warnings);

        let config_parent = config_path.parent().unwrap_or_else(|| Path::new("."));
        let app_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nvdesk");

        let cache_path = take_lenient(
            "cache_dir",
            raw.cache_dir,
            &mut warnings,
            "using default cache directory",
        )
        .unwrap_or_else(|| app_dir.join("cache"));
        let cache_dir = resolve_path(cache_path, config_parent);
        let state_path = take_lenient(
            "state_file",
            raw.state_file,
            &mut warnings,
            "using default state file path",
        )
        .unwrap_or_else(|| app_dir.join("state.json"));
        let state_file = resolve_path(state_path, config_parent);
        let image = parse_image_config(
            take_lenient(
                "image",
                raw.image,
                &mut warnings,
                "using default image settings",
            ),
            config_parent,
            &mut warnings,
        )?;
        let updater = parse_updater_config(
            take_lenient(
                "updater",
                raw.updater,
                &mut warnings,
                "using default updater settings",
            ),
            &mut warnings,
        )?;

        let max_cache_mb = take_lenient(
            "max_cache_mb",
            raw.max_cache_mb,
            &mut warnings,
            "using default max cache size",
        )
        .unwrap_or(DEFAULT_MAX_CACHE_MB);
        let max_cache_bytes = max_cache_mb * 1024 * 1024;

        let max_cache_age_days = take_lenient(
            "max_cache_age_days",
            raw.max_cache_age_days,
            &mut warnings,
            "using default max cache age",
        )
        .unwrap_or(DEFAULT_MAX_CACHE_AGE_DAYS);
        let max_cache_age = Duration::from_secs(max_cache_age_days * 24 * 60 * 60);
        let renderer = take_lenient(
            "renderer",
            raw.renderer,
            &mut warnings,
            "using default renderer mode",
        )
        .unwrap_or(RendererMode::Image);
        let shader = parse_shader_config(
            take_lenient(
                "shader",
                raw.shader,
                &mut warnings,
                "using default shader settings",
            ),
            renderer,
            &mut warnings,
        )?;
        let video = parse_video_config(
            take_lenient(
                "video",
                raw.video,
                &mut warnings,
                "using default video settings",
            ),
            config_parent,
            &mut warnings,
        );
        let lyrics = parse_lyrics_config(
            take_lenient(
                "lyrics",
                raw.lyrics,
                &mut warnings,
                "using default lyrics settings",
            ),
            &mut warnings,
        );
        let clock = parse_clock_config(
            take_lenient(
                "clock",
                raw.clock,
                &mut warnings,
                "using default clock settings",
            ),
            &mut warnings,
        );
        let weather = parse_weather_config(
            take_lenient(
                "weather",
                raw.weather,
                &mut warnings,
                "using default weather settings",
            ),
            &mut warnings,
        );
        let organizer = parse_organizer_config(
            take_lenient(
                "organizer",
                raw.organizer,
                &mut warnings,
                "using default organizer settings",
            ),
            &mut warnings,
        );
        let note = parse_note_config(
            take_lenient(
                "note",
                raw.note,
                &mut warnings,
                "using default note settings",
            ),
            &mut warnings,
        );
        let sysmon = parse_sysmon_config(
            take_lenient(
                "sysmon",
                raw.sysmon,
                &mut warnings,
                "using default sysmon settings",
            ),
            &mut warnings,
        );
        let calendar = parse_desktop_widget(
            "calendar",
            take_lenient("calendar", raw.calendar, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_calendar(),
            &mut warnings,
        );
        let network = parse_desktop_widget(
            "network",
            take_lenient("network", raw.network, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_network(),
            &mut warnings,
        );
        let disk = parse_desktop_widget(
            "disk",
            take_lenient("disk", raw.disk, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_disk(),
            &mut warnings,
        );
        let uptime = parse_desktop_widget(
            "uptime",
            take_lenient("uptime", raw.uptime, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_uptime(),
            &mut warnings,
        );
        let countdown = parse_desktop_widget(
            "countdown",
            take_lenient("countdown", raw.countdown, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_countdown(),
            &mut warnings,
        );
        let battery = parse_desktop_widget(
            "battery",
            take_lenient("battery", raw.battery, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_battery(),
            &mut warnings,
        );
        let stocks = parse_desktop_widget(
            "stocks",
            take_lenient("stocks", raw.stocks, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_stocks(),
            &mut warnings,
        );
        let proctop = parse_desktop_widget(
            "proctop",
            take_lenient("proctop", raw.proctop, &mut warnings, "using defaults"),
            DesktopWidgetConfig::default_proctop(),
            &mut warnings,
        );

        let log_level = take_lenient(
            "log_level",
            raw.log_level,
            &mut warnings,
            "using default log level",
        )
        .unwrap_or_else(|| "info".to_string());

        let proxy = take_lenient(
            "proxy",
            raw.proxy,
            &mut warnings,
            "remote sources will fall back to the HTTPS_PROXY environment variables",
        )
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

        let tray_double_click = take_lenient(
            "tray_double_click",
            raw.tray_double_click,
            &mut warnings,
            "using default double-click action (open the main window)",
        )
        .unwrap_or_default();

        let rss_feeds = parse_rss_feeds(
            take_lenient(
                "rssFeeds",
                raw.rss_feeds,
                &mut warnings,
                "ignoring the auxiliary feed list",
            ),
            &mut warnings,
        );

        Ok(ConfigWithWarnings {
            config: Self {
                image,
                updater,
                rss_feeds,
                cache_dir,
                state_file,
                log_level,
                max_cache_bytes,
                max_cache_age,
                renderer,
                shader,
                video,
                lyrics,
                clock,
                weather,
                organizer,
                note,
                sysmon,
                calendar,
                network,
                disk,
                uptime,
                countdown,
                battery,
                stocks,
                proctop,
                proxy,
                tray_double_click,
            },
            warnings,
        })
    }
}

fn parse_image_config(
    raw: Option<RawImageConfig>,
    config_parent: &Path,
    warnings: &mut Vec<ConfigWarning>,
) -> Result<ImageConfig> {
    let raw = raw.unwrap_or_else(|| RawImageConfig {
        timer: None,
        remote_update_timer: None,
        sources: None,
        format: None,
        jpeg_quality: None,
        extra: hcl::Map::new(),
    });
    warn_unknown_keys("image", &raw.extra, warnings);

    let mut timer_secs =
        parse_duration_field_with_warnings("image.timer", raw.timer, DEFAULT_TIMER_SECS, warnings);
    if timer_secs < MIN_TIMER_SECS {
        warnings.push(ConfigWarning::invalid_value(
            "image.timer",
            format!("must be at least {MIN_TIMER_SECS} seconds"),
            format!("using default {DEFAULT_TIMER_SECS}s"),
            None,
        ));
        timer_secs = DEFAULT_TIMER_SECS;
    }

    let mut remote_secs = parse_duration_field_with_warnings(
        "image.remoteUpdateTimer",
        raw.remote_update_timer,
        DEFAULT_REMOTE_UPDATE_TIMER_SECS,
        warnings,
    );
    if remote_secs < MIN_REMOTE_UPDATE_SECS {
        warnings.push(ConfigWarning::invalid_value(
            "image.remoteUpdateTimer",
            format!("must be at least {MIN_REMOTE_UPDATE_SECS} seconds"),
            format!("using default {DEFAULT_REMOTE_UPDATE_TIMER_SECS}s"),
            None,
        ));
        remote_secs = DEFAULT_REMOTE_UPDATE_TIMER_SECS;
    }

    let mut jpeg_quality = take_lenient(
        "image.jpeg_quality",
        raw.jpeg_quality,
        warnings,
        "using default jpeg quality",
    )
    .unwrap_or(DEFAULT_JPEG_QUALITY);
    if jpeg_quality == 0 || jpeg_quality > 100 {
        warnings.push(ConfigWarning::invalid_value(
            "image.jpeg_quality",
            format!("must be between 1 and 100, got {jpeg_quality}"),
            format!("using default {DEFAULT_JPEG_QUALITY}"),
            None,
        ));
        jpeg_quality = DEFAULT_JPEG_QUALITY;
    }

    let mut sources = match take_lenient(
        "image.sources",
        raw.sources,
        warnings,
        "using default source list",
    ) {
        Some(raw_sources) => parse_sources(raw_sources, config_parent, warnings),
        None => default_sources(config_parent, warnings),
    };

    if sources.is_empty() {
        warnings.push(ConfigWarning::invalid_value(
            "image.sources",
            "no valid sources found",
            "using default source list",
            None,
        ));
        sources = default_sources(config_parent, warnings);
    }

    let format = take_lenient(
        "image.format",
        raw.format,
        warnings,
        "using default image format",
    )
    .unwrap_or(OutputFormat::Jpg);

    Ok(ImageConfig {
        timer: Duration::from_secs(timer_secs),
        remote_update_timer: Duration::from_secs(remote_secs),
        sources,
        format,
        jpeg_quality,
    })
}

fn parse_updater_config(
    raw: Option<RawUpdaterConfig>,
    warnings: &mut Vec<ConfigWarning>,
) -> Result<UpdaterConfig> {
    let raw = raw.unwrap_or_else(|| RawUpdaterConfig {
        enabled: None,
        check_interval: None,
        feed_url: None,
        extra: hcl::Map::new(),
    });
    warn_unknown_keys("updater", &raw.extra, warnings);

    let mut check_interval_secs = parse_duration_field_with_warnings(
        "updater.checkInterval",
        raw.check_interval,
        DEFAULT_UPDATER_CHECK_INTERVAL_SECS,
        warnings,
    );
    if check_interval_secs < MIN_UPDATER_CHECK_INTERVAL_SECS {
        warnings.push(ConfigWarning::invalid_value(
            "updater.checkInterval",
            format!("must be at least {MIN_UPDATER_CHECK_INTERVAL_SECS} seconds"),
            format!("using default {DEFAULT_UPDATER_CHECK_INTERVAL_SECS}s"),
            None,
        ));
        check_interval_secs = DEFAULT_UPDATER_CHECK_INTERVAL_SECS;
    }

    let feed_url_input = take_lenient(
        "updater.feedUrl",
        raw.feed_url,
        warnings,
        "using default updater feed URL",
    )
    .unwrap_or_else(|| DEFAULT_UPDATER_FEED_URL.to_string());
    let feed_url = match normalize_updater_feed_url(&feed_url_input) {
        Ok(feed_url) => feed_url,
        Err(error) => {
            warnings.push(ConfigWarning::invalid_value(
                "updater.feedUrl",
                error.to_string(),
                format!("using default {DEFAULT_UPDATER_FEED_URL}"),
                None,
            ));
            DEFAULT_UPDATER_FEED_URL.to_string()
        }
    };

    let enabled = take_lenient(
        "updater.enabled",
        raw.enabled,
        warnings,
        "using updater default",
    )
    .unwrap_or(true);

    Ok(UpdaterConfig {
        enabled,
        check_interval: Duration::from_secs(check_interval_secs),
        feed_url,
    })
}

fn parse_video_config(
    raw: Option<RawVideoConfig>,
    config_parent: &Path,
    warnings: &mut Vec<ConfigWarning>,
) -> VideoConfig {
    let Some(raw) = raw else {
        return VideoConfig::default();
    };
    warn_unknown_keys("video", &raw.extra, warnings);

    let mut config = VideoConfig::default();
    if let Some(path) = take_lenient("video.path", raw.path, warnings, "no video file") {
        config.path = path;
    }
    if let Some(muted) = take_lenient("video.muted", raw.muted, warnings, "using muted=true") {
        config.muted = muted;
    }
    if let Some(volume) = take_lenient("video.volume", raw.volume, warnings, "using volume=300") {
        config.volume = volume.min(1000);
    }
    if let Some(v) = take_lenient(
        "video.pause_fullscreen",
        raw.pause_fullscreen,
        warnings,
        "default true",
    ) {
        config.pause_fullscreen = v;
    }
    if let Some(v) = take_lenient("video.pause_lock", raw.pause_lock, warnings, "default true") {
        config.pause_lock = v;
    }
    if let Some(v) = take_lenient(
        "video.pause_monitor_off",
        raw.pause_monitor_off,
        warnings,
        "default true",
    ) {
        config.pause_monitor_off = v;
    }
    if let Some(v) = take_lenient(
        "video.pause_battery",
        raw.pause_battery,
        warnings,
        "default false",
    ) {
        config.pause_battery = v;
    }
    if let Some(v) = take_lenient(
        "video.pause_remote",
        raw.pause_remote,
        warnings,
        "default true",
    ) {
        config.pause_remote = v;
    }
    if let Some(v) = take_lenient(
        "video.force_raised_render",
        raw.force_raised_render,
        warnings,
        "default false",
    ) {
        config.force_raised_render = v;
    }
    if let Some(minutes) = take_lenient(
        "video.rotate_min",
        raw.rotate_min,
        warnings,
        "default 0 (no rotation)",
    ) {
        config.rotate_min = minutes;
    }
    if let Some(prefer_motion) = take_lenient(
        "video.prefer_motion",
        raw.prefer_motion,
        warnings,
        "default false (rotation plays what is next)",
    ) {
        config.prefer_motion = prefer_motion;
    }
    if let Some(entries) = take_lenient(
        "video.screen_effects",
        raw.screen_effects,
        warnings,
        "every screen uses video.effect",
    ) {
        for entry in entries {
            let name = match entry {
                Lenient::Valid(name) => name,
                Lenient::Invalid(_) => {
                    warnings.push(ConfigWarning::invalid_value(
                        "video.screenEffects",
                        "not an effect name",
                        "that screen keeps video.effect",
                        None,
                    ));
                    continue;
                }
            };
            match VideoEffect::from_name(&name) {
                Some(effect) => config.screen_effects.push(effect),
                None => warnings.push(ConfigWarning::invalid_value(
                    "video.screenEffects",
                    "unknown effect name",
                    "that screen keeps video.effect",
                    None,
                )),
            }
        }
    }
    if let Some(name) = take_lenient("video.effect", raw.effect, warnings, "default clouds") {
        match VideoEffect::from_name(&name) {
            Some(effect) => config.effect = effect,
            None => warnings.push(ConfigWarning::invalid_value(
                "video.effect",
                "unknown effect name",
                "using effect = \"clouds\"",
                None,
            )),
        }
    }
    if let Some(speed) = take_lenient(
        "video.effect_speed",
        raw.effect_speed,
        warnings,
        "default 1000 (1.0x)",
    ) {
        // 0 would freeze the drift, so treat it as "use the default speed".
        config.effect_speed = if speed == 0 { 1000 } else { speed.min(4000) };
    }
    if let Some(sources) = raw.sources {
        let mut parsed = Vec::new();
        let source_list = match sources {
            Lenient::Valid(list) => list,
            Lenient::Invalid(raw_value) => {
                warnings.push(ConfigWarning::invalid_value(
                    "video.sources",
                    "invalid value",
                    "ignoring video sources",
                    Some(&raw_value),
                ));
                Vec::new()
            }
        };
        for (index, source) in source_list.into_iter().enumerate() {
            let field = format!("video.sources[{index}]");
            let Some(source) =
                take_lenient(&field, Some(source), warnings, "dropping source entry")
            else {
                continue;
            };
            match parse_video_source_config(source, index, config_parent, warnings) {
                Ok(source) => parsed.push(source),
                Err(error) => {
                    warnings.push(ConfigWarning::invalid_value(
                        field,
                        error.to_string(),
                        "source skipped",
                        None,
                    ));
                }
            }
        }
        config.sources = parsed;
    }
    config
}

/// Parse one `video.sources` entry.
///
/// A missing local directory is a hard error (the user typed a path that is
/// not there — silently ignoring it would look like the source did nothing),
/// while a malformed remote source only disables that one entry.
fn parse_video_source_config(
    raw: RawVideoSourceConfig,
    index: usize,
    config_parent: &Path,
    warnings: &mut Vec<ConfigWarning>,
) -> Result<VideoSourceConfig> {
    match raw {
        RawVideoSourceConfig::Directory {
            path,
            recursive,
            extra,
        } => {
            warn_unknown_keys(&format!("video.sources[{index}]"), &extra, warnings);
            let path = resolve_path(path, config_parent);
            if !path.exists() || !path.is_dir() {
                anyhow::bail!(
                    "video directory source does not exist or is not a directory: {}",
                    path.display()
                );
            }
            Ok(VideoSourceConfig::Directory { path, recursive })
        }
        RawVideoSourceConfig::Pixabay {
            query,
            order,
            video_type,
            category,
            purity,
            min_width,
            max_items,
            api_key,
            extra,
        } => {
            warn_unknown_keys(&format!("video.sources[{index}]"), &extra, warnings);
            Ok(VideoSourceConfig::Pixabay {
                query: query
                    .map(|query| query.trim().to_string())
                    .filter(|query| !query.is_empty()),
                order: normalize_video_order(order.as_deref()),
                video_type: normalize_video_type(video_type.as_deref()),
                category: category
                    .map(|category| category.trim().to_ascii_lowercase())
                    .filter(|category| !category.is_empty()),
                purity: normalize_video_purity(purity.as_deref()),
                min_width: min_width.unwrap_or(0),
                max_items: max_items.unwrap_or(20).clamp(1, 100),
                api_key: api_key
                    .map(|key| key.trim().to_string())
                    .filter(|key| !key.is_empty()),
            })
        }
    }
}

/// The Pixabay API only honours `latest` and `popular`; anything else
/// degrades to `popular` instead of returning nothing.
fn normalize_video_order(raw: Option<&str>) -> String {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("latest") => "latest".to_string(),
        _ => "popular".to_string(),
    }
}

/// The API's `video_type` filter: `all`, `film` or `animation`.
fn normalize_video_type(raw: Option<&str>) -> String {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("film") => "film".to_string(),
        Some("animation") => "animation".to_string(),
        _ => "all".to_string(),
    }
}

/// Age filter for the video sources.
///
/// `sfw` (the default) keeps the API's SafeSearch on. `nsfw` turns it off,
/// which is the adult-content switch — it mirrors Wallhaven's `purity` on
/// the picture side so one vocabulary covers every source.
fn normalize_video_purity(raw: Option<&str>) -> String {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("nsfw") => "nsfw".to_string(),
        _ => "sfw".to_string(),
    }
}

fn parse_lyrics_config(
    raw: Option<RawLyricsConfig>,
    warnings: &mut Vec<ConfigWarning>,
) -> LyricsConfig {
    let Some(raw) = raw else {
        return LyricsConfig::default();
    };
    warn_unknown_keys("lyrics", &raw.extra, warnings);

    let mut config = LyricsConfig::default();
    if let Some(enabled) = take_lenient("lyrics.enabled", raw.enabled, warnings, "default false") {
        config.enabled = enabled;
    }
    if let Some(offset) = take_lenient("lyrics.offset_ms", raw.offset_ms, warnings, "default 0") {
        config.offset_ms = offset.clamp(-10_000, 10_000);
    }
    if let Some(align) = take_lenient("lyrics.align", raw.align, warnings, "bottom_center") {
        config.align = align;
    }
    if let Some(scale) = take_lenient("lyrics.font_scale", raw.font_scale, warnings, "1000") {
        config.font_scale = scale.clamp(500, 4000);
    }
    if let Some(monitor) = take_lenient("lyrics.monitor", raw.monitor, warnings, "default 0") {
        config.monitor = monitor.clamp(0, 9);
    }
    config
}

fn parse_clock_config(
    raw: Option<RawClockConfig>,
    warnings: &mut Vec<ConfigWarning>,
) -> ClockConfig {
    let Some(raw) = raw else {
        return ClockConfig::default();
    };
    warn_unknown_keys("clock", &raw.extra, warnings);

    let mut config = ClockConfig::default();
    if let Some(enabled) = take_lenient("clock.enabled", raw.enabled, warnings, "default false") {
        config.enabled = enabled;
    }
    if let Some(align) = take_lenient("clock.align", raw.align, warnings, "top_right") {
        config.align = align;
    }
    if let Some(scale) = take_lenient("clock.font_scale", raw.font_scale, warnings, "1000") {
        config.font_scale = scale.clamp(500, 4000);
    }
    if let Some(monitor) = take_lenient("clock.monitor", raw.monitor, warnings, "default 0") {
        config.monitor = monitor.clamp(0, 9);
    }
    config
}

fn parse_weather_config(
    raw: Option<RawWeatherConfig>,
    warnings: &mut Vec<ConfigWarning>,
) -> WeatherConfig {
    let Some(raw) = raw else {
        return WeatherConfig::default();
    };
    warn_unknown_keys("weather", &raw.extra, warnings);

    let mut config = WeatherConfig::default();
    if let Some(enabled) = take_lenient("weather.enabled", raw.enabled, warnings, "default false") {
        config.enabled = enabled;
    }
    if let Some(align) = take_lenient("weather.align", raw.align, warnings, "top_left") {
        config.align = align;
    }
    if let Some(location) = take_lenient(
        "weather.location",
        raw.location,
        warnings,
        "empty = no fetch",
    ) {
        config.location = location.trim().to_string();
    }
    if let Some(refresh) = take_lenient(
        "weather.refresh_min",
        raw.refresh_min,
        warnings,
        "default 30",
    ) {
        config.refresh_min = refresh.clamp(5, 720);
    }
    if let Some(scale) = take_lenient("weather.font_scale", raw.font_scale, warnings, "1000") {
        config.font_scale = scale.clamp(500, 4000);
    }
    if let Some(monitor) = take_lenient("weather.monitor", raw.monitor, warnings, "default 0") {
        config.monitor = monitor.clamp(0, 9);
    }
    config
}

fn parse_organizer_config(
    raw: Option<RawOrganizerConfig>,
    warnings: &mut Vec<ConfigWarning>,
) -> OrganizerConfig {
    let Some(raw) = raw else {
        return OrganizerConfig::default();
    };
    warn_unknown_keys("organizer", &raw.extra, warnings);

    let mut config = OrganizerConfig::default();
    if let Some(enabled) = take_lenient("organizer.enabled", raw.enabled, warnings, "default false")
    {
        config.enabled = enabled;
    }
    if let Some(virtual_icons) = take_lenient(
        "organizer.virtual_icons",
        raw.virtual_icons,
        warnings,
        "default true (virtual cards)",
    ) {
        config.virtual_icons = virtual_icons;
    }
    if let Some(monitor) = take_lenient(
        "organizer.monitor",
        raw.monitor,
        warnings,
        "default 0 (primary)",
    ) {
        config.monitor = monitor.clamp(0, 9);
    }
    if let Some(groups) = take_lenient(
        "organizer.groups",
        raw.groups,
        warnings,
        "using default desktop groups",
    ) {
        config.groups = parse_desktop_groups(groups, warnings);
    }
    if let Some(opacity) = take_lenient("organizer.opacity", raw.opacity, warnings, "default 70") {
        config.opacity = opacity.min(90);
    }
    if let Some(ignore) = take_lenient("organizer.ignore", raw.ignore, warnings, "nothing ignored")
    {
        config.ignore = parse_name_list(&ignore);
    }
    config
}

/// `organizer.groups` entries → editable cards. A missing key keeps the
/// built-in set; an explicit empty array means "no cards" (the user removed
/// them all), which is different from never having configured any.
fn parse_desktop_groups(
    raw_groups: Vec<Lenient<RawDesktopGroup>>,
    warnings: &mut Vec<ConfigWarning>,
) -> Vec<DesktopGroupConfig> {
    let mut groups = Vec::new();
    for (index, raw_group) in raw_groups.into_iter().enumerate() {
        let field = format!("organizer.groups[{index}]");
        let Some(raw_group) =
            take_lenient(&field, Some(raw_group), warnings, "dropping group entry")
        else {
            continue;
        };
        warn_unknown_keys(&field, &raw_group.extra, warnings);

        let title = match raw_group.title {
            Some(Lenient::Valid(title)) => title.trim().to_string(),
            _ => String::new(),
        };
        if title.is_empty() {
            warnings.push(ConfigWarning::invalid_value(
                field,
                "group title must not be empty",
                "dropping group entry",
                None,
            ));
            continue;
        }
        let extensions = match raw_group.extensions {
            Some(Lenient::Valid(raw)) => parse_group_extensions(&raw),
            _ => Vec::new(),
        };
        let kind = match raw_group.kind {
            Some(Lenient::Valid(kind)) => match kind.trim().to_ascii_lowercase().as_str() {
                "dirs" | "dir" | "folder" | "folders" => DesktopGroupKind::Dirs,
                "other" => DesktopGroupKind::Other,
                "ext" | "extension" | "extensions" => DesktopGroupKind::Ext,
                other => {
                    warnings.push(ConfigWarning::invalid_value(
                        format!("{field}.kind"),
                        format!("unknown group kind '{other}'"),
                        "treating it as an extension group",
                        None,
                    ));
                    DesktopGroupKind::Ext
                }
            },
            _ if extensions.is_empty() => DesktopGroupKind::Other,
            _ => DesktopGroupKind::Ext,
        };
        let color = match raw_group.color {
            Some(Lenient::Valid(raw)) => {
                let parsed = parse_group_color(&raw);
                if parsed.is_none() {
                    warnings.push(ConfigWarning::invalid_value(
                        format!("{field}.color"),
                        format!("'{raw}' is not a #RRGGBB colour"),
                        "using the default card colour",
                        None,
                    ));
                }
                parsed
            }
            _ => None,
        };
        let include = match raw_group.include {
            Some(Lenient::Valid(raw)) => parse_name_list(&raw),
            _ => Vec::new(),
        };
        let enabled = match raw_group.enabled {
            Some(Lenient::Valid(enabled)) => enabled,
            _ => true,
        };
        let monitor = match raw_group.monitor {
            Some(Lenient::Valid(monitor)) => Some(monitor),
            _ => None,
        };
        groups.push(DesktopGroupConfig {
            title,
            kind,
            extensions,
            color,
            include,
            enabled,
            monitor,
        });
    }
    groups
}

/// "doc, .PDF  xlsx" → ["doc", "pdf", "xlsx"].
fn parse_group_extensions(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|part| part.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

/// "#7FB4FF" / "7fb4ff" → RGB.
fn parse_group_color(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |start: usize| u8::from_str_radix(&hex[start..start + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

/// Comma/semicolon/newline separated names, kept as typed.
fn parse_name_list(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c == ';' || c == '\n')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn parse_note_config(raw: Option<RawNoteConfig>, warnings: &mut Vec<ConfigWarning>) -> NoteConfig {
    let Some(raw) = raw else {
        return NoteConfig::default();
    };
    warn_unknown_keys("note", &raw.extra, warnings);

    let mut config = NoteConfig::default();
    if let Some(enabled) = take_lenient("note.enabled", raw.enabled, warnings, "default false") {
        config.enabled = enabled;
    }
    if let Some(align) = take_lenient("note.align", raw.align, warnings, "top_left") {
        config.align = align;
    }
    if let Some(text) = take_lenient("note.text", raw.text, warnings, "empty = hidden") {
        config.text = text;
    }
    if let Some(scale) = take_lenient("note.font_scale", raw.font_scale, warnings, "1000") {
        config.font_scale = scale.clamp(500, 4000);
    }
    if let Some(monitor) = take_lenient("note.monitor", raw.monitor, warnings, "default 0") {
        config.monitor = monitor.clamp(0, 9);
    }
    config
}

fn parse_sysmon_config(
    raw: Option<RawSysmonConfig>,
    warnings: &mut Vec<ConfigWarning>,
) -> SysmonConfig {
    let Some(raw) = raw else {
        return SysmonConfig::default();
    };
    warn_unknown_keys("sysmon", &raw.extra, warnings);

    let mut config = SysmonConfig::default();
    if let Some(enabled) = take_lenient("sysmon.enabled", raw.enabled, warnings, "default false") {
        config.enabled = enabled;
    }
    if let Some(align) = take_lenient("sysmon.align", raw.align, warnings, "top_right") {
        config.align = align;
    }
    if let Some(refresh) =
        take_lenient("sysmon.refresh_sec", raw.refresh_sec, warnings, "default 2")
    {
        config.refresh_sec = refresh.clamp(1, 60);
    }
    if let Some(scale) = take_lenient("sysmon.font_scale", raw.font_scale, warnings, "1000") {
        config.font_scale = scale.clamp(500, 4000);
    }
    if let Some(monitor) = take_lenient("sysmon.monitor", raw.monitor, warnings, "default 0") {
        config.monitor = monitor.clamp(0, 9);
    }
    config
}

/// Parse one of the six shared-shape local widgets. `defaults` supplies the
/// per-widget align/refresh/value so a missing section yields a sensible idle
/// config without spamming warnings.
fn parse_desktop_widget(
    name: &'static str,
    raw: Option<RawDesktopWidgetConfig>,
    defaults: DesktopWidgetConfig,
    warnings: &mut Vec<ConfigWarning>,
) -> DesktopWidgetConfig {
    let Some(raw) = raw else {
        return defaults;
    };
    warn_unknown_keys(name, &raw.extra, warnings);

    let mut config = defaults;
    if let Some(enabled) = take_lenient(
        &format!("{name}.enabled"),
        raw.enabled,
        warnings,
        "default false",
    ) {
        config.enabled = enabled;
    }
    if let Some(align) = take_lenient(
        &format!("{name}.align"),
        raw.align,
        warnings,
        "default align",
    ) {
        config.align = align;
    }
    if let Some(scale) = take_lenient(
        &format!("{name}.font_scale"),
        raw.font_scale,
        warnings,
        "1000",
    ) {
        config.font_scale = scale.clamp(500, 4000);
    }
    if let Some(monitor) = take_lenient(
        &format!("{name}.monitor"),
        raw.monitor,
        warnings,
        "default 0",
    ) {
        config.monitor = monitor.clamp(0, 9);
    }
    if let Some(refresh) = take_lenient(
        &format!("{name}.refresh_sec"),
        raw.refresh_sec,
        warnings,
        "widget default",
    ) {
        config.refresh_sec = refresh.clamp(1, 3600);
    }
    if let Some(value) = take_lenient(
        &format!("{name}.value"),
        raw.value,
        warnings,
        "widget default",
    ) {
        config.value = value;
    }
    config
}

fn default_raw_image_sources(config_parent: &Path) -> Vec<RawSourceConfig> {
    let fallback_path = if let Some(path) = dirs::picture_dir() {
        if path.exists() && path.is_dir() {
            path
        } else if let Some(home) = dirs::home_dir() {
            let home_pictures = home.join("Pictures");
            if home_pictures.exists() && home_pictures.is_dir() {
                home_pictures
            } else {
                config_parent.to_path_buf()
            }
        } else {
            config_parent.to_path_buf()
        }
    } else if let Some(home) = dirs::home_dir() {
        let home_pictures = home.join("Pictures");
        if home_pictures.exists() && home_pictures.is_dir() {
            home_pictures
        } else {
            config_parent.to_path_buf()
        }
    } else {
        config_parent.to_path_buf()
    };

    vec![RawSourceConfig::Directory {
        path: fallback_path,
        recursive: true,
        extensions: Some(
            ["jpg", "jpeg", "png", "webp", "bmp", "gif"]
                .into_iter()
                .map(|x| x.to_string())
                .collect(),
        ),
        extra: hcl::Map::new(),
    }]
}

fn parse_shader_config(
    raw: Option<RawShaderConfig>,
    renderer: RendererMode,
    warnings: &mut Vec<ConfigWarning>,
) -> Result<Option<ShaderConfig>> {
    let Some(raw) = raw else {
        if renderer == RendererMode::Shader {
            return Ok(Some(default_shader_config()));
        }
        return Ok(None);
    };
    warn_unknown_keys("shader", &raw.extra, warnings);

    let mut target_fps = take_lenient(
        "shader.target_fps",
        raw.target_fps,
        warnings,
        "using default shader FPS",
    )
    .unwrap_or(DEFAULT_SHADER_TARGET_FPS);
    if target_fps == 0 || target_fps > 240 {
        warnings.push(ConfigWarning::invalid_value(
            "shader.target_fps",
            format!("must be between 1 and 240, got {target_fps}"),
            format!("using default {DEFAULT_SHADER_TARGET_FPS}"),
            None,
        ));
        target_fps = DEFAULT_SHADER_TARGET_FPS;
    }

    let mut idle_fps = take_lenient(
        "shader.idle_fps",
        raw.idle_fps,
        warnings,
        "using default idle FPS",
    )
    .unwrap_or(DEFAULT_SHADER_IDLE_FPS);
    if idle_fps > 240 {
        warnings.push(ConfigWarning::invalid_value(
            "shader.idle_fps",
            format!("must be between 0 and 240, got {idle_fps}"),
            format!("using default {DEFAULT_SHADER_IDLE_FPS}"),
            None,
        ));
        idle_fps = DEFAULT_SHADER_IDLE_FPS;
    }

    let mut resolution = take_lenient(
        "shader.resolution",
        raw.resolution,
        warnings,
        "using default shader resolution",
    )
    .unwrap_or(DEFAULT_SHADER_RESOLUTION_PERCENT);
    if resolution == 0 || resolution > 100 {
        warnings.push(ConfigWarning::invalid_value(
            "shader.resolution",
            format!("must be between 1 and 100, got {resolution}"),
            format!("using default {DEFAULT_SHADER_RESOLUTION_PERCENT}"),
            None,
        ));
        resolution = DEFAULT_SHADER_RESOLUTION_PERCENT;
    }

    let mut name = take_lenient(
        "shader.name",
        raw.name,
        warnings,
        "using default shader name",
    )
    .unwrap_or_else(|| DEFAULT_SHADER_NAME.to_string())
    .trim()
    .to_string();
    if name.is_empty() {
        warnings.push(ConfigWarning::invalid_value(
            "shader.name",
            "must not be empty",
            format!("using default {DEFAULT_SHADER_NAME}"),
            None,
        ));
        name = DEFAULT_SHADER_NAME.to_string();
    }
    let name = if name == LEGACY_SHADER_NAME {
        DEFAULT_SHADER_NAME.to_string()
    } else {
        name
    };

    let mouse_enabled = take_lenient(
        "shader.mouse_enabled",
        raw.mouse_enabled,
        warnings,
        "using shader mouse default",
    )
    .unwrap_or(false);
    let desktop_scope = take_lenient(
        "shader.desktop_scope",
        raw.desktop_scope,
        warnings,
        "using shader desktop scope default",
    )
    .unwrap_or(ShaderDesktopScope::Virtual);
    let color_space = take_lenient(
        "shader.color_space",
        raw.color_space,
        warnings,
        "using shader color space default",
    )
    .unwrap_or(DEFAULT_SHADER_COLOR_SPACE);

    Ok(Some(ShaderConfig {
        name,
        target_fps,
        idle_fps,
        resolution,
        mouse_enabled,
        desktop_scope,
        color_space,
    }))
}

fn default_shader_config() -> ShaderConfig {
    ShaderConfig {
        name: DEFAULT_SHADER_NAME.to_string(),
        target_fps: DEFAULT_SHADER_TARGET_FPS,
        idle_fps: DEFAULT_SHADER_IDLE_FPS,
        resolution: DEFAULT_SHADER_RESOLUTION_PERCENT,
        mouse_enabled: false,
        desktop_scope: ShaderDesktopScope::Virtual,
        color_space: DEFAULT_SHADER_COLOR_SPACE,
    }
}

fn parse_sources(
    raw_sources: Vec<Lenient<RawSourceConfig>>,
    config_parent: &Path,
    warnings: &mut Vec<ConfigWarning>,
) -> Vec<SourceConfig> {
    let mut sources = Vec::new();
    for (index, raw_source) in raw_sources.into_iter().enumerate() {
        let field = format!("image.sources[{index}]");
        let Some(source) =
            take_lenient(&field, Some(raw_source), warnings, "dropping source entry")
        else {
            continue;
        };
        warn_unknown_source_keys(&field, &source, warnings);
        match validate_source(source, config_parent) {
            Ok(source) => sources.push(source),
            Err(error) => warnings.push(ConfigWarning::invalid_value(
                field,
                error.to_string(),
                "dropping source entry",
                None,
            )),
        }
    }
    sources
}

/// Parse the auxiliary `rssFeeds` list.
///
/// Entries are preview-only helpers for the RSS tab, so an invalid one is
/// dropped with a warning instead of failing the whole config: the tab should
/// still open with whatever feeds are readable.
fn parse_rss_feeds(
    raw_feeds: Option<Vec<Lenient<RawRssFeed>>>,
    warnings: &mut Vec<ConfigWarning>,
) -> Vec<RssFeed> {
    let mut feeds = Vec::new();
    for (index, raw_feed) in raw_feeds.unwrap_or_default().into_iter().enumerate() {
        let field = format!("rssFeeds[{index}]");
        let Some(raw_feed) = take_lenient(&field, Some(raw_feed), warnings, "dropping feed entry")
        else {
            continue;
        };
        warn_unknown_keys(&field, &raw_feed.extra, warnings);
        let url = raw_feed.url.trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            warnings.push(ConfigWarning::invalid_value(
                field,
                "feed url must start with http:// or https://",
                "dropping feed entry",
                None,
            ));
            continue;
        }
        let max_items = raw_feed
            .max_items
            .unwrap_or(DEFAULT_RSS_FEED_ITEMS)
            .clamp(1, MAX_RSS_FEED_ITEMS);
        let title = raw_feed
            .title
            .map(|title| title.trim().to_string())
            .filter(|title| !title.is_empty());
        feeds.push(RssFeed {
            url,
            title,
            max_items,
        });
    }
    feeds
}

fn default_sources(config_parent: &Path, warnings: &mut Vec<ConfigWarning>) -> Vec<SourceConfig> {
    let mut sources = Vec::new();
    for source in default_raw_image_sources(config_parent) {
        match validate_source(source, config_parent) {
            Ok(source) => sources.push(source),
            Err(error) => warnings.push(ConfigWarning::invalid_value(
                "image.sources",
                error.to_string(),
                "dropping source entry",
                None,
            )),
        }
    }

    if sources.is_empty() {
        sources.push(SourceConfig::Directory {
            path: config_parent.to_path_buf(),
            recursive: true,
            extensions: Some(
                ["jpg", "jpeg", "png", "webp", "bmp", "gif"]
                    .into_iter()
                    .map(|x| x.to_string())
                    .collect(),
            ),
        });
    }
    sources
}

fn warn_unknown_source_keys(
    source_path: &str,
    source: &RawSourceConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    match source {
        RawSourceConfig::File { extra, .. }
        | RawSourceConfig::Directory { extra, .. }
        | RawSourceConfig::Rss { extra, .. }
        | RawSourceConfig::Wallhaven { extra, .. }
        | RawSourceConfig::Bing { extra, .. }
        | RawSourceConfig::Pixabay { extra, .. } => warn_unknown_keys(source_path, extra, warnings),
    }
}

fn warn_unknown_keys(
    prefix: &str,
    extras: &hcl::Map<String, hcl::Value>,
    warnings: &mut Vec<ConfigWarning>,
) {
    for (key, value) in extras {
        let key_path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        warnings.push(ConfigWarning::unknown_key(key_path, value));
    }
}

fn take_lenient<T>(
    key_path: &str,
    value: Option<Lenient<T>>,
    warnings: &mut Vec<ConfigWarning>,
    fallback: &str,
) -> Option<T> {
    match value {
        Some(Lenient::Valid(value)) => Some(value),
        Some(Lenient::Invalid(raw_value)) => {
            warnings.push(ConfigWarning::invalid_value(
                key_path,
                "invalid value",
                fallback,
                Some(&raw_value),
            ));
            None
        }
        None => None,
    }
}

fn parse_duration_field_with_warnings(
    field_name: &str,
    value: Option<Lenient<DurationInput>>,
    default_secs: u64,
    warnings: &mut Vec<ConfigWarning>,
) -> u64 {
    match value {
        Some(Lenient::Valid(value)) => {
            match parse_duration_field(field_name, Some(value), default_secs) {
                Ok(secs) => secs,
                Err(error) => {
                    warnings.push(ConfigWarning::invalid_value(
                        field_name,
                        error.to_string(),
                        format!("using default {default_secs}s"),
                        None,
                    ));
                    default_secs
                }
            }
        }
        Some(Lenient::Invalid(raw_value)) => {
            warnings.push(ConfigWarning::invalid_value(
                field_name,
                "invalid duration value",
                format!("using default {default_secs}s"),
                Some(&raw_value),
            ));
            default_secs
        }
        None => default_secs,
    }
}

fn parse_duration_field(
    field_name: &str,
    value: Option<DurationInput>,
    default_secs: u64,
) -> Result<u64> {
    match value {
        Some(DurationInput::Seconds(secs)) => Ok(secs),
        Some(DurationInput::Text(raw)) => parse_duration_string(field_name, &raw),
        None => Ok(default_secs),
    }
}

fn parse_duration_string(field_name: &str, raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let Some((unit_pos, unit_char)) = trimmed
        .char_indices()
        .rev()
        .find(|(_, ch)| !ch.is_whitespace())
    else {
        bail!(
            "{field_name} must be a positive integer or duration string like \"40s\", \"12m\", \"3h\""
        );
    };

    let unit = unit_char.to_ascii_lowercase();
    let multiplier = match unit {
        's' => 1_u64,
        'm' => 60_u64,
        'h' => 3600_u64,
        _ => {
            bail!(
                "{field_name} has invalid duration unit \"{unit_char}\"; expected one of: s, m, h"
            )
        }
    };

    let number_str = trimmed[..unit_pos].trim();
    if number_str.is_empty() || !number_str.chars().all(|ch| ch.is_ascii_digit()) {
        bail!(
            "{field_name} must be a positive integer followed by s/m/h, for example \"40s\", \"12m\", \"3h\""
        );
    }

    let value = number_str.parse::<u64>().with_context(|| {
        format!("{field_name} must contain a valid integer before its unit; got \"{number_str}\"")
    })?;

    value.checked_mul(multiplier).with_context(|| {
        format!("{field_name} duration is too large to represent in seconds: \"{trimmed}\"")
    })
}

fn validate_source(source: RawSourceConfig, config_parent: &Path) -> Result<SourceConfig> {
    match source {
        RawSourceConfig::File { path, .. } => {
            let path = resolve_path(path, config_parent);
            if !path.exists() || !path.is_file() {
                bail!(
                    "file source does not exist or is not a file: {}",
                    path.display()
                );
            }
            Ok(SourceConfig::File { path })
        }
        RawSourceConfig::Directory {
            path,
            recursive,
            extensions,
            ..
        } => {
            let path = resolve_path(path, config_parent);
            if !path.exists() || !path.is_dir() {
                bail!(
                    "directory source does not exist or is not a directory: {}",
                    path.display()
                );
            }
            let extensions = extensions.map(|values| {
                values
                    .into_iter()
                    .map(|x| x.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
            });
            Ok(SourceConfig::Directory {
                path,
                recursive,
                extensions,
            })
        }
        RawSourceConfig::Rss {
            url,
            max_items,
            download_dir,
            ..
        } => {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                bail!("rss url must start with http:// or https://: {url}");
            }
            let download_dir = download_dir.map(|p| resolve_path(p, config_parent));
            Ok(SourceConfig::Rss {
                url,
                max_items: max_items.unwrap_or(1000),
                download_dir,
            })
        }
        RawSourceConfig::Wallhaven {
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
            ..
        } => Ok(SourceConfig::Wallhaven {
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
            max_items: max_items.unwrap_or(24).clamp(1, 1000),
            api_key,
        }),
        RawSourceConfig::Bing { max_items, .. } => Ok(SourceConfig::Bing {
            max_items: max_items
                .unwrap_or(crate::sources::bing::DEFAULT_MAX_ITEMS)
                .clamp(1, crate::sources::bing::MAX_ITEMS),
        }),
        RawSourceConfig::Pixabay {
            query,
            order,
            max_items,
            api_key,
            ..
        } => Ok(SourceConfig::Pixabay {
            query,
            order,
            max_items: max_items
                .unwrap_or(crate::sources::pixabay::DEFAULT_MAX_ITEMS)
                .clamp(1, crate::sources::pixabay::MAX_PER_PAGE),
            api_key,
        }),
    }
}

fn resolve_path(path: PathBuf, config_parent: &Path) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        config_parent.join(path)
    }
}

fn hcl_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace('"', "\\\"")
}

fn normalize_updater_feed_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("updater.feedUrl must not be empty");
    }

    let parsed = url::Url::parse(trimmed)
        .with_context(|| format!("updater.feedUrl must be a valid URL: {trimmed}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("updater.feedUrl must use http:// or https://");
    }

    Ok(trimmed.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn has_warning(warnings: &[ConfigWarning], key_path: &str) -> bool {
        warnings.iter().any(|warning| warning.key_path == key_path)
    }

    #[test]
    fn parses_desktop_widgets_with_defaults_and_values() {
        let raw = r#"
            renderer = "video"
            calendar = { enabled = true, align = "top_right", value = "date", monitor = 2 }
            network = { enabled = true, refresh_sec = 5 }
            countdown = { enabled = true, value = "2027-01-01 新年", font_scale = 1500 }
            disk = { enabled = true, value = "C:,D:" }
        "#;
        let cfg = parse_from_str(raw, Path::new("nvdesk.hcl")).unwrap();
        assert!(cfg.calendar.enabled);
        assert_eq!(cfg.calendar.value, "date");
        assert_eq!(cfg.calendar.monitor, 2);
        assert_eq!(cfg.calendar.align, WidgetAlign::TopRight);
        assert!(cfg.network.enabled);
        assert_eq!(cfg.network.refresh_sec, 5);
        assert!(cfg.countdown.enabled);
        assert_eq!(cfg.countdown.value, "2027-01-01 新年");
        assert_eq!(cfg.countdown.font_scale, 1500);
        assert_eq!(cfg.disk.value, "C:,D:");
        // omitted sections fall back to their per-widget defaults
        assert!(!cfg.uptime.enabled);
        assert_eq!(cfg.uptime.refresh_sec, 60);
        assert!(!cfg.battery.enabled);
    }

    #[test]
    fn proctop_defaults_to_the_portrait_display() {
        // The resource-hotspot list is tall and narrow: it belongs on the
        // portrait panel, so the default anchor is the portrait display.
        let cfg = parse_from_str("renderer = \"video\"", Path::new("nvdesk.hcl")).unwrap();
        assert_eq!(
            cfg.proctop.monitor,
            crate::displays::preferred_monitor(),
            "proctop must default to the preferred (portrait) display"
        );
        // An explicit value still wins.
        let raw = r#" proctop = { enabled = true, monitor = 2 } "#;
        let cfg = parse_from_str(raw, Path::new("nvdesk.hcl")).unwrap();
        assert_eq!(cfg.proctop.monitor, 2);
    }

    #[test]
    fn desktop_widgets_clamp_out_of_range_values() {
        let raw = r#"
            network = { refresh_sec = 99999, font_scale = 10, monitor = 99 }
        "#;
        let cfg = parse_from_str(raw, Path::new("nvdesk.hcl")).unwrap();
        assert_eq!(cfg.network.refresh_sec, 3600);
        assert_eq!(cfg.network.font_scale, 500);
        assert_eq!(cfg.network.monitor, 9);
    }

    #[test]
    fn parses_valid_config() {
        let tmp = tempdir().unwrap();
        let img = tmp.path().join("a.jpg");
        let dir = tmp.path().join("imgs");
        fs::write(&img, b"not-an-image").unwrap();
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  timer = 15
  remoteUpdateTimer = 600
  sources = [
    {{ type = "file", path = "{}" }},
    {{ type = "directory", path = "{}", recursive = false }},
    {{ type = "rss", url = "https://example.com/feed.xml", max_items = 20 }}
  ]
}}
"#,
            hcl_path(&img),
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(cfg.image.timer.as_secs(), 15);
        assert_eq!(cfg.image.remote_update_timer.as_secs(), 600);
        assert_eq!(cfg.image.sources.len(), 3);
    }

    #[test]
    fn organizer_virtual_icons_defaults_off_and_honours_true() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nvdesk.hcl");

        let cfg = parse_from_str("organizer = { enabled = true }\n", &path).unwrap();
        assert!(
            !cfg.organizer.virtual_icons,
            "rework default: real icons (native interaction, no hidden layer)"
        );

        let cfg = parse_from_str(
            "organizer = {\n  enabled = true\n  virtual_icons = true\n}\n",
            &path,
        )
        .unwrap();
        assert!(
            cfg.organizer.virtual_icons,
            "HCL must be able to opt back into the virtual-card fallback route"
        );
    }

    #[test]
    fn organizer_groups_are_editable_and_default_when_absent() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nvdesk.hcl");

        // Absent key → built-in cards, in display order.
        let cfg = parse_from_str("organizer = { enabled = true }\n", &path).unwrap();
        assert_eq!(cfg.organizer.groups, default_desktop_groups());
        assert_eq!(cfg.organizer.groups.last().unwrap().title, "其他");

        // Custom cards keep order, kind, normalized extensions and the flag.
        let raw = r#"
organizer = {
  enabled = true
  groups = [
    { title = "项目", kind = "ext", extensions = " .PSD, ai ", enabled = true },
    { title = "目录", kind = "dirs" },
    { title = "杂物", kind = "other", enabled = false }
  ]
}
"#;
        let cfg = parse_from_str(raw, &path).unwrap();
        let groups = &cfg.organizer.groups;
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].title, "项目");
        assert_eq!(groups[0].kind, DesktopGroupKind::Ext);
        assert_eq!(
            groups[0].extensions,
            vec!["psd".to_string(), "ai".to_string()]
        );
        assert_eq!(groups[1].kind, DesktopGroupKind::Dirs);
        assert!(!groups[2].enabled);

        // An explicit empty list means "no cards", not "restore the defaults".
        let cfg = parse_from_str("organizer = { groups = [] }\n", &path).unwrap();
        assert!(cfg.organizer.groups.is_empty());

        // A newly added extension card may start empty and be filled in later.
        let cfg = parse_from_str(
            r#"organizer = { groups = [ { title = "新分组", kind = "ext" } ] }"#,
            &path,
        )
        .unwrap();
        assert_eq!(cfg.organizer.groups.len(), 1);
        assert!(cfg.organizer.groups[0].extensions.is_empty());
    }

    #[test]
    fn parses_weather_config_and_clamps_refresh() {
        let tmp = tempdir().unwrap();
        let raw = r#"
weather = {
  enabled = true
  align = "top_center"
  location = "北京"
  refresh_min = 1
  font_scale = 1200
}
"#;
        let cfg = parse_from_str(raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(cfg.weather.enabled);
        assert_eq!(cfg.weather.align, WidgetAlign::TopCenter);
        assert_eq!(cfg.weather.location, "北京");
        assert_eq!(cfg.weather.refresh_min, 5); // clamped from 1
        assert_eq!(cfg.weather.font_scale, 1200);

        // Absent block → defaults (disabled, no location).
        let cfg2 = parse_from_str("renderer = \"image\"", &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(!cfg2.weather.enabled);
        assert!(cfg2.weather.location.is_empty());
        assert_eq!(cfg2.weather.refresh_min, 30);
    }

    #[test]
    fn falls_back_for_tiny_timer() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  timer = 2
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(parsed.config.image.timer.as_secs(), DEFAULT_TIMER_SECS);
        assert!(has_warning(&parsed.warnings, "image.timer"));
    }

    #[test]
    fn generated_default_hcl_parses() {
        let tmp = tempdir().unwrap();
        let pictures = tmp.path().join("Pictures");
        fs::create_dir_all(&pictures).unwrap();

        let raw = default_hcl(&pictures);
        assert!(raw.contains("name = \"gradient_glossy\""));
        assert!(raw.contains("color_space = \"unorm\""));
        assert!(raw.contains("resolution = 100"));
        assert!(raw.contains("updater = {"));
        assert!(raw.contains(&format!(
            "#{{ type = \"directory\", path = \"{}\" }}",
            hcl_path(&pictures)
        )));
        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        // `default_hcl` uses explicit template durations (3h / 2h), not parser fallback defaults.
        assert_eq!(cfg.image.timer.as_secs(), 10_800);
        assert_eq!(cfg.image.remote_update_timer.as_secs(), 7_200);
        assert!(cfg.updater.enabled);
        assert_eq!(cfg.updater.check_interval.as_secs(), 21_600);
        assert_eq!(cfg.updater.feed_url, DEFAULT_UPDATER_FEED_URL);
        assert_eq!(cfg.image.sources.len(), 1);

        match &cfg.image.sources[0] {
            SourceConfig::Rss {
                url,
                max_items,
                download_dir,
            } => {
                assert_eq!(url, "https://mrrtt.me/atv");
                assert_eq!(*max_items, 1000);
                assert!(download_dir.is_none());
            }
            _ => panic!("expected RSS source in generated config"),
        }

        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.color_space, ShaderColorSpace::Unorm);
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
    }

    /// The RSS tab writes `maxItems` — the key the wallhaven source uses — while
    /// hand-written configs have always used `max_items`. Both must reach the
    /// same field, otherwise a promoted feed would rotate the 1000-item default
    /// while the UI claimed "最多 20 项".
    #[test]
    fn rss_source_accepts_both_item_key_spellings() {
        let tmp = tempdir().unwrap();
        for (key, expected) in [("max_items", 20usize), ("maxItems", 30)] {
            let raw = format!(
                r#"image = {{
  sources = [ {{ type = "rss", url = "https://example.com/feed.xml", {key} = {} }} ]
}}
"#,
                expected
            );
            let parsed =
                parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
            assert!(
                parsed.warnings.is_empty(),
                "{key} should be a recognised field, got {:?}",
                parsed.warnings
            );
            let SourceConfig::Rss { max_items, .. } = parsed.config.image.sources[0].clone() else {
                panic!("the rss source should parse for key {key}");
            };
            assert_eq!(max_items, expected, "key {key}");
        }
    }

    #[test]
    fn deprecated_shader_fields_are_ignored() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  name = "gradient_glossy"
  quality = "ultra"
  memory_target_mb = 9999
  power_preference = "not_a_real_mode"
  max_frame_latency = 99
  crate_path = "shaders/legacy"
  hot_reload = true
  reload_debounce_ms = 500
  target_fps = 75
  mouse_enabled = true
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.name, "gradient_glossy");
        assert_eq!(shader.target_fps, 75);
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
        assert!(shader.mouse_enabled);
        assert_eq!(shader.desktop_scope, ShaderDesktopScope::Virtual);
        assert_eq!(shader.color_space, ShaderColorSpace::Unorm);

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(has_warning(&parsed.warnings, "shader.quality"));
        assert!(has_warning(&parsed.warnings, "shader.memory_target_mb"));
        assert!(has_warning(&parsed.warnings, "shader.power_preference"));
        assert!(has_warning(&parsed.warnings, "shader.max_frame_latency"));
        assert!(has_warning(&parsed.warnings, "shader.crate_path"));
        assert!(has_warning(&parsed.warnings, "shader.hot_reload"));
        assert!(has_warning(&parsed.warnings, "shader.reload_debounce_ms"));
    }

    #[test]
    fn legacy_shader_name_alias_maps_to_gradient_glossy() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  name = "gradient_shader"
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.name, "gradient_glossy");
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
        assert_eq!(shader.desktop_scope, ShaderDesktopScope::Virtual);
        assert_eq!(shader.color_space, ShaderColorSpace::Unorm);
    }

    #[test]
    fn parses_shader_desktop_scope() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  name = "gradient_glossy"
  desktop_scope = "primary"
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.desktop_scope, ShaderDesktopScope::Primary);
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
        assert_eq!(shader.color_space, ShaderColorSpace::Unorm);
    }

    #[test]
    fn ignores_shader_quality_options() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  quality = "ultra"
}}
"#,
            hcl_path(&dir)
        );
        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.name, "gradient_glossy");
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
        assert_eq!(shader.desktop_scope, ShaderDesktopScope::Virtual);
        assert_eq!(shader.color_space, ShaderColorSpace::Unorm);
    }

    #[test]
    fn parses_shader_color_space_options() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  color_space = "srgb"
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.color_space, ShaderColorSpace::Srgb);
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
    }

    #[test]
    fn falls_back_for_invalid_shader_color_space_options() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  color_space = "display_p3"
}}
"#,
            hcl_path(&dir)
        );
        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = parsed.config.shader.expect("shader config should exist");
        assert_eq!(shader.color_space, ShaderColorSpace::Unorm);
        assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
        assert!(has_warning(&parsed.warnings, "shader.color_space"));
    }

    #[test]
    fn parses_shader_resolution_percentage() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  resolution = 50
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let shader = cfg.shader.expect("shader config should exist");
        assert_eq!(shader.resolution, 50);
    }

    #[test]
    fn falls_back_for_invalid_shader_resolution_percentage() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        for resolution in [0_u16, 101_u16] {
            let raw = format!(
                r#"
renderer = "shader"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
shader = {{
  resolution = {}
}}
"#,
                hcl_path(&dir),
                resolution
            );

            let parsed =
                parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
            let shader = parsed.config.shader.expect("shader config should exist");
            assert_eq!(shader.resolution, DEFAULT_SHADER_RESOLUTION_PERCENT);
            assert!(has_warning(&parsed.warnings, "shader.resolution"));
        }
    }

    #[test]
    fn parses_duration_strings_for_timer_fields() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  timer = "40s"
  remoteUpdateTimer = "12m"
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(cfg.image.timer.as_secs(), 40);
        assert_eq!(cfg.image.remote_update_timer.as_secs(), 720);
    }

    #[test]
    fn parses_case_insensitive_duration_strings_with_spaces() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  timer = "3 H"
  remoteUpdateTimer = "40 S"
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(cfg.image.timer.as_secs(), 10_800);
        assert_eq!(cfg.image.remote_update_timer.as_secs(), 40);
    }

    #[test]
    fn falls_back_for_invalid_duration_string_formats() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        for timer in [
            "\"40\"",
            "\"1d\"",
            "\"abc\"",
            "\"-5m\"",
            "\"1.5h\"",
            "\"1h30m\"",
        ] {
            let raw = format!(
                r#"
image = {{
  timer = {}
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
                timer,
                hcl_path(&dir)
            );
            let parsed =
                parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
            assert_eq!(
                parsed.config.image.timer.as_secs(),
                DEFAULT_TIMER_SECS,
                "expected image.timer={} to fallback",
                timer
            );
            assert!(
                has_warning(&parsed.warnings, "image.timer"),
                "expected image.timer={} warning",
                timer
            );
        }
    }

    #[test]
    fn falls_back_for_values_below_duration_minimums() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let tiny_timer = format!(
            r#"
image = {{
  timer = "2s"
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );
        let parsed_timer =
            parse_from_str_with_warnings(&tiny_timer, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            parsed_timer.config.image.timer.as_secs(),
            DEFAULT_TIMER_SECS
        );
        assert!(has_warning(&parsed_timer.warnings, "image.timer"));

        let tiny_remote = format!(
            r#"
image = {{
  timer = "10s"
  remoteUpdateTimer = "20s"
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );
        let parsed_remote =
            parse_from_str_with_warnings(&tiny_remote, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            parsed_remote.config.image.remote_update_timer.as_secs(),
            DEFAULT_REMOTE_UPDATE_TIMER_SECS
        );
        assert!(has_warning(
            &parsed_remote.warnings,
            "image.remoteUpdateTimer"
        ));
    }

    #[test]
    fn falls_back_for_overflowing_duration_values() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let huge = format!("\"{}h\"", u64::MAX);
        let raw = format!(
            r#"
image = {{
  timer = {}
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            huge,
            hcl_path(&dir)
        );

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(parsed.config.image.timer.as_secs(), DEFAULT_TIMER_SECS);
        assert!(has_warning(&parsed.warnings, "image.timer"));
    }

    #[test]
    fn missing_image_uses_defaults() {
        let tmp = tempdir().unwrap();

        let raw = "";
        let cfg = parse_from_str(raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(cfg.image.timer.as_secs(), 300);
        assert_eq!(cfg.image.remote_update_timer.as_secs(), 3600);
        assert!(cfg.updater.enabled);
        assert_eq!(cfg.updater.check_interval.as_secs(), 21_600);
        assert_eq!(cfg.updater.feed_url, DEFAULT_UPDATER_FEED_URL);
        assert_eq!(cfg.image.format, OutputFormat::Jpg);
        assert_eq!(cfg.image.jpeg_quality, 90);
        assert_eq!(cfg.image.sources.len(), 1);
    }

    #[test]
    fn parses_explicit_updater_config() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
updater = {{
  enabled = false
  checkInterval = "45m"
  feedUrl = "https://updates.example.com/nvdesk/"
}}
"#,
            hcl_path(&dir)
        );

        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(!cfg.updater.enabled);
        assert_eq!(cfg.updater.check_interval.as_secs(), 2_700);
        assert_eq!(cfg.updater.feed_url, "https://updates.example.com/nvdesk");
    }

    #[test]
    fn falls_back_for_invalid_updater_check_interval() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
updater = {{
  checkInterval = "5m"
}}
"#,
            hcl_path(&dir)
        );

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            parsed.config.updater.check_interval.as_secs(),
            DEFAULT_UPDATER_CHECK_INTERVAL_SECS
        );
        assert!(has_warning(&parsed.warnings, "updater.checkInterval"));
    }

    #[test]
    fn falls_back_for_invalid_updater_feed_scheme() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
updater = {{
  feedUrl = "ftp://updates.example.com/nvdesk"
}}
"#,
            hcl_path(&dir)
        );

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(parsed.config.updater.feed_url, DEFAULT_UPDATER_FEED_URL);
        assert!(has_warning(&parsed.warnings, "updater.feedUrl"));
    }

    #[test]
    fn warns_for_unknown_legacy_top_level_image_keys() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
image_format = "png"
sources = [ {{ type = "directory", path = "{}" }} ]
"#,
            hcl_path(&dir)
        );

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(has_warning(&parsed.warnings, "image_format"));
        assert!(has_warning(&parsed.warnings, "sources"));
    }

    #[test]
    fn warns_for_unknown_legacy_top_level_timer() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
timer = 15
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );

        let parsed = parse_from_str_with_warnings(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(has_warning(&parsed.warnings, "timer"));
    }

    #[test]
    fn parses_tray_double_click_action() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("imgs");
        fs::create_dir_all(&dir).unwrap();

        let raw = format!(
            r#"
tray_double_click = "picker"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );
        let cfg = parse_from_str(&raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            cfg.tray_double_click,
            crate::config::TrayDoubleClickAction::Picker
        );

        let defaults = parse_from_str("", &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            defaults.tray_double_click,
            crate::config::TrayDoubleClickAction::Picker
        );

        let raw_next = format!(
            r#"
tray_double_click = "next"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );
        let explicit_next = parse_from_str(&raw_next, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            explicit_next.tray_double_click,
            crate::config::TrayDoubleClickAction::Next
        );

        let bad = format!(
            r#"
tray_double_click = "open-the-moon"
image = {{
  sources = [ {{ type = "directory", path = "{}" }} ]
}}
"#,
            hcl_path(&dir)
        );
        let parsed = parse_from_str_with_warnings(&bad, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(
            parsed.config.tray_double_click,
            crate::config::TrayDoubleClickAction::Picker
        );
        assert!(has_warning(&parsed.warnings, "tray_double_click"));
    }

    /// The site filters the settings page can now write have to survive the
    /// trip from `nvdesk.hcl` into the runtime source, and an unknown key must
    /// still be reported instead of silently widening the search.
    #[test]
    fn parses_wallhaven_site_filters() {
        let tmp = tempdir().unwrap();
        let raw = r#"
image = {
  sources = [ {
    type = "wallhaven"
    query = "aurora"
    categories = "general,anime"
    purity = "sfw,sketchy"
    sorting = "toplist"
    topRange = "1w"
    atleast = "2560x1440"
    ratios = "16x9,32x9"
    formats = "jpeg,webp"
    colors = "0066cc"
    order = "asc"
    maxItems = 30
    nonsense = "oops"
  } ]
}
"#;
        let parsed = parse_from_str_with_warnings(raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let Some(SourceConfig::Wallhaven {
            ratios,
            formats,
            colors,
            order,
            top_range,
            atleast,
            max_items,
            ..
        }) = parsed.config.image.sources.first()
        else {
            panic!("the wallhaven source should parse");
        };
        assert_eq!(ratios.as_deref(), Some("16x9,32x9"));
        assert_eq!(formats.as_deref(), Some("jpeg,webp"));
        assert_eq!(colors.as_deref(), Some("0066cc"));
        assert_eq!(order.as_deref(), Some("asc"));
        assert_eq!(top_range.as_deref(), Some("1w"));
        assert_eq!(atleast.as_deref(), Some("2560x1440"));
        assert_eq!(*max_items, 30);
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.key_path.ends_with("nonsense")),
            "an unknown wallhaven key must be reported, got {:?}",
            parsed.warnings
        );

        // Only the optional filters may be absent; nothing defaults to a
        // restriction the user never asked for.
        let bare = r#"
image = {
  sources = [ { type = "wallhaven" } ]
}
"#;
        let cfg = parse_from_str(bare, &tmp.path().join("nvdesk.hcl")).unwrap();
        let Some(SourceConfig::Wallhaven {
            ratios,
            formats,
            colors,
            order,
            ..
        }) = cfg.image.sources.first()
        else {
            panic!("a bare wallhaven source should parse");
        };
        assert!(ratios.is_none() && formats.is_none() && colors.is_none() && order.is_none());
    }

    /// The bing and pixabay source types the online tabs write must parse,
    /// including their camelCase keys and both maxItems spellings.
    #[test]
    fn parses_bing_and_pixabay_sources() {
        let tmp = tempdir().unwrap();
        let raw = r#"
image = {
  sources = [
    { type = "bing" },
    { type = "bing", max_items = 8 },
    { type = "pixabay", query = "aurora", order = "popular", maxItems = 12, apiKey = "k1" },
    { type = "pixabay", maxItems = 999, nonsense = "oops" },
  ]
}
"#;
        let parsed = parse_from_str_with_warnings(raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        assert_eq!(parsed.config.image.sources.len(), 4);
        assert_eq!(
            parsed.config.image.sources[0],
            SourceConfig::Bing { max_items: 16 }
        );
        assert_eq!(
            parsed.config.image.sources[1],
            SourceConfig::Bing { max_items: 8 }
        );
        assert_eq!(
            parsed.config.image.sources[2],
            SourceConfig::Pixabay {
                query: Some("aurora".to_string()),
                order: Some("popular".to_string()),
                max_items: 12,
                api_key: Some("k1".to_string()),
            }
        );
        assert_eq!(
            parsed.config.image.sources[3],
            SourceConfig::Pixabay {
                query: None,
                order: None,
                max_items: 100,
                api_key: None,
            }
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.key_path.ends_with("nonsense")),
            "an unknown pixabay key must be reported, got {:?}",
            parsed.warnings
        );
    }

    /// The auxiliary feed list is a preview aid for the RSS tab, so a bad entry
    /// must cost the user that one feed only — the rest of the config still
    /// loads, and the drop is reported.
    #[test]
    fn parses_the_auxiliary_rss_feed_block() {
        let tmp = tempdir().unwrap();
        let raw = r#"
rssFeeds = [
  { url = "https://example.com/a.xml", title = "Alpha", maxItems = 12 },
  { url = " https://example.com/b.xml ", title = "  " },
  { url = "ftp://example.com/c.xml" },
  { url = "https://example.com/d.xml", nonsense = 3 },
  { url = "https://example.com/e.xml", maxItems = 100000 },
  42
]
"#;
        let parsed = parse_from_str_with_warnings(raw, &tmp.path().join("nvdesk.hcl")).unwrap();
        let feeds = &parsed.config.rss_feeds;
        assert_eq!(feeds.len(), 4);
        assert_eq!(feeds[0].url, "https://example.com/a.xml");
        assert_eq!(feeds[0].title.as_deref(), Some("Alpha"));
        assert_eq!(feeds[0].max_items, 12);
        // Blank titles fall back to "no title", and the item cap keeps a
        // preview-sized list instead of downloading whatever the feed holds.
        assert_eq!(feeds[1].title, None);
        assert_eq!(feeds[1].max_items, DEFAULT_RSS_FEED_ITEMS);
        assert_eq!(feeds[3].max_items, MAX_RSS_FEED_ITEMS);

        assert!(has_warning(&parsed.warnings, "rssFeeds[2]"));
        assert!(has_warning(&parsed.warnings, "rssFeeds[3].nonsense"));
        assert!(has_warning(&parsed.warnings, "rssFeeds[5]"));

        // Absent block means no feeds, and it must not warn either.
        let bare = parse_from_str("renderer = \"image\"", &tmp.path().join("nvdesk.hcl")).unwrap();
        assert!(bare.rss_feeds.is_empty());
    }

    /// Screens can carry their own weather: `screenEffects[i]` replaces `effect`
    /// for display i+1 (EnumDisplayMonitors order); missing entries fall back to
    /// the global value, and an unknown name is skipped with a warning.
    #[test]
    fn screen_effects_override_the_global_effect_in_order() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nvdesk.hcl");

        let parsed = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { effect = \"clouds\", screenEffects = [\"rain\", \"none\"] }",
            &path,
        )
        .unwrap();
        assert_eq!(parsed.config.video.effect, VideoEffect::Clouds);
        assert_eq!(
            parsed.config.video.screen_effects,
            vec![VideoEffect::Rain, VideoEffect::None]
        );

        let bogus = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { screenEffects = [\"fireworks\"] }",
            &path,
        )
        .unwrap();
        assert!(bogus.config.video.screen_effects.is_empty());
        assert!(has_warning(&bogus.warnings, "video.screenEffects"));

        // Snake_case alias works too.
        let alias = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { screen_effects = [\"snow\"] }",
            &path,
        )
        .unwrap();
        assert_eq!(alias.config.video.screen_effects, vec![VideoEffect::Snow]);
    }

    /// The rotation does not tilt towards video by default — motion comes from
    /// the overlay on every screen. `preferMotion` is an opt-in for people who
    /// want real videos to win over stills in a mixed pool.
    #[test]
    fn motion_is_not_prioritised_by_default() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nvdesk.hcl");

        let default = parse_from_str_with_warnings("renderer = \"video\"", &path).unwrap();
        assert!(!default.config.video.prefer_motion);

        let videos_first = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { preferMotion = true }",
            &path,
        )
        .unwrap();
        assert!(videos_first.config.video.prefer_motion);

        // Snake_case alias works; a wrong type falls back to the default.
        let alias = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { prefer_motion = true }",
            &path,
        )
        .unwrap();
        assert!(alias.config.video.prefer_motion);
        let bogus = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { preferMotion = \"yes\" }",
            &path,
        )
        .unwrap();
        assert!(!bogus.config.video.prefer_motion);
        assert!(has_warning(&bogus.warnings, "video.prefer_motion"));
    }

    /// The still wallpaper keeps the picture static and drifts a procedural
    /// cloud layer over it. The effect is opt-out through the config, and an
    /// unknown name must not silently disable it.
    #[test]
    fn parses_the_video_overlay_effect() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nvdesk.hcl");

        let default = parse_from_str_with_warnings("renderer = \"video\"", &path).unwrap();
        assert_eq!(default.config.video.effect, VideoEffect::Clouds);
        assert_eq!(default.config.video.effect_speed, 1000);

        let clouds = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { effect = \"clouds\", effectSpeed = 1500 }",
            &path,
        )
        .unwrap();
        assert_eq!(clouds.config.video.effect, VideoEffect::Clouds);
        assert_eq!(clouds.config.video.effect_speed, 1500);

        let off = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { effect = \"none\" }",
            &path,
        )
        .unwrap();
        assert_eq!(off.config.video.effect, VideoEffect::None);

        // Snake_case alias works too.
        let alias = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { effect = \"cloud\", effect_speed = 800 }",
            &path,
        )
        .unwrap();
        assert_eq!(alias.config.video.effect, VideoEffect::Clouds);
        assert_eq!(alias.config.video.effect_speed, 800);

        // The full procedural set: every effect is an overlay on the picture,
        // none of them moves the artwork itself.
        for (name, expected) in [
            ("rain", VideoEffect::Rain),
            ("rainfall", VideoEffect::Rain),
            ("snow", VideoEffect::Snow),
            ("dust", VideoEffect::Dust),
            ("bokeh", VideoEffect::Dust),
        ] {
            let parsed = parse_from_str_with_warnings(
                &format!("renderer = \"video\"\nvideo = {{ effect = \"{name}\" }}"),
                &path,
            )
            .unwrap();
            assert_eq!(parsed.config.video.effect, expected, "{name}");
            assert!(parsed.config.video.effect.is_motion());
        }
        assert!(!VideoEffect::None.is_motion());

        // An unknown name keeps the default and reports the mistake.
        let bogus = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { effect = \"fireworks\" }",
            &path,
        )
        .unwrap();
        assert_eq!(bogus.config.video.effect, VideoEffect::Clouds);
        assert!(has_warning(&bogus.warnings, "video.effect"));

        // A zero speed would freeze the drift: fall back to the default.
        let zero = parse_from_str_with_warnings(
            "renderer = \"video\"\nvideo = { effectSpeed = 0 }",
            &path,
        )
        .unwrap();
        assert_eq!(zero.config.video.effect_speed, 1000);
    }

    #[test]
    fn video_effect_names_round_trip() {
        assert_eq!(VideoEffect::from_name("clouds"), Some(VideoEffect::Clouds));
        assert_eq!(VideoEffect::from_name("CLOUDS"), Some(VideoEffect::Clouds));
        assert_eq!(VideoEffect::from_name(" none "), Some(VideoEffect::None));
        assert_eq!(VideoEffect::from_name("fireworks"), None);
        assert_eq!(VideoEffect::Clouds.as_str(), "clouds");
        assert_eq!(VideoEffect::None.as_str(), "none");
    }
}
