//! Video wallpaper playlist.
//!
//! The engine plays exactly one local file at a time, so the playlist owns
//! the whole lifecycle of a video wallpaper:
//!
//! 1. refresh the configured sources into a candidate pool,
//! 2. download the remote clips into the media cache,
//! 3. hand the engine the path of the clip that should be on screen,
//! 4. advance to the next clip on the configured interval.
//!
//! Everything is driven from a background thread so a slow download never
//! blocks the daemon's main loop.

use nvdesk_core::config::{NvdeskConfig, VideoSourceConfig};
use nvdesk_core::sources::video::{
    build_video_sources, resolve_video_path, VideoCandidate, VideoSource,
};
use nvdesk_core::cache::CacheManager;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};

/// What the playlist wants the engine to play right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistAction {
    /// Nothing to play (no sources configured, or every candidate failed).
    Idle,
    /// Play this local file.
    Play(PathBuf),
}

/// Shared state between the daemon and the playlist thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistState {
    pub sources: Vec<VideoSourceConfig>,
    /// Minutes between automatic advances; 0 disables the timer.
    pub rotate_min: u32,
}

impl PlaylistState {
    pub fn from_config(config: &NvdeskConfig) -> Self {
        Self {
            sources: config.video.sources.clone(),
            rotate_min: config.video.rotate_min,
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

/// The pool of clips the playlist cycles through.
struct Pool {
    candidates: Vec<VideoCandidate>,
    /// Index of the clip currently on screen.
    current: usize,
}

impl Pool {
    fn new() -> Self {
        Self {
            candidates: Vec::new(),
            current: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// The clip that is currently on screen (without advancing).
    fn current_candidate(&self) -> Option<&VideoCandidate> {
        self.candidates.get(self.current)
    }

    /// Advance to the next clip and return it, wrapping around.
    ///
    /// This is what the rotation timer calls: it moves past the clip that is
    /// on screen and hands back the one that should replace it.
    fn advance(&mut self) -> Option<VideoCandidate> {
        if self.candidates.is_empty() {
            return None;
        }
        self.current = (self.current + 1) % self.candidates.len();
        Some(self.candidates[self.current].clone())
    }

    fn replace(&mut self, candidates: Vec<VideoCandidate>) {
        // Keep the current clip if it survived the refresh, so a periodic
        // refresh does not interrupt what is on screen.
        let keep = self.current_candidate().map(|candidate| candidate.id.clone());
        self.candidates = candidates;
        if let Some(keep) = keep {
            if let Some(index) = self.candidates.iter().position(|c| c.id == keep) {
                self.current = index;
            } else {
                self.current = 0;
            }
        } else {
            self.current = 0;
        }
    }
}

async fn run(
    state: Arc<Mutex<PlaylistState>>,
    cache: Arc<CacheManager>,
    cancel: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<PlaylistAction>,
) {
    let mut pool = Pool::new();
    // The clip we last handed to the engine — used to avoid re-sending the
    // same path (which would restart playback from frame zero).
    let mut current_path: Option<PathBuf> = None;
    // Seconds until the next automatic advance.
    let mut rotate_countdown: u32 = 0;
    // Seconds until the next source refresh (remote sources cost an API call).
    let mut refresh_countdown: u32 = 0;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        let config = state.lock().expect("playlist state lock").clone();

        if !config.is_enabled() {
            // The user removed every source: stop playing whatever we had.
            if current_path.is_some() {
                current_path = None;
                let _ = tx.send(PlaylistAction::Idle);
            }
            pool = Pool::new();
            rotate_countdown = 0;
            refresh_countdown = 0;
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }

        // --- refresh the pool --------------------------------------------
        // An empty pool is refilled immediately; a populated one is refreshed
        // on its own cadence so a remote source is not polled every second.
        if pool.is_empty() || countdown_due(&mut refresh_countdown, REFRESH_INTERVAL_SECS) {
            refresh_countdown = REFRESH_INTERVAL_SECS;
            match refresh_pool(&config.sources, &cache).await {
                Ok(candidates) if !candidates.is_empty() => {
                    let first = pool.is_empty();
                    pool.replace(candidates);
                    if first {
                        // Nothing is on screen yet: play the first clip.
                        if let Some(candidate) = pool.current_candidate().cloned() {
                            if let Some(path) = download(candidate).await {
                                current_path = Some(path.clone());
                                let _ = tx.send(PlaylistAction::Play(path));
                            }
                        }
                    }
                }
                Ok(_) => {
                    // The pool ran dry (remote source returned nothing).
                    if pool.is_empty() && current_path.is_none() {
                        let _ = tx.send(PlaylistAction::Idle);
                    }
                }
                Err(error) => {
                    warn!(error = %error, "video playlist refresh failed");
                }
            }
        }

        // --- advance on the rotation timer ------------------------------
        // `rotate_min = 0` disables the timer: the clip stays on screen until
        // the user picks another one by hand.
        if config.rotate_min > 0 {
            if countdown_due(&mut rotate_countdown, config.rotate_min * 60) {
                rotate_countdown = config.rotate_min * 60;
                if let Some(candidate) = pool.advance() {
                    if let Some(path) = download(candidate).await {
                        // Only announce the switch when the path actually
                        // changed: re-sending the same path restarts the
                        // video from frame zero.
                        if current_path.as_deref() != Some(path.as_path()) {
                            current_path = Some(path.clone());
                            let _ = tx.send(PlaylistAction::Play(path));
                        }
                    }
                }
            }
        } else {
            rotate_countdown = 0;
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// How often the source list is refreshed, in seconds.
const REFRESH_INTERVAL_SECS: u32 = 600;

/// Whether a countdown has run out, and restarts it.
///
/// Returns `true` exactly once per interval: on the tick that finds the
/// counter at zero.
fn countdown_due(countdown: &mut u32, interval_secs: u32) -> bool {
    if *countdown == 0 {
        *countdown = interval_secs;
        return true;
    }
    *countdown -= 1;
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

    #[test]
    fn pool_advances_and_wraps_around() {
        let mut pool = Pool::new();
        assert!(pool.advance().is_none());

        pool.replace(vec![
            VideoCandidate::local("a".into(), PathBuf::from("a.mp4"), None, None),
            VideoCandidate::local("b".into(), PathBuf::from("b.mp4"), None, None),
        ]);

        // `advance` moves PAST the clip on screen — the first advance lands
        // on the second entry, the second wraps back to the first.
        assert_eq!(pool.advance().unwrap().id, "b");
        assert_eq!(pool.advance().unwrap().id, "a");
        assert_eq!(pool.advance().unwrap().id, "b", "the pool must wrap around");
    }

    /// A periodic refresh must not interrupt the clip that is on screen.
    #[test]
    fn replacing_the_pool_keeps_the_current_clip() {
        let mut pool = Pool::new();
        pool.replace(vec![
            VideoCandidate::local("a".into(), PathBuf::from("a.mp4"), None, None),
            VideoCandidate::local("b".into(), PathBuf::from("b.mp4"), None, None),
        ]);
        assert_eq!(pool.advance().unwrap().id, "b");

        // The clip on screen ("b") survives the refresh, so the playlist
        // keeps pointing at it instead of jumping to the first entry.
        pool.replace(vec![
            VideoCandidate::local("b".into(), PathBuf::from("b.mp4"), None, None),
            VideoCandidate::local("c".into(), PathBuf::from("c.mp4"), None, None),
        ]);
        assert_eq!(
            pool.current_candidate().unwrap().id,
            "b",
            "the clip on screen survives a refresh"
        );
        assert_eq!(pool.advance().unwrap().id, "c");
    }

    /// When the clip on screen disappears from the pool, the playlist has to
    /// fall back to the first available one instead of pointing at nothing.
    #[test]
    fn replacing_the_pool_falls_back_when_the_current_clip_is_gone() {
        let mut pool = Pool::new();
        pool.replace(vec![
            VideoCandidate::local("a".into(), PathBuf::from("a.mp4"), None, None),
            VideoCandidate::local("b".into(), PathBuf::from("b.mp4"), None, None),
        ]);
        assert_eq!(pool.advance().unwrap().id, "b");

        pool.replace(vec![VideoCandidate::local(
            "c".into(),
            PathBuf::from("c.mp4"),
            None,
            None,
        )]);
        assert_eq!(pool.current_candidate().unwrap().id, "c");
    }

    /// The rotation timer has to fire once per interval, not every tick.
    #[test]
    fn the_countdown_fires_once_per_interval() {
        let mut countdown = 0u32;
        // The first call primes the counter and fires; the next three calls
        // tick it down to zero; the fifth call fires again.
        assert!(countdown_due(&mut countdown, 3), "the first tick primes it");
        assert!(!countdown_due(&mut countdown, 3));
        assert!(!countdown_due(&mut countdown, 3));
        assert!(!countdown_due(&mut countdown, 3));
        assert!(
            countdown_due(&mut countdown, 3),
            "it fires again once the interval elapsed"
        );
    }
}
