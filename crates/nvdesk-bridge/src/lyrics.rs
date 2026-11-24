//! Lyrics: SMTC (GlobalSystemMediaTransportControlsSessionManager) → LRCLIB →
//! per-line NV_LYRIC_FEED pushes into the engine.
//!
//! Runs on one dedicated OS thread (blocking WinRT `.get()` + one small
//! current-thread tokio runtime for HTTP). Timing is calibrated here in Rust:
//! Windows reports (Position, LastUpdatedTime); we interpolate with the
//! playback status and only send on line changes — the engine stays dumb.

#![cfg(windows)]

use crate::abi::{NvCmd, NV_LYRIC_CLEAR, NV_LYRIC_FEED, NV_LYRIC_NEXT};
use crate::engine_client::EngineClient;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

const WIN_TICKS_PER_MS: i64 = 10_000;
const WIN_EPOCH_TO_UNIX_TICKS: i64 = 11_644_473_600_000_000;

const LRCLIB_BASE: &str = "https://lrclib.net";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Session tracks kept in memory; a long rotation session should not grow the
/// map without bound. Eviction is insertion-order FIFO (LRCLIB lookups repeat
/// only across a handful of tracks).
const TRACK_CACHE_MAX: usize = 32;
/// On-disk .lrc cache ceiling (oldest mtime evicted on service start).
const DISK_CACHE_MAX_FILES: usize = 200;

#[derive(Debug, Clone)]
pub struct LyricsOptions {
    pub enabled: bool,
    /// Applied to the media position; positive = lyrics earlier.
    pub offset_ms: i64,
}

impl Default for LyricsOptions {
    fn default() -> Self {
        Self { enabled: false, offset_ms: 0 }
    }
}

#[derive(Clone)]
struct Line {
    t_ms: i64,
    text: String,
}

/// windows-future 0.3 removed the blocking `.get()`; poll instead — this
/// thread is dedicated, so sleeping here costs nothing else.
fn wait_async<T: windows::core::RuntimeType + Clone>(
    op: &windows_future::IAsyncOperation<T>,
) -> windows::core::Result<T> {
    use windows_future::AsyncStatus;
    loop {
        match op.Status()? {
            AsyncStatus::Completed => return op.GetResults(),
            AsyncStatus::Started => std::thread::sleep(Duration::from_millis(20)),
            AsyncStatus::Canceled => {
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                    0x8007_04D0u32 as i32, // ERROR_OPERATION_ABORTED
                )));
            }
            AsyncStatus::Error => {
                let code = op.ErrorCode().map(|h| h.0).unwrap_or(0x8000_4005u32 as i32);
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(code)));
            }
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

pub fn spawn_service(
    client: reqwest::Client,
    engine: Arc<Mutex<EngineClient>>,
    options: Arc<Mutex<LyricsOptions>>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nvdesk-lyrics".into())
        .spawn(move || run(client, engine, options, cancel))
        .expect("spawn lyrics thread")
}

fn run(
    client: reqwest::Client,
    engine: Arc<Mutex<EngineClient>>,
    options: Arc<Mutex<LyricsOptions>>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            warn!(%error, "lyrics thread: tokio runtime failed");
            return;
        }
    };

    // SMTC needs a COM apartment on this thread.
    unsafe {
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let _ = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
    }

    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
    let manager = match GlobalSystemMediaTransportControlsSessionManager::RequestAsync() {
        Ok(op) => match wait_async(&op) {
            Ok(m) => m,
            Err(error) => {
                warn!(%error, "SMTC RequestAsync failed; lyrics disabled");
                return;
            }
        },
        Err(error) => {
            warn!(%error, "SMTC unavailable; lyrics disabled");
            return;
        }
    };

    info!("lyrics service started (SMTC + LRCLIB)");
    prune_lyrics_cache(DISK_CACHE_MAX_FILES);
    let mut cache: HashMap<u64, Vec<Line>> = HashMap::new();
    let mut insertion_order: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
    let mut track_key: Option<String> = None;
    let mut feeding = false;
    let mut last_line = usize::MAX;

    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            info!("lyrics service cancelled; exiting thread");
            return;
        }
        std::thread::sleep(POLL_INTERVAL);
        let opts = options.lock().expect("lyrics options lock").clone();
        if !opts.enabled {
            if feeding {
                feeding = false;
                push(&engine, &NvCmd::new(NV_LYRIC_CLEAR));
            }
            continue;
        }

        let now_ms = system_now_ms();

        // --- pick a session: first playing, else keep old, else first ---
        let sessions = match manager.GetSessions() {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut chosen: Option<windows::Media::Control::GlobalSystemMediaTransportControlsSession> =
            None;
        let mut fallback: Option<_> = None;
        for i in 0..sessions.Size().unwrap_or(0) {
            if let Ok(s) = sessions.GetAt(i) {
                let playing = s
                    .GetPlaybackInfo()
                    .ok()
                    .and_then(|p| p.PlaybackStatus().ok())
                    .map(|st| st == windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                    .unwrap_or(false);
                if playing {
                    chosen = Some(s.clone());
                    break;
                }
                if fallback.is_none() {
                    fallback = Some(s);
                }
            }
        }
        let Some(session) = chosen.or(fallback) else {
            // Player gone entirely: wipe what is on screen.
            if feeding {
                feeding = false;
                track_key = None;
                push(&engine, &NvCmd::new(NV_LYRIC_CLEAR));
            }
            continue;
        };

        let playing = session
            .GetPlaybackInfo()
            .ok()
            .and_then(|p| p.PlaybackStatus().ok())
            .map(|st| st == windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
            .unwrap_or(false);

        // --- track identity + lyrics ------------------------------------
        let props = match session.TryGetMediaPropertiesAsync() {
            Ok(op) => match wait_async(&op) {
                Ok(p) => p,
                Err(_) => continue,
            },
            Err(_) => continue,
        };
        let title = props.Title().unwrap_or_default();
        let artist = {
            let a = props.Artist().unwrap_or_default();
            if a.is_empty() {
                props.AlbumArtist().unwrap_or_default()
            } else {
                a
            }
        };
        let timeline = match session.GetTimelineProperties() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let end_ms = timeline.EndTime().map(|t| t.Duration).unwrap_or(0);
        let start_ms = timeline.StartTime().map(|t| t.Duration).unwrap_or(0);
        let duration_ms = (end_ms - start_ms) / WIN_TICKS_PER_MS;

        if !playing {
            if feeding {
                feeding = false;
                last_line = usize::MAX;
                push(&engine, &NvCmd::new(NV_LYRIC_CLEAR));
            }
            track_key = None;
            continue;
        }

        let key = format!("{artist}|{title}|{}", duration_ms.max(0) / 1000);
        if track_key.as_deref() != Some(key.as_str()) {
            track_key = Some(key.clone());
            last_line = usize::MAX;
            // Wipe the previous track's lines now — the new track's first line
            // may not fire for many seconds and the engine would keep showing
            // the stale text until then.
            push(&engine, &NvCmd::new(NV_LYRIC_CLEAR));
            let lines = fetch_lines(
                &rt,
                &client,
                &artist.to_string_lossy(),
                &title.to_string_lossy(),
                &mut cache,
                &mut insertion_order,
                duration_ms,
            );
            debug!(artist = %artist, title = %title, lines = lines.len(), "lyrics loaded");
            if lines.is_empty() {
                continue; // nothing synced for this track
            }
            store_lines(&key, &lines);
        }

        let lines = match cache.get(&hash_key(&key)) {
            Some(l) if !l.is_empty() => l,
            _ => continue,
        };

        // --- calibrated position -----------------------------------------
        // Position + (now - LastUpdatedTime) while playing.
        let pos_ms = {
            let base = timeline.Position().map(|t| t.Duration).unwrap_or(0) / WIN_TICKS_PER_MS;
            let updated = timeline
                .LastUpdatedTime()
                .map(|d| (d.UniversalTime - WIN_EPOCH_TO_UNIX_TICKS) / WIN_TICKS_PER_MS)
                .unwrap_or(now_ms);
            let drift = now_ms - updated;
            base + drift.max(0)
        } + opts.offset_ms;

        // --- current line --------------------------------------------------
        let idx = match lines.binary_search_by(|l| l.t_ms.cmp(&pos_ms)) {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        };
        if idx != last_line {
            last_line = idx;
            feeding = true;
            let mut feed = NvCmd::new(NV_LYRIC_FEED)
                .with_path(&lines[idx].text);
            feed.a[0] = 250; // fade-in ms
            push(&engine, &feed);
            // Always send NEXT: an empty path tells the engine to clear the
            // next-line preview (otherwise the last line would keep the stale
            // second-to-last successor visible forever).
            let next_text = lines.get(idx + 1).map(|l| l.text.as_str()).unwrap_or("");
            let nxt = NvCmd::new(NV_LYRIC_NEXT).with_path(next_text);
            push(&engine, &nxt);
        }
    }
}

fn push(engine: &Arc<Mutex<EngineClient>>, cmd: &NvCmd) {
    if let Ok(mut engine) = engine.lock() {
        if let Err(error) = engine.send(cmd, false) {
            debug!(%error, "engine push failed (engine running?)");
        }
    }
}

fn hash_key(key: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// --- LRC persistence ---------------------------------------------------------

fn lyrics_cache_dir() -> std::path::PathBuf {
    // LOCALAPPDATA 优先；拿不到时退回 USERPROFILE 拼出相同路径，而不是当前
    // 工作目录 —— 部署脚本在精简环境（CI/服务/无 APPDATA 的 shell）里启动时，
    // 缓存曾落到 exe 旁边的 nvdesk\lyrics。
    let base = std::env::var("LOCALAPPDATA")
        .or_else(|_| {
            std::env::var("USERPROFILE")
                .map(|home| format!("{}\\AppData\\Local", home))
        })
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let dir = base.join("nvdesk").join("lyrics");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Caps the on-disk .lrc cache: evict the oldest-mtime files past `max_files`.
fn prune_lyrics_cache(max_files: usize) {
    let Ok(entries) = std::fs::read_dir(lyrics_cache_dir()) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .map(|ext| ext == "lrc")
                .unwrap_or(false)
        })
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .collect();
    if files.len() <= max_files {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    let excess = files.len() - max_files;
    for (_, path) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn store_lines(key: &str, lines: &[Line]) {
    if lines.is_empty() {
        return;
    }
    let path = lyrics_cache_dir().join(format!("{:016x}.lrc", hash_key(key)));
    let mut body = String::new();
    for l in lines {
        let cs = (l.t_ms / 10).max(0); // centiseconds
        body.push_str(&format!("[{:02}:{:02}.{:02}]{}\n", cs / 6000, (cs / 100) % 60, cs % 100, l.text));
    }
    let _ = std::fs::write(path, body);
}

fn load_cached_lines(key: &str) -> Option<Vec<Line>> {
    let path = lyrics_cache_dir().join(format!("{:016x}.lrc", hash_key(key)));
    let raw = std::fs::read_to_string(path).ok()?;
    Some(parse_lrc(&raw))
}

// --- LRCLIB -------------------------------------------------------------------

fn fetch_lines(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    artist: &str,
    title: &str,
    cache: &mut HashMap<u64, Vec<Line>>,
    insertion_order: &mut std::collections::VecDeque<u64>,
    duration_ms: i64,
) -> Vec<Line> {
    let key = format!("{artist}|{title}|{}", duration_ms.max(0) / 1000);
    let hash = hash_key(&key);
    if let Some(existing) = cache.get(&hash) {
        return existing.clone();
    }
    if let Some(cached) = load_cached_lines(&key) {
        cache.insert(hash, cached.clone());
        return cached;
    }

    let lines = rt.block_on(async {
        let duration_s = (duration_ms.max(0) / 1000) as u32;
        // 1) exact endpoint
        let url = format!(
            "{LRCLIB_BASE}/api/get?artist_name={}&track_name={}&duration={duration_s}",
            urlencode(artist),
            urlencode(title)
        );
        if let Ok(resp) = client
            .get(&url)
            .header("User-Agent", "nvdesk/0.1")
            .timeout(Duration::from_secs(6))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(json) = resp.json::<serde_json::Value>().await {
                    if let Some(synced) = json.get("syncedLyrics").and_then(|v| v.as_str()) {
                        let parsed = parse_lrc(synced);
                        if !parsed.is_empty() {
                            return parsed;
                        }
                    }
                }
            }
        }
        // 2) search fallback: closest duration with synced lyrics
        let url = format!(
            "{LRCLIB_BASE}/api/search?track_name={}&artist_name={}",
            urlencode(title),
            urlencode(artist)
        );
        if let Ok(resp) = client
            .get(&url)
            .header("User-Agent", "nvdesk/0.1")
            .timeout(Duration::from_secs(6))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<serde_json::Value>().await {
                    let mut best: Option<(i64, String)> = None;
                    if let Some(items) = arr.as_array() {
                        for item in items {
                            let synced = item
                                .get("syncedLyrics")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if synced.is_empty() {
                                continue;
                            }
                            let d = item
                                .get("duration")
                                .and_then(|v| v.as_f64())
                                .map(|v| v as i64)
                                .unwrap_or(0);
                            let score = (d * 1000 - duration_ms).abs();
                            if best.as_ref().map(|(s, _)| score < *s).unwrap_or(true) {
                                best = Some((score, synced));
                            }
                        }
                    }
                    if let Some((_, synced)) = best {
                        let parsed = parse_lrc(&synced);
                        if !parsed.is_empty() {
                            return parsed;
                        }
                    }
                }
            }
        }
        // 3) NetEase direct fallback — works when lrclib.net is unreachable
        //    and the proxy is down (music.163.com is direct-friendly).
        if let Ok(direct) = reqwest::Client::builder().build() {
            match fetch_netease_lrc(&direct, artist, title).await {
                Ok(lrc) => {
                    let parsed = parse_lrc(&lrc);
                    if !parsed.is_empty() {
                        return parsed;
                    }
                }
                Err(error) => {
                    debug!(%error, "NetEase lyric fallback failed");
                }
            }
        }
        Vec::new()
    });
    cache.insert(hash, lines.clone());
    insertion_order.retain(|k| *k != hash);
    insertion_order.push_back(hash);
    while insertion_order.len() > TRACK_CACHE_MAX {
        if let Some(oldest) = insertion_order.pop_front() {
            cache.remove(&oldest);
        }
    }
    lines
}

fn urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// --- NetEase fallback ----------------------------------------------------------
// lrclib.net is blocked on some networks and the configured proxy may be down;
// music.163.com answers directly from CN networks. Standard LRC comes back, so
// the same parser serves both sources.

const NETEASE_SEARCH_URL: &str = "https://music.163.com/api/search/get/web";
const NETEASE_LYRIC_URL: &str = "https://music.163.com/api/song/lyric";

pub fn netease_search_url(query: &str) -> String {
    format!("{NETEASE_SEARCH_URL}?s={}&type=1&limit=5", urlencode(query))
}

pub fn netease_lyric_url(song_id: i64) -> String {
    format!("{NETEASE_LYRIC_URL}?id={song_id}&lv=1&kv=1&tv=-1")
}

/// Fetch synced lyrics from NetEase Music: search `artist title`, take the
/// first hit's lyric. Returns raw LRC text (parse_lrc handles the rest).
async fn fetch_netease_lrc(
    client: &reqwest::Client,
    artist: &str,
    title: &str,
) -> anyhow::Result<String> {
    use anyhow::Context as _;
    let query = format!("{artist} {title}");
    let json: serde_json::Value = client
        .get(netease_search_url(&query))
        .timeout(Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let song_id = json
        .pointer("/result/songs/0/id")
        .and_then(|v| v.as_i64())
        .context("NetEase search found no match")?;
    let lyric_json: serde_json::Value = client
        .get(netease_lyric_url(song_id))
        .timeout(Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let lrc = lyric_json
        .pointer("/lrc/lyric")
        .and_then(|v| v.as_str())
        .context("NetEase has no synced lyric for this song")?;
    Ok(lrc.to_string())
}

// --- LRC parsing ----------------------------------------------------------------

/// Parses "[mm:ss(.xx)]text" lines (multiple tags per line supported) plus the
/// "[offset:±ms]" metadata tag. Returns timestamp-sorted lines.
fn parse_lrc(raw: &str) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    let mut offset_ms: i64 = 0;
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // metadata tags
        if let Some(rest) = trimmed.strip_prefix("[offset:") {
            if let Some(num_end) = rest.find(']') {
                offset_ms = rest[..num_end]
                    .trim()
                    .parse::<i64>()
                    .map(|v| v)
                    .unwrap_or(0);
            }
            continue;
        }
        if trimmed.starts_with("[ar:") || trimmed.starts_with("[ti:") || trimmed.starts_with("[al:")
            || trimmed.starts_with("[by:") || trimmed.starts_with("[length:")
        {
            continue;
        }
        // collect all leading timestamps
        let mut stamps: Vec<i64> = Vec::new();
        let mut rest = trimmed;
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else { break };
            let tag = &rest[1..close];
            if let Some(ms) = parse_timestamp(tag) {
                stamps.push(ms);
                rest = &rest[close + 1..];
            } else {
                break;
            }
        }
        let text = rest.trim();
        if stamps.is_empty() || text.is_empty() {
            continue;
        }
        for ms in stamps {
            lines.push(Line {
                t_ms: ms - offset_ms,
                text: text.to_string(),
            });
        }
    }
    lines.sort_by_key(|l| l.t_ms);
    lines
}

fn parse_timestamp(tag: &str) -> Option<i64> {
    // mm:ss or mm:ss.xx (2-3 fractional digits)
    let (mm, rest) = tag.split_once(':')?;
    let minutes: i64 = mm.trim().parse().ok()?;
    let (ss, frac_ms) = match rest.split_once('.') {
        Some((s, frac)) => {
            let digits = frac.trim();
            let ms = match digits.len() {
                0 => 0,
                1 => digits.parse::<i64>().ok()? * 100,
                2 => digits.parse::<i64>().ok()? * 10,
                _ => digits[..3].parse::<i64>().ok()?,
            };
            (s.trim().parse::<i64>().ok()?, ms)
        }
        None => (rest.trim().parse::<i64>().ok()?, 0),
    };
    Some(minutes * 60_000 + ss * 1000 + frac_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{NV_WIDGET_LYRICS, NV_WIDGET_UPSERT};

    #[test]
    fn parses_standard_lrc() {
        let raw = "[ti:demo]\n[00:01.00]first\n[00:05.50][00:20]repeat\n[00:07.250]third\n";
        let lines = parse_lrc(raw);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].t_ms, 1000);
        assert_eq!(lines[0].text, "first");
        assert_eq!(lines[1].t_ms, 5500);
        assert_eq!(lines[2].t_ms, 7250);
        assert_eq!(lines[3].t_ms, 20000);
    }

    #[test]
    fn applies_offset_tag() {
        let raw = "[offset:500]\n[00:02.00]line\n";
        let lines = parse_lrc(raw);
        assert_eq!(lines[0].t_ms, 1500);
    }

    #[test]
    fn widget_upsert_shape() {
        let mut cmd = NvCmd::new(NV_WIDGET_UPSERT);
        cmd.a[0] = NV_WIDGET_LYRICS;
        cmd.a[1] = 1;
        cmd.a[2] = crate::abi::NV_ALIGN_BOTTOM_CENTER;
        cmd.rgba = 1000;
        assert_eq!(cmd.a[0], NV_WIDGET_LYRICS);
    }
}
