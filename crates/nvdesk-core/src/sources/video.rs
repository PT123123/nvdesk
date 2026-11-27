//! Video wallpaper sources.
//!
//! The C++ engine only ever plays a **local file** — it has no download
//! logic and no network stack. Every source here therefore resolves to a
//! path on disk before the path is handed to the engine:
//!
//! * [`DirectoryVideoSource`] lists video files the user already has.
//! * [`PixabayVideoSource`] queries the Pixabay video API and downloads the
//!   clips into the media cache.
//!
//! Downloaded clips are cached by URL hash, exactly like the picture
//! sources do, so a restart does not re-fetch what is already on disk.

use crate::config::VideoSourceConfig;
use crate::errors::Result;
use crate::sources::rss::shared_client;
use anyhow::Context;
use async_trait::async_trait;
use reqwest::Client;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use url::Url;

const DEFAULT_API_BASE: &str = "https://pixabay.com/api/videos";
/// The API rejects a `per_page` outside 3..=200; stay well under the cap.
pub const MAX_PER_PAGE: usize = 100;

/// File extensions the engine can decode. The engine's `mode_for_path()`
/// routes videos through Media Foundation and everything else through WIC,
/// so supported still formats (jpg/png/webp/bmp) are valid playlist entries
/// too: that is how the low-cost "image + procedural effect" wallpaper is
/// fed through the same full-screen DComp renderer (no MF decode thread).
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "gif", "m4v", "jpg", "jpeg", "png", "webp", "bmp",
];

/// The subset that actually moves. Everything else is routed through WIC and
/// shown as a still with the procedural overlay, so a folder of photos can be
/// fed through the same pipeline without pretending to be dynamic.
const MOTION_EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "mov", "avi", "gif", "m4v"];

/// The lower-cased extension of a local path or a remote URL (query stripped).
fn source_extension(source: &str) -> Option<String> {
    let without_query = source.split(['?', '#']).next().unwrap_or(source);
    let last_segment = without_query.rsplit(['/', '\\']).next()?;
    let (_, extension) = last_segment.rsplit_once('.')?;
    Some(extension.to_ascii_lowercase())
}

/// True when `source` (a file path or a URL) names an actual moving picture.
pub fn is_motion_source(source: &str) -> bool {
    source_extension(source)
        .is_some_and(|extension| MOTION_EXTENSIONS.contains(&extension.as_str()))
}

/// Where one playable video lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoLocation {
    /// A file already on disk.
    Local(PathBuf),
    /// A remote clip that still has to be downloaded into `download_dir`.
    Remote { url: String, download_dir: PathBuf },
}

impl VideoLocation {
    /// The file this candidate refers to, if it is already on disk.
    pub fn cached_path(&self) -> Option<PathBuf> {
        match self {
            VideoLocation::Local(path) => path.is_file().then(|| path.clone()),
            VideoLocation::Remote { url, download_dir } => {
                find_cached_video_path(download_dir, url).ok().flatten()
            }
        }
    }

    pub fn display_source(&self) -> String {
        match self {
            VideoLocation::Local(path) => path.display().to_string(),
            VideoLocation::Remote { url, .. } => url.clone(),
        }
    }
}

/// One playable video wallpaper.
#[derive(Debug, Clone)]
pub struct VideoCandidate {
    pub id: String,
    pub location: VideoLocation,
    /// Human-readable title, when the source knows one.
    pub title: Option<String>,
    mtime: Option<SystemTime>,
}

impl VideoCandidate {
    pub fn local(
        id: String,
        path: PathBuf,
        title: Option<String>,
        mtime: Option<SystemTime>,
    ) -> Self {
        Self {
            id,
            location: VideoLocation::Local(path),
            title,
            mtime,
        }
    }

    pub fn remote(id: String, url: String, download_dir: PathBuf, title: Option<String>) -> Self {
        Self {
            id,
            location: VideoLocation::Remote { url, download_dir },
            title,
            mtime: None,
        }
    }

    /// True when this candidate plays as a moving picture (a video file), false
    /// for the stills that ride the same pipeline with a procedural overlay.
    pub fn is_motion(&self) -> bool {
        is_motion_source(&self.location.display_source())
    }

    pub fn mtime(&self) -> Option<SystemTime> {
        self.mtime
    }

    /// Whether the clip is already on disk.
    pub fn is_cached(&self) -> bool {
        self.location.cached_path().is_some()
    }
}

#[async_trait]
pub trait VideoSource: Send {
    fn name(&self) -> &str;
    async fn refresh(&mut self) -> Result<Vec<VideoCandidate>>;
}

/// Local directory of video files.
///
/// The directory is scanned on every refresh so files added later show up
/// without a restart — the same contract the picture directory source has.
pub struct DirectoryVideoSource {
    path: PathBuf,
    recursive: bool,
}

impl DirectoryVideoSource {
    pub fn new(path: PathBuf, recursive: bool) -> Self {
        Self { path, recursive }
    }

    fn scan(&self) -> Result<Vec<PathBuf>> {
        if !self.path.is_dir() {
            return Ok(Vec::new());
        }

        let mut files = Vec::new();
        let walker = walkdir::WalkDir::new(&self.path)
            .max_depth(if self.recursive { usize::MAX } else { 1 })
            .follow_links(false);
        for entry in walker.into_iter().filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if is_supported_video(path) {
                files.push(path.to_path_buf());
            }
        }
        files.sort();
        Ok(files)
    }
}

#[async_trait]
impl VideoSource for DirectoryVideoSource {
    fn name(&self) -> &str {
        "directory"
    }

    async fn refresh(&mut self) -> Result<Vec<VideoCandidate>> {
        let files = self.scan()?;
        Ok(files
            .into_iter()
            .map(|path| {
                let title = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(str::to_string);
                let mtime = fs::metadata(&path)
                    .ok()
                    .and_then(|meta| meta.modified().ok());
                VideoCandidate::local(video_id("directory", &path), path, title, mtime)
            })
            .collect())
    }
}

/// The Pixabay video API (`/api/videos/`).
///
/// A free API key is required. The `purity` setting maps onto the API's
/// `safesearch` flag: `sfw` keeps it on, `nsfw` turns it off — the same
/// vocabulary Wallhaven's picture source uses, so one switch covers every
/// remote source in the app.
pub struct PixabayVideoSource {
    query: Option<String>,
    order: String,
    video_type: String,
    category: Option<String>,
    purity: String,
    min_width: u32,
    max_items: usize,
    api_key: Option<String>,
    download_dir: PathBuf,
    api_base: String,
    client: Client,
}

impl PixabayVideoSource {
    pub fn new(source: &VideoSourceConfig, download_dir: PathBuf) -> Result<Self> {
        let (query, order, video_type, category, purity, min_width, max_items, api_key) =
            match source {
                VideoSourceConfig::Pixabay {
                    query,
                    order,
                    video_type,
                    category,
                    purity,
                    min_width,
                    max_items,
                    api_key,
                } => (
                    query.clone(),
                    order.clone(),
                    video_type.clone(),
                    category.clone(),
                    purity.clone(),
                    *min_width,
                    *max_items,
                    api_key.clone(),
                ),
                _ => anyhow::bail!("not a pixabay video source"),
            };

        fs::create_dir_all(&download_dir)
            .with_context(|| format!("failed to create {}", download_dir.display()))?;

        Ok(Self {
            query: query
                .map(|query| query.trim().to_string())
                .filter(|query| !query.is_empty()),
            order,
            video_type,
            category,
            purity,
            min_width,
            max_items: max_items.clamp(1, MAX_PER_PAGE),
            api_key,
            download_dir,
            api_base: DEFAULT_API_BASE.to_string(),
            client: shared_client().clone(),
        })
    }

    #[cfg(test)]
    fn with_api_base(mut self, api_base: &str) -> Self {
        self.api_base = api_base.to_string();
        self
    }

    fn search_url(&self) -> Result<Url> {
        let Some(api_key) = self
            .api_key
            .as_ref()
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
        else {
            anyhow::bail!("Pixabay API Key 未配置，请在设置里填写后重试");
        };

        let mut url = Url::parse(&self.api_base)
            .with_context(|| format!("invalid pixabay video api base {}", self.api_base))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("key", api_key);
            if let Some(q) = &self.query {
                query.append_pair("q", q);
            }
            query.append_pair("order", &self.order);
            query.append_pair("video_type", &self.video_type);
            if let Some(category) = &self.category {
                query.append_pair("category", category);
            }
            // SafeSearch is the API's age filter: on = all ages only.
            query.append_pair(
                "safesearch",
                if self.purity == "nsfw" {
                    "false"
                } else {
                    "true"
                },
            );
            if self.min_width > 0 {
                query.append_pair("min_width", &self.min_width.to_string());
            }
            query.append_pair("per_page", &self.max_items.to_string());
            query.append_pair("page", "1");
        }
        Ok(url)
    }

    async fn fetch_hits(&self) -> Result<Vec<serde_json::Value>> {
        let url = self.search_url()?;
        let (body, _content_type) = super::get_bytes_with_retry(&self.client, url.as_str())
            .await
            .context("pixabay video request failed")?;

        let json: serde_json::Value =
            serde_json::from_slice(&body).context("failed to parse pixabay video response")?;

        if json.get("error").and_then(|value| value.as_bool()) == Some(true) {
            let message = json
                .get("message")
                .and_then(|value| value.as_str())
                .unwrap_or("pixabay rejected the request");
            anyhow::bail!("pixabay: {message}");
        }

        Ok(json
            .get("hits")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default())
    }
}

/// Pick the best downloadable rendition of one hit.
///
/// The API offers `large` / `medium` / `small` / `tiny` renditions. `large`
/// is the wallpaper-grade one; the smaller sizes exist for previews and
/// would look blurry full-screen, so the first present size wins in
/// descending order.
fn best_video_url(hit: &serde_json::Value) -> Option<String> {
    let videos = hit.get("videos")?;
    for size in ["large", "medium", "small", "tiny"] {
        if let Some(url) = videos
            .get(size)
            .and_then(|entry| entry.get("url"))
            .and_then(|value| value.as_str())
        {
            let url = url.trim();
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn hit_title(hit: &serde_json::Value) -> Option<String> {
    hit.get("tags")
        .and_then(|value| value.as_str())
        .map(|tags| tags.trim().to_string())
        .filter(|tags| !tags.is_empty())
}

#[async_trait]
impl VideoSource for PixabayVideoSource {
    fn name(&self) -> &str {
        "pixabay"
    }

    async fn refresh(&mut self) -> Result<Vec<VideoCandidate>> {
        let hits = self.fetch_hits().await?;
        let mut candidates = Vec::new();

        for hit in hits {
            let Some(url) = best_video_url(&hit) else {
                continue;
            };
            let title = hit_title(&hit);
            candidates.push(VideoCandidate::remote(
                video_id("pixabay", &PathBuf::from(&url)),
                url,
                self.download_dir.clone(),
                title,
            ));
            if candidates.len() >= self.max_items {
                break;
            }
        }
        Ok(candidates)
    }
}

/// Build the configured video sources.
pub fn build_video_sources(
    sources: &[VideoSourceConfig],
    cache: &crate::cache::CacheManager,
) -> Result<Vec<Box<dyn VideoSource>>> {
    let mut built: Vec<Box<dyn VideoSource>> = Vec::new();
    for source in sources {
        match source {
            VideoSourceConfig::Directory { path, recursive } => {
                built.push(Box::new(DirectoryVideoSource::new(
                    path.clone(),
                    *recursive,
                )));
            }
            VideoSourceConfig::Pixabay { .. } => {
                let dir = cache
                    .ensure_remote_source_dir("pixabay-videos")
                    .with_context(|| "failed to initialize Pixabay video cache")?;
                built.push(Box::new(PixabayVideoSource::new(source, dir)?));
            }
        }
    }
    Ok(built)
}

/// Download a remote clip into the cache and return its local path.
///
/// The file name is the hash of the URL, so the same clip is never stored
/// twice and a restart finds it again without a network round trip.
pub async fn resolve_video_path(candidate: &VideoCandidate) -> Result<Option<PathBuf>> {
    let VideoLocation::Remote { url, download_dir } = &candidate.location else {
        return Ok(candidate.location.cached_path());
    };

    if let Some(path) = find_cached_video_path(download_dir, url)? {
        return Ok(Some(path));
    }

    tokio::fs::create_dir_all(download_dir)
        .await
        .with_context(|| format!("failed to create {}", download_dir.display()))?;

    let hash = hash_video_url(url);
    let ext = extension_from_url(url).unwrap_or_else(|| "mp4".to_string());
    let output = download_dir.join(format!("{hash}.{ext}"));

    let response = shared_client()
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download video {url}"))?;
    let response = response
        .error_for_status()
        .with_context(|| format!("video download returned non-success for {url}"))?;
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("failed to read video bytes from {url}"))?;

    if bytes.is_empty() {
        return Ok(None);
    }

    // Write to a temporary name first: a half-written file in the cache
    // would be picked up as a valid wallpaper on the next scan.
    let temp = download_dir.join(format!("{hash}.{ext}.part"));
    tokio::fs::write(&temp, &bytes)
        .await
        .with_context(|| format!("failed to write {}", temp.display()))?;
    match tokio::fs::rename(&temp, &output).await {
        Ok(()) => Ok(Some(output)),
        Err(error) => {
            let _ = tokio::fs::remove_file(&temp).await;
            // Another writer may have won the race and produced the file.
            if let Some(existing) = find_cached_video_path(download_dir, url)? {
                Ok(Some(existing))
            } else {
                Err(error).with_context(|| format!("failed to move {}", output.display()))
            }
        }
    }
}

/// Find a downloaded clip by URL hash.
pub fn find_cached_video_path(download_dir: &Path, url: &str) -> Result<Option<PathBuf>> {
    let hash = hash_video_url(url);
    if !download_dir.exists() {
        return Ok(None);
    }

    let mut matches = Vec::new();
    for entry in fs::read_dir(download_dir)
        .with_context(|| format!("failed to read {}", download_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if stem == hash {
            matches.push(path);
        }
    }

    matches.sort();
    Ok(matches.into_iter().next())
}

pub fn hash_video_url(url: &str) -> String {
    blake3::hash(url.as_bytes()).to_hex().to_string()
}

fn video_id(prefix: &str, path: &Path) -> String {
    let raw = format!("{prefix}:{}", path.to_string_lossy());
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}

pub fn is_supported_video(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let ext = ext.to_ascii_lowercase();
            VIDEO_EXTENSIONS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

fn extension_from_url(url: &str) -> Option<String> {
    Url::parse(url).ok().and_then(|parsed| {
        Path::new(parsed.path())
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .filter(|ext| VIDEO_EXTENSIONS.contains(&ext.as_str()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::rss::test_support::{ResponseSpec, TestServer};
    use std::fs;
    use tempfile::tempdir;

    fn pixabay_config() -> VideoSourceConfig {
        VideoSourceConfig::Pixabay {
            query: Some("nature".to_string()),
            order: "popular".to_string(),
            video_type: "all".to_string(),
            category: None,
            purity: "sfw".to_string(),
            min_width: 0,
            max_items: 5,
            api_key: Some("key-1".to_string()),
        }
    }

    fn temp_source(config: VideoSourceConfig, dir: &Path) -> PixabayVideoSource {
        PixabayVideoSource::new(&config, dir.to_path_buf()).unwrap()
    }

    /// SafeSearch must be ON by default: an accidental adult wallpaper on a
    /// shared screen is a real problem, so the safe default has to survive a
    /// missing or misspelled `purity` value.
    #[test]
    fn safesearch_is_on_unless_nsfw_is_explicitly_requested() {
        let tmp = tempdir().unwrap();
        let source = temp_source(pixabay_config(), tmp.path());
        let params: std::collections::HashMap<String, String> = source
            .search_url()
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(params.get("safesearch").map(String::as_str), Some("true"));

        let mut nsfw = pixabay_config();
        if let VideoSourceConfig::Pixabay { purity, .. } = &mut nsfw {
            *purity = "nsfw".to_string();
        }
        let source = temp_source(nsfw, tmp.path());
        let params: std::collections::HashMap<String, String> = source
            .search_url()
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(params.get("safesearch").map(String::as_str), Some("false"));
    }

    #[test]
    fn missing_api_key_fails_with_a_clear_message() {
        let tmp = tempdir().unwrap();
        let mut config = pixabay_config();
        if let VideoSourceConfig::Pixabay { api_key, .. } = &mut config {
            *api_key = None;
        }
        let source = temp_source(config, tmp.path());
        let error = source.search_url().unwrap_err().to_string();
        assert!(error.contains("API Key"), "error was {error}");
    }

    #[test]
    fn search_url_carries_the_filters() {
        let tmp = tempdir().unwrap();
        let mut config = pixabay_config();
        if let VideoSourceConfig::Pixabay {
            category,
            min_width,
            video_type,
            ..
        } = &mut config
        {
            *category = Some("nature".to_string());
            *min_width = 1920;
            *video_type = "animation".to_string();
        }
        let source = temp_source(config, tmp.path());
        let params: std::collections::HashMap<String, String> = source
            .search_url()
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(params.get("key").map(String::as_str), Some("key-1"));
        assert_eq!(params.get("q").map(String::as_str), Some("nature"));
        assert_eq!(params.get("order").map(String::as_str), Some("popular"));
        assert_eq!(
            params.get("video_type").map(String::as_str),
            Some("animation")
        );
        assert_eq!(params.get("category").map(String::as_str), Some("nature"));
        assert_eq!(params.get("min_width").map(String::as_str), Some("1920"));
        assert_eq!(params.get("per_page").map(String::as_str), Some("5"));
    }

    /// The engine needs a real file, so the biggest available rendition has
    /// to win — a 320px preview stretched over a 1440p desktop is unusable.
    #[test]
    fn picks_the_largest_available_rendition() {
        let hit = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap();
        assert_eq!(
            best_video_url(&hit(
                r#"{"videos":{"medium":{"url":"https://x/m.mp4"},"large":{"url":"https://x/l.mp4"}}}"#
            ))
            .as_deref(),
            Some("https://x/l.mp4")
        );
        assert_eq!(
            best_video_url(&hit(r#"{"videos":{"tiny":{"url":"https://x/t.mp4"}}}"#)).as_deref(),
            Some("https://x/t.mp4")
        );
        assert_eq!(best_video_url(&hit(r#"{"videos":{}}"#)), None);
        assert_eq!(best_video_url(&hit(r#"{}"#)), None);
    }

    #[tokio::test]
    async fn refresh_fetches_candidates_from_the_api() {
        let server = TestServer::start();
        let tmp = tempdir().unwrap();
        let source = temp_source(pixabay_config(), tmp.path()).with_api_base(&server.url("/"));

        let search_path = {
            let url = source.search_url().unwrap();
            let mut full = url.path().to_string();
            if let Some(query) = url.query() {
                full.push('?');
                full.push_str(query);
            }
            full
        };
        server.set_response(
            &search_path,
            ResponseSpec::ok(
                "application/json",
                br#"{"total":2,"hits":[{"tags":"sea","videos":{"large":{"url":"https://cdn/a.mp4"}}},{"tags":"sky","videos":{"medium":{"url":"https://cdn/b.mp4"}}}]}"#
                    .to_vec(),
            ),
        );

        let mut source = source;
        let candidates = source.refresh().await.unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].title.as_deref(), Some("sea"));
        assert!(
            !candidates[0].is_cached(),
            "the API must not be downloaded eagerly"
        );
    }

    /// A local directory is the "wallpapers I already have" case: it lists
    /// every engine-decodable media file (videos AND still images — the engine
    /// routes stills through WIC and adds the procedural Ken Burns effect) and
    /// ignores everything else.
    #[tokio::test]
    async fn directory_source_lists_video_and_image_files() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("media");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.mp4"), b"video").unwrap();
        fs::write(dir.join("photo.jpg"), b"image").unwrap();
        fs::write(dir.join("pic.PNG"), b"image").unwrap();
        fs::write(dir.join("b.txt"), b"nope").unwrap();

        let mut source = DirectoryVideoSource::new(dir.clone(), false);
        let candidates = source.refresh().await.unwrap();
        assert_eq!(candidates.len(), 3);
        let names: Vec<String> = candidates
            .iter()
            .map(|c| c.location.display_source())
            .collect();
        assert!(names.iter().any(|n| n.ends_with("a.mp4")));
        assert!(names.iter().any(|n| n.ends_with("photo.jpg")));
        assert!(names.iter().any(|n| n.ends_with("pic.PNG"))); // case-insensitive
    }

    /// A downloaded clip has to be found again by URL hash after a restart,
    /// without touching the network again.
    #[tokio::test]
    async fn cached_video_is_found_by_url_hash() {
        let tmp = tempdir().unwrap();
        let url = "https://cdn.example/clip.mp4";
        let hash = hash_video_url(url);
        fs::write(tmp.path().join(format!("{hash}.mp4")), b"video").unwrap();

        let found = find_cached_video_path(tmp.path(), url).unwrap();
        assert!(found.is_some(), "the cached clip must be found");
    }
}
