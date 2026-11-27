// nvdesk ABI v12 — the single source of truth for the engine's named-pipe protocol.
// Mirrored byte-for-byte by crates/nvdesk-bridge/src/abi.rs (asserted at compile time).
//
// Rules (see docs/adr/0001-architecture.md):
//   * All structs are POD, fixed-size, stdcall-neutral, no std types cross the boundary.
//   * Strings are UTF-16, fixed length, NUL-terminated when shorter than the field.
//   * Lyrics are fed per line (not per frame) — cross-process bandwidth stays < 1 KB/s.
//   * Organizer boxes are streamed as BEGIN → META* → ITEM* → COMMIT chunks
//     (same framing rationale as lyrics: one variable-length list, fixed-size frames).
#pragma once

#include <cstdint>

#define NVDESK_ABI_VERSION 12

typedef enum NvCmdType {
    NV_SET_MEDIA = 1,     // path = media file (utf-16). Empty path = hide/detach content,
                          // UNLESS flags has NV_SET_MEDIA_FLAGS_DEMO (then empty = demo gradient).
                          // a[0] = loop (0/1), a[1] = muted (0/1), a[2] = volume permille (0..1000)
    NV_PAUSE = 2,
    NV_RESUME = 3,
    NV_SET_VOLUME = 4,    // a[0] = permille 0..1000
    NV_WIDGET_UPSERT = 5, // a[0] = widget kind (0 = clock, 1 = lyrics, 2 = text), a[1] = enabled,
                          // a[2] = align, a[3] = reserved; rgba = font scale ppm (1000 = 1.0x)
    NV_LYRIC_FEED = 6,    // path = current lyric line (utf-16), a[0] = fade-in ms
    NV_LYRIC_NEXT = 7,    // path = next lyric line (utf-16, drawn dim under current)
    NV_LYRIC_CLEAR = 8,
    NV_REHOOK = 9,        // force a desktop re-mount
    NV_QUERY_STATS = 10,  // engine answers with one NvStats
    NV_EXIT = 11,
    NV_TEXT_FEED = 12,    // path = text-widget content (utf-16, \n = line break). Empty = clear.
                          // a[0] = widget kind the content belongs to (NV_WIDGET_TEXT by default).
    NV_BOX_BEGIN = 13,    // organizer batch start: a[0] = total box count, a[1] = batch serial
    NV_BOX_META = 14,     // one box header: path = title, monitor = anchor display, a[0..3] =
                          // x,y,w,h (monitor-local physical px), reserved = box index,
                          // rgba = accent ARGB (0 = engine default style)
    NV_BOX_ITEM = 15,     // one file entry: path = full file path, a[0] = box index,
                          // a[1] = item index inside the box
    NV_BOX_COMMIT = 16,   // end of batch: atomically swap the staged boxes into the live set
    NV_BOX_HOVER = 17,    // pointer feedback: a[0] = box index, a[1] = item index,
                          // a[1] < 0 clears the highlight
    NV_GRAPH_FEED = 18,   // proctop history series: a[0] = series (0 = CPU, 1 = memory,
                          // 2 = GPU, 3 = disk I/O, 4 = GPU dedicated memory, auto-scaled),
                          // a[1] = point count, a[2] = severity
                          // (0 normal / 1 warn / 2 critical); a[3] = current absolute
                          // value in series units (series 4: dedicated MB, else 0);
                          // path[] = values 0..1000
                          // (per mille of the chart height), oldest first
    NV_PROCTOP_ROW = 19,  // one taskinformer-style ranking row. a[0] = row index |
                          // (row count << 8), a[1] = category | (flags << 8, bit0 = hot
                          // row), a[2] = CPU permille, a[3] = working-set MB,
                          // rgba = disk KB/s, reserved = score ×10, monitor = thread
                          // count, flags = handle count, path = "name\tpid\timage_path
                          // \tgpu_permille\tgpu_dedicated_kb" (tab separated;
                          // image_path/gpu fields may be absent or empty — gpu_permille
                          // = GPU% ×10, gpu_dedicated_kb = dedicated GPU memory KB,
                          // 0xFFFF = unavailable). A row count of 0 clears the table.
                          // Up to 64 rows.
    NV_PROCTOP_STAT = 20, // header strip numbers, packed as u32 words in path
                          // (low half first): 0 procs, 1 threads, 2 handles,
                          // 3 CPU‰, 4 mem used MB, 5 mem total MB, 6 GPU‰
                          // (0xFFFF = unavailable), 7 disk KB/s, 8 net in KB/s,
                          // 9 net out KB/s, 10 levels (CPU | MEM<<4 | GPU<<8),
                          // 11 storage total MB, 12 storage free MB,
                          // 13 commit used MB, 14 commit limit MB, 15 uptime s
    NV_PROCTOP_CORES = 21, // per-core CPU load: a[0] = first core index,
                           // a[1] = core count, path words = percent (0..100)
    // Per-display media slot: one physical monitor gets its own wallpaper.
    //   monitor = 1-based display index in EnumDisplayMonitors order (the same
    //             numbering the widget anchors use). 0 with an empty path clears
    //             every slot and returns to the whole-desktop single source.
    //   path    = media file (utf-16). Empty = clear just this slot.
    //   flags   = NV_SET_MEDIA_FLAGS_CLOUDS applies per slot; DEMO/OVERLAY are
    //             whole-window modes and ignored here.
    //   a[0] = loop, a[1] = muted, a[2] = volume permille, a[3] = drift speed.
    NV_SET_MEDIA_SLOT = 22,
} NvCmdType;

typedef enum NvWidgetKind {
    NV_WIDGET_CLOCK = 0,
    NV_WIDGET_LYRICS = 1,
    // Generic text widget slots, fed via NV_TEXT_FEED. The engine treats all
    // of them identically (DWrite text on a monitor-anchored layer); only the
    // shell decides what each one shows. Kind order == slot order.
    NV_WIDGET_TEXT = 2,        // slot 0: weather / RSS headlines
    NV_WIDGET_SYSMON = 3,      // slot 1: CPU / RAM monitor
    NV_WIDGET_NOTE = 4,        // slot 2: sticky note
    NV_WIDGET_CALENDAR = 5,    // slot 3: date + weekday / month grid
    NV_WIDGET_NETWORK = 6,     // slot 4: live up/down throughput
    NV_WIDGET_DISK = 7,        // slot 5: per-volume usage
    NV_WIDGET_UPTIME = 8,      // slot 6: system uptime
    NV_WIDGET_COUNTDOWN = 9,   // slot 7: days until a target date
    NV_WIDGET_BATTERY = 10,    // slot 8: battery % + charge/discharge state
    NV_WIDGET_STOCKS = 11,     // slot 9: stock / index quotes
    NV_WIDGET_PROCTOP = 12,    // slot 10: top processes by CPU (resource hotspot digest)
    NV_WIDGET_WEATHER = 13,    // slot 11: weather (was aliased onto slot 0)
} NvWidgetKind;

// Number of generic text slots (NV_WIDGET_TEXT .. NV_WIDGET_WEATHER).
#define NVDESK_TEXT_SLOT_COUNT 12

// Highest generic text-widget kind. Bound checks MUST use this instead of a
// hard-coded kind: a stale upper bound silently drops upserts (the slot never
// gets enabled) — that is exactly how the six local widgets stayed invisible.
#define NV_WIDGET_LAST_GENERIC (NV_WIDGET_TEXT + NVDESK_TEXT_SLOT_COUNT - 1)

typedef enum NvAlign {
    NV_ALIGN_BOTTOM_CENTER = 0,
    NV_ALIGN_TOP_LEFT = 1,
    NV_ALIGN_TOP_CENTER = 2,
    NV_ALIGN_TOP_RIGHT = 3,
    NV_ALIGN_BOTTOM_LEFT = 4,
    NV_ALIGN_BOTTOM_RIGHT = 5,
} NvAlign;

typedef enum NvTopology {
    NV_TOPOLOGY_CLASSIC = 0,  // WorkerW behind SHELLDLL_DefView (Win10 .. Win11 23H2)
    NV_TOPOLOGY_LAYERED = 1,  // raised desktop, layered child under Progman (Win11 24H2+)
    NV_TOPOLOGY_NONE = 2,
} NvTopology;

// Pause reasons bitmask (NvStats::paused)
#define NV_PAUSE_FULLSCREEN 0x01
#define NV_PAUSE_LOCK       0x02
#define NV_PAUSE_MONITOROFF 0x04
#define NV_PAUSE_BATTERY    0x08
#define NV_PAUSE_REMOTE     0x10
#define NV_PAUSE_HIDDEN     0x20  // NV_SET_MEDIA with empty path (another mode owns the desktop)
#define NV_PAUSE_NOMEDIA    0x40
#define NV_PAUSE_MANUAL     0x80  // NV_PAUSE command from the shell

// NV_SET_MEDIA flags
#define NV_SET_MEDIA_FLAGS_DEMO 0x01  // empty path = demo gradient (not detach)
// empty path = overlay: no media surface, but the window stays mounted and
// the widget layers (clock / lyrics / text slots) keep painting on top of
// whatever the shell draws (image mode owns the wallpaper in that case).
#define NV_SET_MEDIA_FLAGS_OVERLAY 0x02
// Still-image wallpaper: draw the procedural cloud layer over the (static)
// picture. a[3] carries the drift speed in permille (1000 = 1.0x).
#define NV_SET_MEDIA_FLAGS_CLOUDS 0x04

// Overlay effect ids. NV_SET_MEDIA_SLOT carries one in `rgba` (a[3] still holds
// the speed); NV_SET_MEDIA keeps using the CLOUDS flag as an alias for
// NV_EFFECT_CLOUDS. Every effect paints ON TOP of the artwork — nothing zooms,
// pans or otherwise moves the picture itself.
#define NV_EFFECT_NONE   0
#define NV_EFFECT_CLOUDS 1   // slow drifting cloud field
#define NV_EFFECT_RAIN   2   // falling streaks
#define NV_EFFECT_SNOW   3   // drifting flakes
#define NV_EFFECT_DUST   4   // soft out-of-focus motes

typedef struct NvCmd {
    uint32_t ver;
    uint32_t type;        // NvCmdType
    uint32_t monitor;     // reserved (0 = all)
    uint32_t flags;
    wchar_t  path[2048];  // large enough for multi-line widget panels
    int32_t  a[4];
    uint32_t rgba;
    uint32_t reserved;
} NvCmd;                  // 4136 bytes

typedef enum NvMediaKind {
    NV_MEDIA_NONE = 0,
    NV_MEDIA_VIDEO = 1,
    NV_MEDIA_IMAGE = 2,
    NV_MEDIA_GIF = 3,
    NV_MEDIA_DEMO = 4,
} NvMediaKind;

typedef struct NvStats {
    uint32_t ver;
    uint32_t hooked;       // 0/1 — window is parented under the desktop host
    uint32_t topology;     // NvTopology
    uint32_t fps;          // presents in the last second
    uint64_t frames;       // total presents
    uint32_t dropped;
    uint32_t paused;       // NV_PAUSE_* bitmask
    uint32_t priv_mb;      // private bytes / 1MB
    uint32_t cpu_permille; // cpu % * 10 over the last second
    uint32_t media_kind;   // NvMediaKind of the whole-desktop slot (NV_SET_MEDIA)
    wchar_t  decoder[64];  // "mf" / "wic" / "demo"
    uint32_t slots_active; // per-display slots currently holding a wallpaper
                           // (lives in what used to be the tail padding, so the
                           // struct size is unchanged)
} NvStats;                 // 176 bytes (8-byte aligned via the u64)
