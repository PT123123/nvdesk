//! Video wallpaper playlist, one queue per display.
//!
//! The engine can play a different local file on every monitor (`NV_SET_MEDIA_
//! SLOT`), so the playlist owns one cursor and one rotation clock per display:
//!
//! 1. refresh the configured sources into a shared candidate pool,
//! 2. download the remote clips into the media cache,
//! 3. hand one display the clip at the head of its own queue,
//! 4. advance that display to the next clip on the configured interval.
//!
//! Everything is driven from a background thread so a slow download never
//! blocks the daemon's main loop.

use nvdesk_core::cache::CacheManager;
use nvdesk_core::config::{NvdeskConfig, VideoSourceConfig};
use nvdesk_core::sources::video::{build_video_sources, resolve_video_path, VideoCandidate};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::warn;

/// What the playlist wants the engine to play right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistAction {
    /// Nothing to play anywhere (no sources, or every candidate failed): the
    /// daemon clears the display slots.
    Idle,
    /// This display (by stable id) should play this local file.
    Play { monitor_key: String, path: PathBuf },
}

/// Shared state between the daemon and the playlist thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistState {
    pub sources: Vec<VideoSourceConfig>,
    /// Minutes between automatic advances; 0 disables the timer.
    pub rotate_min: u32,
    /// Stable display ids that should show a video.
    ///
    /// The daemon keeps this in sync with the display topology and updates it
    /// on a settings reload.
    pub monitors: Vec<String>,
    /// Give real videos priority over stills when the pool holds both.
    ///
    /// Off by default: motion comes from the overlay on every screen, so the
    /// rotation plays what is next. Opt-in for a mixed folder whose photos
    /// should stay hidden while clips exist.
    pub prefer_motion: bool,
}

impl PlaylistState {
    pub fn from_config(config: &NvdeskConfig) -> Self {
        Self {
            sources: config.video.sources.clone(),
            rotate_min: config.video.rotate_min,
            monitors: Vec::new(),
            prefer_motion: config.video.prefer_motion,
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.sources.is_empty()
    }
}

/// The playlist runtime.
///
/// The daemon owns one shared state; the playlist thread reads it and the
/// main loop writes to it when the configuration is reloaded.
pub type PlaylistShared = Arc<Mutex<PlaylistState>>;

pub fn new_state(config: &NvdeskConfig) -> PlaylistShared {
    Arc::new(Mutex::new(PlaylistState::from_config(config)))
}

/// Spawn the playlist thread.
///
/// The thread owns the candidate pool and reports the file that should be
/// on screen over `tx`. It runs until `cancel` is set.
pub fn spawn(
    state: Arc<Mutex<PlaylistState>>,
    cache: Arc<CacheManager>,
    cancel: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<PlaylistAction>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nvdesk-video-playlist".into())
        .spawn(move || {
            // The playlist runs on its own single-threaded runtime: the
            // source refresh and the clip downloads are async, but the
            // thread itself is a plain blocking loop.
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    warn!(error = %error, "failed to build the video playlist runtime");
                    return;
                }
            };
            runtime.block_on(run(state, cache, cancel, tx));
        })
        .expect("spawn video playlist thread")
}

/// The shared pool of clips every display draws from.
struct Pool {
    candidates: Vec<VideoCandidate>,
    /// How many of them are real videos; recomputed on every refresh so the
    /// preference check stays O(1) per tick.
    motion: usize,
}

impl Pool {
    fn new() -> Self {
        Self {
            candidates: Vec::new(),
            motion: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    fn len(&self) -> usize {
        self.candidates.len()
    }

    fn get(&self, index: usize) -> Option<VideoCandidate> {
        self.candidates.get(index).cloned()
    }

    fn replace(&mut self, candidates: Vec<VideoCandidate>) {
        self.motion = candidates
            .iter()
            .filter(|candidate| candidate.is_motion())
            .count();
        self.candidates = candidates;
    }

    /// The clip a fresh display starts on: its cursor when that fits, otherwise
    /// the nearest following clip that does.
    fn start_at(&self, cursor: usize, prefer_motion: bool) -> Option<usize> {
        self.pick_from(cursor, prefer_motion, 0)
    }

    /// The clip to advance to, never staying on the cursor unless it is the only
    /// thing left that fits.
    fn advance_to(&self, cursor: usize, prefer_motion: bool) -> Option<usize> {
        self.pick_from(cursor, prefer_motion, 1)
    }

    /// Search forward from `cursor + offset` (wrapping) for a clip to play.
    ///
    /// With the preference on and at least one video present, stills are skipped
    /// — a mixed folder keeps its photos but does not show them. A pool with no
    /// video stays fully usable, so a photo-only source never freezes.
    fn pick_from(&self, cursor: usize, prefer_motion: bool, offset: usize) -> Option<usize> {
        let len = self.len();
        if len == 0 {
            return None;
        }
        let start = cursor.min(len - 1);
        if !prefer_motion || self.motion == 0 {
            return Some((start + offset) % len);
        }
        for step in offset..=len {
            let candidate = (start + step) % len;
            if self.get(candidate).is_some_and(|clip| clip.is_motion()) {
                return Some(candidate);
            }
        }
        Some(start)
    }
}

/// One display's place in the shared pool.
struct DisplayQueue {
    key: String,
    /// Index into the pool; each display walks it independently.
    cursor: usize,
    /// Seconds until this display advances; 0 means "not armed yet".
    countdown: u32,
    current_path: Option<PathBuf>,
}

impl DisplayQueue {
    fn new(key: String, start_cursor: usize) -> Self {
        Self {
            key,
            cursor: start_cursor,
            countdown: 0,
            current_path: None,
        }
    }

    /// The clip this display starts on.
    fn start(&mut self, pool: &Pool, prefer_motion: bool) -> Option<VideoCandidate> {
        let next = pool.start_at(self.cursor, prefer_motion)?;
        self.cursor = next;
        pool.get(next)
    }

    /// Move the cursor to the next clip that fits the policy and return it.
    fn advance(&mut self, pool: &Pool, prefer_motion: bool) -> Option<VideoCandidate> {
        let next = pool.advance_to(self.cursor, prefer_motion)?;
        self.cursor = next;
        pool.get(next)
    }
}

async fn run(
    state: Arc<Mutex<PlaylistState>>,
    cache: Arc<CacheManager>,
    cancel: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<PlaylistAction>,
) {
    let mut pool = Pool::new();
    let mut displays: Vec<DisplayQueue> = Vec::new();
    // Seconds until the next source refresh (remote sources cost an API call).
    let mut refresh_countdown: u32 = 0;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        let config = state.lock().expect("playlist state lock").clone();

        if !config.is_enabled() {
            // The user removed every source: stop playing whatever we had.
            if displays.iter().any(|queue| queue.current_path.is_some()) {
                displays.clear();
                let _ = tx.send(PlaylistAction::Idle);
            }
            pool = Pool::new();
            refresh_countdown = 0;
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }

        // Keep one queue per attached display. A new screen starts at a
        // different offset so two monitors do not open on the same frame.
        sync_displays(&config.monitors, &mut displays);

        // --- refresh the pool --------------------------------------------
        // An empty pool is refilled immediately; a populated one is refreshed
        // on its own cadence so a remote source is not polled every second.
        if pool.is_empty() || countdown_due(&mut refresh_countdown, REFRESH_INTERVAL_SECS) {
            refresh_countdown = REFRESH_INTERVAL_SECS;
            match refresh_pool(&config.sources, &cache).await {
                Ok(candidates) if !candidates.is_empty() => {
                    let motion = candidates
                        .iter()
                        .filter(|candidate| candidate.is_motion())
                        .count();
                    pool.replace(candidates);
                    tracing::debug!(
                        candidates = pool.len(),
                        motion,
                        prefer_motion = config.prefer_motion,
                        "video playlist refreshed"
                    );
                }
                Ok(_) => {
                    // The pool ran dry (remote source returned nothing).
                    if pool.is_empty() && displays.iter().all(|q| q.current_path.is_none()) {
                        let _ = tx.send(PlaylistAction::Idle);
                    }
                }
                Err(error) => {
                    warn!(error = %error, "video playlist refresh failed");
                }
            }
        }
        for queue in displays.iter_mut() {
            queue.cursor = queue.cursor.min(pool.len().saturating_sub(1));
        }

        // --- fill every display, then rotate each on its own clock -------
        for queue in displays.iter_mut() {
            let Some(candidate) =
                step_display(queue, &pool, config.rotate_min, config.prefer_motion)
            else {
                continue;
            };
            let Some(path) = download(candidate).await else {
                continue;
            };
            // Only announce a real change: re-sending the same path would
            // restart playback from frame zero.
            if queue.current_path.as_deref() == Some(path.as_path()) {
                continue;
            }
            queue.current_path = Some(path.clone());
            let _ = tx.send(PlaylistAction::Play {
                monitor_key: queue.key.clone(),
                path,
            });
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One tick of one display's queue: fill a screen that has nothing yet, or
/// advance it when its own interval elapsed. Returns the clip to announce.
///
/// A fresh screen arms the timer as it starts, so the first advance waits a
/// full interval instead of firing on the next second. `rotate_min = 0` freezes
/// the display on whatever it already shows.
fn step_display(
    queue: &mut DisplayQueue,
    pool: &Pool,
    rotate_min: u32,
    prefer_motion: bool,
) -> Option<VideoCandidate> {
    if pool.is_empty() {
        return None;
    }
    if queue.current_path.is_none() {
        queue.countdown = rotate_min.saturating_mul(60);
        return queue.start(pool, prefer_motion);
    }
    if rotate_min == 0 {
        queue.countdown = 0;
        return None;
    }
    if !countdown_due(&mut queue.countdown, rotate_min * 60) {
        return None;
    }
    queue.countdown = rotate_min * 60;
    queue.advance(pool, prefer_motion)
}

/// Match the per-display queues to the attached displays.
///
/// A display that just appeared starts at its position in the list, so two
/// monitors never open on the same frame; a display that went away takes its
/// queue with it. Existing queues keep their cursor — a hot-plug of an unrelated
/// screen must not restart what is playing.
fn sync_displays(monitors: &[String], displays: &mut Vec<DisplayQueue>) {
    for (index, key) in monitors.iter().enumerate() {
        if !displays.iter().any(|queue| &queue.key == key) {
            displays.push(DisplayQueue::new(key.clone(), index));
        }
    }
    displays.retain(|queue| monitors.iter().any(|key| key == &queue.key));
}

/// How often the source list is refreshed, in seconds.
const REFRESH_INTERVAL_SECS: u32 = 600;

/// Whether a countdown has run out, and restarts it.
///
/// A counter at zero is primed and fires immediately (that is how "run this
/// once now, then every interval"); after that it fires every `interval_secs`
/// calls, so a 1-minute interval really means 60 seconds and not 61.
fn countdown_due(countdown: &mut u32, interval_secs: u32) -> bool {
    if interval_secs == 0 || *countdown == 0 {
        *countdown = interval_secs;
        return *countdown > 0;
    }
    *countdown -= 1;
    if *countdown == 0 {
        *countdown = interval_secs;
        return true;
    }
    false
}

/// Ask every source for its candidates.
async fn refresh_pool(
    sources: &[VideoSourceConfig],
    cache: &CacheManager,
) -> anyhow::Result<Vec<VideoCandidate>> {
    let mut built = build_video_sources(sources, cache)?;
    let mut candidates = Vec::new();
    for source in built.iter_mut() {
        match source.refresh().await {
            Ok(mut found) => candidates.append(&mut found),
            Err(error) => {
                warn!(error = %error, source = source.name(), "video source refresh failed");
            }
        }
    }
    Ok(candidates)
}

/// Download a candidate if needed and return its local path.
async fn download(candidate: VideoCandidate) -> Option<PathBuf> {
    match resolve_video_path(&candidate).await {
        Ok(path) => path,
        Err(error) => {
            warn!(error = %error, "failed to prepare video wallpaper");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str) -> VideoCandidate {
        VideoCandidate::local(id.into(), PathBuf::from(format!("{id}.mp4")), None, None)
    }

    fn pool_of(ids: &[&str]) -> Pool {
        let mut pool = Pool::new();
        pool.replace(ids.iter().map(|id| candidate(id)).collect());
        pool
    }

    #[test]
    fn each_display_walks_the_pool_independently() {
        let pool = pool_of(&["a", "b", "c"]);
        let mut left = DisplayQueue::new("screen-1".into(), 0);
        let mut right = DisplayQueue::new("screen-2".into(), 1);

        // Two screens start on different clips…
        assert_eq!(pool.get(left.cursor).unwrap().id, "a");
        assert_eq!(pool.get(right.cursor).unwrap().id, "b");

        // …and advancing one does not move the other.
        assert_eq!(left.advance(&pool, false).unwrap().id, "b");
        assert_eq!(left.cursor, 1);
        assert_eq!(right.cursor, 1, "the other display keeps its cursor");
        assert_eq!(pool.get(right.cursor).unwrap().id, "b");

        // Advancing far enough wraps around for both.
        assert_eq!(right.advance(&pool, false).unwrap().id, "c");
        assert_eq!(right.advance(&pool, false).unwrap().id, "a");
        assert_eq!(right.advance(&pool, false).unwrap().id, "b");
    }

    #[test]
    fn an_empty_pool_yields_nothing() {
        let pool = Pool::new();
        let mut queue = DisplayQueue::new("screen-1".into(), 0);
        assert!(pool.get(queue.cursor).is_none());
        assert!(queue.advance(&pool, false).is_none());
    }

    fn candidate_with_ext(id: &str, extension: &str) -> VideoCandidate {
        VideoCandidate::local(
            id.into(),
            PathBuf::from(format!("{id}.{extension}")),
            None,
            None,
        )
    }

    /// With the preference on, a mixed pool only ever plays its videos; with it
    /// off (the default) rotation walks the pool as-is.
    #[test]
    fn a_mixed_pool_can_give_videos_priority() {
        let mut pool = Pool::new();
        pool.replace(vec![
            candidate_with_ext("clip-a", "mp4"),
            candidate_with_ext("photo-a", "jpg"),
            candidate_with_ext("clip-b", "webm"),
            candidate_with_ext("photo-b", "png"),
        ]);
        assert_eq!(pool.motion, 2);

        // Cursor sitting on a still: the next moving clip wins…
        let mut queue = DisplayQueue::new("screen-1".into(), 1);
        assert_eq!(
            queue.advance(&pool, true).unwrap().id,
            "clip-b",
            "stills are skipped while a video exists"
        );
        assert_eq!(
            queue.advance(&pool, true).unwrap().id,
            "clip-a",
            "and it keeps wrapping through the videos"
        );

        // …but without the preference every entry is played in order.
        let mut plain = DisplayQueue::new("screen-2".into(), 0);
        assert_eq!(plain.advance(&pool, false).unwrap().id, "photo-a");
        assert_eq!(plain.advance(&pool, false).unwrap().id, "clip-b");
    }

    /// A photo-only pool must stay fully usable: skipping everything would
    /// freeze the desktop.
    #[test]
    fn a_still_only_pool_ignores_the_preference() {
        let mut pool = Pool::new();
        pool.replace(vec![
            candidate_with_ext("photo-a", "jpg"),
            candidate_with_ext("photo-b", "png"),
        ]);
        assert_eq!(pool.motion, 0);

        let mut queue = DisplayQueue::new("screen-1".into(), 0);
        assert_eq!(queue.start(&pool, true).unwrap().id, "photo-a");
        assert_eq!(queue.advance(&pool, true).unwrap().id, "photo-b");
    }

    /// A fresh screen starts on its own clip and arms its clock; the first
    /// advance then waits a full interval, not one tick.
    #[test]
    fn a_fresh_display_fills_up_and_waits_a_full_interval() {
        let pool = pool_of(&["a", "b", "c"]);
        let mut queue = DisplayQueue::new("screen-1".into(), 0);

        let first = step_display(&mut queue, &pool, 1, false).expect("fresh screen fills");
        assert_eq!(first.id, "a");
        assert_eq!(queue.countdown, 60, "the timer is armed, not left at zero");
        // The caller announces the fill by remembering the path on screen.
        queue.current_path = Some(PathBuf::from("a.mp4"));

        // 59 more ticks do nothing…
        for _ in 0..59 {
            assert!(step_display(&mut queue, &pool, 1, false).is_none());
        }
        // …and the 60th advances to this display's next clip.
        assert_eq!(step_display(&mut queue, &pool, 1, false).unwrap().id, "b");
    }

    /// `rotate_min = 0` means "stay on what is playing until the user acts".
    #[test]
    fn a_zero_interval_freezes_the_display() {
        let pool = pool_of(&["a", "b"]);
        let mut queue = DisplayQueue::new("screen-1".into(), 0);
        assert_eq!(step_display(&mut queue, &pool, 0, false).unwrap().id, "a");
        assert_eq!(queue.countdown, 0);
        queue.current_path = Some(PathBuf::from("a.mp4"));
        assert!(
            step_display(&mut queue, &pool, 0, false).is_none(),
            "no rotation while the timer is disabled"
        );
    }

    /// An empty pool never announces anything, and a display keeps its cursor
    /// for when the sources come back.
    #[test]
    fn an_empty_pool_announces_nothing() {
        let pool = Pool::new();
        let mut queue = DisplayQueue::new("screen-1".into(), 1);
        assert!(step_display(&mut queue, &pool, 5, false).is_none());
    }

    /// The queue list follows the display topology: new screens join at their
    /// own offset, gone screens leave, and an unrelated hot-plug does not
    /// restart what is already playing.
    #[test]
    fn the_queue_list_follows_the_display_topology() {
        let mut displays = vec![DisplayQueue::new("screen-1".into(), 0)];
        displays[0].cursor = 2;
        displays[0].current_path = Some(PathBuf::from("a.mp4"));

        // A second screen joins; the first one keeps its cursor.
        sync_displays(&["screen-1".into(), "screen-2".into()], &mut displays);
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[0].cursor, 2, "an existing queue is untouched");
        assert_eq!(
            displays[1].cursor, 1,
            "the new screen starts at its own position"
        );
        assert!(displays[1].current_path.is_none());

        // Removing a screen drops only its queue…
        sync_displays(&["screen-2".into()], &mut displays);
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].key, "screen-2");

        // …and a fresh topology assigns offsets by position again.
        let mut fresh = Vec::new();
        sync_displays(&["a".into(), "b".into(), "c".into()], &mut fresh);
        let cursors: Vec<usize> = fresh.iter().map(|queue| queue.cursor).collect();
        assert_eq!(cursors, vec![0, 1, 2]);
    }

    /// A refresh that shrinks the pool must not leave a cursor out of range.
    #[test]
    fn a_shrunk_pool_clamps_the_cursor() {
        let mut pool = pool_of(&["a", "b", "c"]);
        let mut queue = DisplayQueue::new("screen-1".into(), 2);
        assert_eq!(pool.get(queue.cursor).unwrap().id, "c");

        pool.replace(vec![candidate("only")]);
        queue.cursor = queue.cursor.min(pool.len().saturating_sub(1));
        assert_eq!(pool.get(queue.cursor).unwrap().id, "only");
    }

    /// The rotation timer fires on its first call (prime) and then exactly
    /// every `interval` ticks — not one tick later.
    #[test]
    fn the_countdown_fires_once_per_interval() {
        let mut countdown = 0u32;
        assert!(countdown_due(&mut countdown, 3), "the first tick primes it");
        assert!(!countdown_due(&mut countdown, 3));
        assert!(!countdown_due(&mut countdown, 3));
        assert!(
            countdown_due(&mut countdown, 3),
            "a 3-second interval fires on the third following tick"
        );

        // A disabled timer never fires.
        let mut disabled = 0u32;
        assert!(!countdown_due(&mut disabled, 0));
        assert_eq!(disabled, 0);
    }
}
