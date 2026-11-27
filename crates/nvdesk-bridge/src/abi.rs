//! Byte-exact mirror of engine/src/nvdesk_abi.h — keep the two files in sync
//! (CI should diff them; the const asserts below catch drift at compile time).

pub const NVDESK_ABI_VERSION: u32 = 12;

pub const NV_SET_MEDIA: u32 = 1;
pub const NV_PAUSE: u32 = 2;
pub const NV_RESUME: u32 = 3;
pub const NV_SET_VOLUME: u32 = 4;
pub const NV_WIDGET_UPSERT: u32 = 5;
pub const NV_LYRIC_FEED: u32 = 6;
pub const NV_LYRIC_NEXT: u32 = 7;
pub const NV_LYRIC_CLEAR: u32 = 8;
pub const NV_REHOOK: u32 = 9;
pub const NV_QUERY_STATS: u32 = 10;
pub const NV_EXIT: u32 = 11;
pub const NV_TEXT_FEED: u32 = 12;
pub const NV_BOX_BEGIN: u32 = 13;
pub const NV_BOX_META: u32 = 14;
pub const NV_BOX_ITEM: u32 = 15;
pub const NV_BOX_COMMIT: u32 = 16;
pub const NV_BOX_HOVER: u32 = 17;
/// Proctop history series. `a[0]` = series (0 = CPU, 1 = memory, 2 = GPU,
/// 3 = disk I/O, 4 = GPU dedicated memory, auto-scaled), a[1] = point count,
/// a[2] = severity, a[3] = current absolute value (series 4: dedicated MB).
pub const NV_GRAPH_FEED: u32 = 18;
/// One row of the proctop ranking table (engine paints it, Taskinformer style).
/// a[0] = row index | (row count << 8); a[1] = category | (flags << 8);
/// a[2] = CPU permille; a[3] = working set MB; rgba = disk KB/s;
/// reserved = score ×10; monitor = thread count; flags = handle count;
/// path = "name\tpid\timage_path\tgpu_permille\tgpu_dedicated_kb" (tab
/// separated, image_path may be empty; gpu_permille = GPU% ×10 and
/// gpu_dedicated_kb = dedicated GPU memory KB, both 0xFFFF = unavailable,
/// trailing fields may be absent for older daemons).
/// A count of 0 clears the table.
pub const NV_PROCTOP_ROW: u32 = 19;
pub const NV_PROCTOP_ROW_MAX: usize = 64;
/// Proctop header strip (icons + gauges). `path` carries u32 slots, low half
/// first: 0 processes, 1 threads, 2 handles, 3 CPU‰, 4 memory used MB,
/// 5 memory total MB, 6 GPU‰ (0xFFFF = unavailable), 7 disk KB/s,
/// 8 net in KB/s, 9 net out KB/s, 10 levels (CPU | MEM<<4 | GPU<<8),
/// 11 storage total MB, 12 storage free MB, 13 commit used MB,
/// 14 commit limit MB, 15 uptime seconds (11..15 ignored by older engines).
pub const NV_PROCTOP_STAT: u32 = 20;
/// Per-core CPU load: a[0]=start index, a[1]=count, path words = percent.
pub const NV_PROCTOP_CORES: u32 = 21;
/// Per-display media slot: one physical monitor gets its own wallpaper.
/// `monitor` is the 1-based display index in `EnumDisplayMonitors` order (the
/// same numbering the widget anchors use). `monitor == 0` with an empty path
/// clears every slot and returns to the whole-desktop single source.
/// `flags` accepts `NV_SET_MEDIA_FLAGS_CLOUDS` per slot; `a[0]` = loop,
/// `a[1]` = muted, `a[2]` = volume permille, `a[3]` = drift speed.
pub const NV_SET_MEDIA_SLOT: u32 = 22;

pub const NV_WIDGET_CLOCK: i32 = 0;
pub const NV_WIDGET_LYRICS: i32 = 1;
/// Generic text widget slots (fed via NV_TEXT_FEED); kind order == slot order.
pub const NV_WIDGET_TEXT: i32 = 2;
pub const NV_WIDGET_SYSMON: i32 = 3;
pub const NV_WIDGET_NOTE: i32 = 4;
pub const NV_WIDGET_CALENDAR: i32 = 5;
pub const NV_WIDGET_NETWORK: i32 = 6;
pub const NV_WIDGET_DISK: i32 = 7;
pub const NV_WIDGET_UPTIME: i32 = 8;
pub const NV_WIDGET_COUNTDOWN: i32 = 9;
pub const NV_WIDGET_BATTERY: i32 = 10;
pub const NV_WIDGET_STOCKS: i32 = 11;
pub const NV_WIDGET_PROCTOP: i32 = 12;
/// Dedicated weather slot (previously aliased onto NV_WIDGET_TEXT, which left
/// no free slot for an RSS headline feed). Contiguous with the other generic
/// kinds so `kind - NV_WIDGET_TEXT` still maps straight to the engine's slot.
pub const NV_WIDGET_WEATHER: i32 = 13;
/// Number of generic text slots (NV_WIDGET_TEXT .. NV_WIDGET_WEATHER).
pub const NVDESK_TEXT_SLOT_COUNT: usize = 12;
/// Highest generic text-widget kind (see NVDESK_TEXT_SLOT_COUNT).
pub const NV_WIDGET_LAST_GENERIC: i32 = NV_WIDGET_TEXT + NVDESK_TEXT_SLOT_COUNT as i32 - 1;

pub const NV_ALIGN_BOTTOM_CENTER: i32 = 0;
pub const NV_ALIGN_TOP_LEFT: i32 = 1;
pub const NV_ALIGN_TOP_CENTER: i32 = 2;
pub const NV_ALIGN_TOP_RIGHT: i32 = 3;
pub const NV_ALIGN_BOTTOM_LEFT: i32 = 4;
pub const NV_ALIGN_BOTTOM_RIGHT: i32 = 5;

pub const NV_TOPOLOGY_CLASSIC: u32 = 0;
pub const NV_TOPOLOGY_LAYERED: u32 = 1;
pub const NV_TOPOLOGY_NONE: u32 = 2;

pub const NV_PAUSE_FULLSCREEN: u32 = 0x01;
pub const NV_PAUSE_LOCK: u32 = 0x02;
pub const NV_PAUSE_MONITOROFF: u32 = 0x04;
pub const NV_PAUSE_BATTERY: u32 = 0x08;
pub const NV_PAUSE_REMOTE: u32 = 0x10;
pub const NV_PAUSE_HIDDEN: u32 = 0x20;
pub const NV_PAUSE_NOMEDIA: u32 = 0x40;
pub const NV_PAUSE_MANUAL: u32 = 0x80;

pub const NV_MEDIA_NONE: u32 = 0;
pub const NV_MEDIA_VIDEO: u32 = 1;
pub const NV_MEDIA_IMAGE: u32 = 2;
pub const NV_MEDIA_GIF: u32 = 3;
pub const NV_MEDIA_DEMO: u32 = 4;

/// NV_SET_MEDIA flags: empty path = demo gradient instead of detach.
pub const NV_SET_MEDIA_FLAGS_DEMO: u32 = 0x01;

/// NV_SET_MEDIA flags: empty path = overlay (no media, widget layers keep
/// painting on top of the shell's own wallpaper).
pub const NV_SET_MEDIA_FLAGS_OVERLAY: u32 = 0x02;

/// NV_SET_MEDIA flags: draw the procedural cloud layer over the still image.
/// The picture itself stays completely static; only the clouds drift.
/// `a[3]` carries the drift speed in permille (1000 = 1.0x).
pub const NV_SET_MEDIA_FLAGS_CLOUDS: u32 = 0x04;

/// Overlay effect ids, carried in `NvCmd.rgba` by `NV_SET_MEDIA_SLOT`.
/// Every effect paints on top of the artwork; the picture never moves.
pub const NV_EFFECT_NONE: u32 = 0;
pub const NV_EFFECT_CLOUDS: u32 = 1;
pub const NV_EFFECT_RAIN: u32 = 2;
pub const NV_EFFECT_SNOW: u32 = 3;
pub const NV_EFFECT_DUST: u32 = 4;

/// Fixed-size pipe command (4136 bytes). POD only — see nvdesk_abi.h.
/// `path` is large enough for multi-line widget panels (proctop), not just
/// filesystem paths.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvCmd {
    pub ver: u32,
    pub type_: u32,
    pub monitor: u32,
    pub flags: u32,
    pub path: [u16; 2048],
    pub a: [i32; 4],
    pub rgba: u32,
    pub reserved: u32,
}
const _: () = assert!(size_of::<NvCmd>() == 4136);

/// Fixed-size pipe reply (176 bytes: 4+4+4+4 +8 +4*5 +128, padded to align 8).
/// POD only — see nvdesk_abi.h.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvStats {
    pub ver: u32,
    pub hooked: u32,
    pub topology: u32,
    pub fps: u32,
    pub frames: u64,
    pub dropped: u32,
    pub paused: u32,
    pub priv_mb: u32,
    pub cpu_permille: u32,
    pub media_kind: u32,
    pub decoder: [u16; 64],
    /// Per-display slots currently holding a wallpaper. Occupies the tail
    /// padding, so the struct stays 176 bytes.
    pub slots_active: u32,
}
const _: () = assert!(size_of::<NvStats>() == 176);

impl Default for NvStats {
    fn default() -> Self {
        Self {
            ver: NVDESK_ABI_VERSION,
            hooked: 0,
            topology: 0,
            fps: 0,
            frames: 0,
            dropped: 0,
            paused: 0,
            priv_mb: 0,
            cpu_permille: 0,
            media_kind: 0,
            decoder: [0; 64],
            slots_active: 0,
        }
    }
}

impl Default for NvCmd {
    fn default() -> Self {
        Self {
            ver: NVDESK_ABI_VERSION,
            type_: 0,
            monitor: 0,
            flags: 0,
            path: [0; 2048],
            a: [0; 4],
            rgba: 0,
            reserved: 0,
        }
    }
}

impl NvCmd {
    pub fn new(type_: u32) -> Self {
        let mut cmd = Self::default();
        cmd.type_ = type_;
        cmd
    }

    /// Sets `path` from a UTF-16-encodable string, truncating to 2047 units.
    ///
    /// The limit is in UTF-16 code units, so a cut can land between the two
    /// halves of a surrogate pair. Drop a trailing high surrogate instead of
    /// shipping it alone — `String::from_utf16_lossy` on the engine side would
    /// otherwise turn it into a replacement character.
    pub fn with_path<S: AsRef<str>>(mut self, path: S) -> Self {
        let text = path.as_ref();
        const MAX: usize = 2047;
        let mut chars = text.encode_utf16().take(MAX).collect::<Vec<_>>();
        if chars
            .last()
            .is_some_and(|unit| (0xD800..=0xDBFF).contains(unit))
        {
            chars.pop();
        }
        chars.push(0);
        self.path[..chars.len()].copy_from_slice(&chars);
        self
    }

    /// Fills the `a[4]` integer slots (rect coords, indices, …).
    pub fn with_a(mut self, a: [i32; 4]) -> Self {
        self.a = a;
        self
    }

    /// Writes raw `u16` values into `path` (NV_GRAPH_FEED chart heights).
    pub fn with_values(mut self, values: &[u16]) -> Self {
        let n = values.len().min(self.path.len());
        self.path[..n].copy_from_slice(&values[..n]);
        self
    }

    pub fn with_rgba(mut self, rgba: u32) -> Self {
        self.rgba = rgba;
        self
    }

    /// Packs `u32` words into `path` (low half first) for the stat strip.
    pub fn with_words(mut self, words: &[u32]) -> Self {
        for (i, w) in words.iter().take(self.path.len() / 2).enumerate() {
            self.path[2 * i] = (w & 0xffff) as u16;
            self.path[2 * i + 1] = (w >> 16) as u16;
        }
        self
    }

    pub fn with_reserved(mut self, reserved: u32) -> Self {
        self.reserved = reserved;
        self
    }

    pub fn path_str(&self) -> String {
        let len = self
            .path
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.path.len());
        String::from_utf16_lossy(&self.path[..len])
    }

    /// A HUD/decoder label from NvStats as a Rust string.
    pub fn decoder_str(stats: &NvStats) -> String {
        let len = stats
            .decoder
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(stats.decoder.len());
        String::from_utf16_lossy(&stats.decoder[..len])
    }
}

/// Everything the shell needs from one `NV_QUERY_STATS`, as printable strings.
pub fn describe_stats(stats: &NvStats) -> String {
    let topo = match stats.topology {
        NV_TOPOLOGY_LAYERED => "layered",
        NV_TOPOLOGY_CLASSIC => "classic",
        _ => "none",
    };
    let kind = match stats.media_kind {
        NV_MEDIA_VIDEO => "video",
        NV_MEDIA_IMAGE => "image",
        NV_MEDIA_GIF => "gif",
        NV_MEDIA_DEMO => "demo",
        _ => "none",
    };
    let mut pauses = Vec::new();
    for (bit, name) in [
        (NV_PAUSE_FULLSCREEN, "fullscreen"),
        (NV_PAUSE_LOCK, "lock"),
        (NV_PAUSE_MONITOROFF, "monitor-off"),
        (NV_PAUSE_BATTERY, "battery"),
        (NV_PAUSE_REMOTE, "remote"),
        (NV_PAUSE_HIDDEN, "hidden"),
        (NV_PAUSE_NOMEDIA, "no-media"),
        (NV_PAUSE_MANUAL, "manual"),
    ] {
        if stats.paused & bit != 0 {
            pauses.push(name);
        }
    }
    format!(
        "hooked={} topology={} fps={} frames={} dropped={} priv_mb={} cpu={}‰ media={} decoder={} slots_active={} paused=[{}]",
        stats.hooked,
        topo,
        stats.fps,
        stats.frames,
        stats.dropped,
        stats.priv_mb,
        stats.cpu_permille,
        kind,
        NvCmd::decoder_str(stats),
        stats.slots_active,
        pauses.join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_sizes_match_engine() {
        assert_eq!(size_of::<NvCmd>(), 4136);
        assert_eq!(size_of::<NvStats>(), 176);
    }

    #[test]
    fn generic_text_widget_kinds_are_contiguous_slots() {
        // The engine derives the text-slot index as (kind - NV_WIDGET_TEXT),
        // so the kinds must stay contiguous or feeds land in the wrong slot.
        assert_eq!(NV_WIDGET_SYSMON, NV_WIDGET_TEXT + 1);
        assert_eq!(NV_WIDGET_NOTE, NV_WIDGET_TEXT + 2);
        assert_eq!(NV_WIDGET_CALENDAR, NV_WIDGET_TEXT + 3);
        assert_eq!(NV_WIDGET_NETWORK, NV_WIDGET_TEXT + 4);
        assert_eq!(NV_WIDGET_DISK, NV_WIDGET_TEXT + 5);
        assert_eq!(NV_WIDGET_UPTIME, NV_WIDGET_TEXT + 6);
        assert_eq!(NV_WIDGET_COUNTDOWN, NV_WIDGET_TEXT + 7);
        assert_eq!(NV_WIDGET_BATTERY, NV_WIDGET_TEXT + 8);
        assert_eq!(NV_WIDGET_STOCKS, NV_WIDGET_TEXT + 9);
        assert_eq!(NV_WIDGET_PROCTOP, NV_WIDGET_TEXT + 10);
        assert_eq!(NV_WIDGET_WEATHER, NV_WIDGET_TEXT + 11);
        assert_eq!(NV_WIDGET_LAST_GENERIC, NV_WIDGET_WEATHER);
        assert_eq!(
            NV_WIDGET_LAST_GENERIC - NV_WIDGET_TEXT + 1,
            NVDESK_TEXT_SLOT_COUNT as i32
        );
    }

    #[test]
    fn path_roundtrip_and_truncation() {
        let cmd = NvCmd::new(NV_SET_MEDIA).with_path("C:\\视频\\测试.mp4");
        assert_eq!(cmd.path_str(), "C:\\视频\\测试.mp4");

        let long = "x".repeat(3000);
        let cmd = NvCmd::new(NV_SET_MEDIA).with_path(long);
        assert_eq!(cmd.path_str().chars().count(), 2047);
        assert_eq!(cmd.path[2047], 0);
    }

    #[test]
    fn path_truncation_never_leaves_a_lone_surrogate() {
        // 2046 ASCII units + an emoji (a surrogate pair = 2 units) lands the
        // cut exactly between the emoji's high and low surrogate.
        let text = format!("{}😀", "x".repeat(2046));
        let cmd = NvCmd::new(NV_SET_MEDIA).with_path(&text);
        let decoded = cmd.path_str();
        assert_eq!(decoded.chars().count(), 2046);
        assert!(
            !decoded.contains('\u{FFFD}'),
            "lone surrogate decoded: {decoded:?}"
        );
        assert!(decoded.chars().all(|c| c == 'x'));
    }

    /// The per-display slot command is the only addition in v12, and it must not
    /// have moved any existing command code (the daemon and engine would agree
    /// on a different verb otherwise).
    #[test]
    fn the_per_display_slot_command_keeps_its_own_code() {
        assert_eq!(NVDESK_ABI_VERSION, 12);
        assert_eq!(NV_SET_MEDIA_SLOT, 22);
        assert!(NV_SET_MEDIA_SLOT > NV_PROCTOP_CORES);
        // A slot command with no display and no path means "clear every slot".
        let clear = NvCmd::new(NV_SET_MEDIA_SLOT);
        assert_eq!(clear.monitor, 0);
        assert_eq!(clear.path_str(), "");
    }

    #[test]
    fn stats_carry_the_active_slot_count() {
        let mut stats = NvStats::default();
        assert_eq!(stats.slots_active, 0, "no slot is active at boot");
        stats.slots_active = 3;
        let text = describe_stats(&stats);
        assert!(
            text.contains("slots_active=3"),
            "the daemon log must show it: {text}"
        );
    }

    #[test]
    fn describe_stats_formats_pause_list() {
        let mut stats = NvStats::default();
        stats.topology = NV_TOPOLOGY_LAYERED;
        stats.hooked = 1;
        stats.fps = 60;
        stats.paused = NV_PAUSE_FULLSCREEN | NV_PAUSE_LOCK;
        stats.media_kind = NV_MEDIA_VIDEO;
        let text = describe_stats(&stats);
        assert!(text.contains("topology=layered"));
        assert!(text.contains("fps=60"));
        assert!(text.contains("paused=[fullscreen,lock]"));
    }
}
