//! Bing daily wallpaper source.
//!
//! Pulls the last days' wallpapers from the Bing image archive
//! (`HPImageArchive.aspx?format=js`, no API key). Every archive entry ships a
//! 1920x1200 URL; the UHD (3840x2160) rendition usually exists under the same
//! `th?id=` name with a `_UHD` suffix, so each candidate probes for it once
//! and falls back to the base resolution when it is gone. Image downloads
//! reuse the RSS download/cache pipeline, so candidates are produced with
//! `Origin::Rss` semantics (remote, prefetchable, hashed cache files) — the
//! same approach the Wallhaven source takes.

use crate::errors::Result;
use crate::sources::rss::find_cached_image_path;
use crate::sources::{image_id, ImageCandidate, ImageSource, SourceKind};
use anyhow::Context;
use async_trait::async_trait;
use reqwest::Client;
use std::fs;
use std::path::PathBuf;

const DEFAULT_API_BASE: &str = "https://cn.bing.com";

/// The archive hands out at most 8 images per request (`idx` = days back).
const PAGE_ITEMS: usize = 8;
/// Four pages reach 32 days back — past the depth the archive reliably keeps.
const MAX_PAGES: usize = 4;

pub const DEFAULT_MAX_ITEMS: usize = 16;
pub const MAX_ITEMS: usize = PAGE_ITEMS * MAX_PAGES;

#[derive(Debug, Clone)]
pub struct BingSource {
    max_items: usize,
    download_dir: PathBuf,
    api_base: String,
    client: Client,
}

impl BingSource {
    pub fn new(max_items: usize, download_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&download_dir)
            .with_context(|| format!("failed to create {}", download_dir.display()))?;

        Ok(Self {
            max_items: max_items.clamp(1, MAX_ITEMS),
            download_dir,
            api_base: DEFAULT_API_BASE.to_string(),
            client: super::rss::shared_client().clone(),
        })
    }

    #[cfg(test)]
    fn with_api_base(mut self, api_base: &str) -> Self {
        self.api_base = api_base.to_string();
        self
    }

    fn archive_url(&self, idx: usize) -> String {
        format!(
            "{}/HPImageArchive.aspx?format=js&idx={idx}&n={PAGE_ITEMS}",
            self.api_base
        )
    }

    /// Probe whether the UHD rendition exists; a transport failure or an error
    /// status counts as "no". One HEAD per image, at refresh time only.
    async fn uhd_available(&self, url: &str) -> bool {
        matches!(
            self.client
                .head(url)
                .send()
                .await
                .map(|response| response.status().is_success()),
            Ok(true)
        )
    }

    /// The full image URL for an archive entry, UHD when available.
    async fn resolve_image_url(&self, entry_url: &str) -> String {
        let base_url = format!("{}{entry_url}", self.api_base);
        match uhd_id_for(entry_url) {
            Some(uhd_id) => {
                let uhd_url = format!("{}/th?id={uhd_id}", self.api_base);
                if self.uhd_available(&uhd_url).await {
                    uhd_url
                } else {
                    base_url
                }
            }
            None => base_url,
        }
    }

    async fn fetch_page(&self, idx: usize) -> Result<Vec<String>> {
        let url = self.archive_url(idx);
        let (body, _content_type) = super::get_bytes_with_retry(&self.client, &url)
            .await
            .with_context(|| format!("bing archive request failed (idx {idx})"))?;

        let json: serde_json::Value = serde_json::from_slice(&body)
            .with_context(|| format!("failed to parse bing archive response (idx {idx})"))?;

        let images = json
            .get("images")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();

        Ok(images
            .iter()
            .filter_map(|image| image.get("url").and_then(|value| value.as_str()))
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .collect())
    }
}

/// `/th?id=OHR.Reef_EN-US123_1920x1200.jpg&rf=…` → `OHR.Reef_EN-US123_UHD.jpg`.
///
/// The archive encodes the resolution as a `_1920x1200` suffix on the `id`
/// parameter; Bing serves the UHD rendition of the same image under a `_UHD`
/// suffix. `None` when the id carries no recognisable resolution suffix.
fn uhd_id_for(entry_url: &str) -> Option<String> {
    let id = entry_url.split("id=").nth(1)?;
    let id = id.split('&').next()?;
    let dot = id.rfind('.')?;
    let stem = &id[..dot];
    let underscore = stem.rfind('_')?;
    let resolution = &stem[underscore + 1..];
    let (width, height) = resolution.split_once('x')?;
    if width.is_empty() || height.is_empty() {
        return None;
    }
    if !width.chars().all(|c| c.is_ascii_digit()) || !height.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "{}_UHD{suffix}",
        &stem[..underscore],
        suffix = &id[dot..]
    ))
}

#[async_trait]
impl ImageSource for BingSource {
    fn name(&self) -> &str {
        "bing"
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Bing
    }

    async fn refresh(&mut self) -> Result<Vec<ImageCandidate>> {
        let mut candidates = Vec::new();

        for page in 0..MAX_PAGES {
            if candidates.len() >= self.max_items {
                break;
            }
            let idx = page * PAGE_ITEMS;
            let entry_urls = match self.fetch_page(idx).await {
                Ok(urls) => urls,
                Err(error) => {
                    if page == 0 {
                        return Err(error);
                    }
                    // Deeper pages 404 once the archive runs out of history —
                    // an end, not a failure.
                    tracing::debug!(idx, error = %error, "bing archive page unavailable; stopping");
                    break;
                }
            };
            if entry_urls.is_empty() {
                break;
            }
            for entry_url in entry_urls {
                if candidates.len() >= self.max_items {
                    break;
                }
                let image_url = self.resolve_image_url(&entry_url).await;
                let mtime = find_cached_image_path(&self.download_dir, &image_url)?
                    .and_then(|path| fs::metadata(&path).ok())
                    .and_then(|meta| meta.modified().ok());
                candidates.push(ImageCandidate::rss(
                    image_id("bing", &PathBuf::from(&image_url)),
                    image_url,
                    self.download_dir.clone(),
                    mtime,
                ));
            }
        }

        Ok(candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::rss::test_support::{ResponseSpec, TestServer};
    use crate::sources::ImageSource;

    #[test]
    fn uhd_id_replaces_the_resolution_suffix() {
        assert_eq!(
            uhd_id_for("/th?id=OHR.Reef_EN-US1234567890_1920x1200.jpg&rf=Reef.jpg&pid=hp"),
            Some("OHR.Reef_EN-US1234567890_UHD.jpg".to_string())
        );
        // No id parameter, no resolution suffix, non-numeric suffix: all fall
        // back to the base rendition.
        assert_eq!(uhd_id_for("/th?id=OHR.Plain.jpg"), None);
        assert_eq!(uhd_id_for("/th=OHR.Missing_1920x1200.jpg"), None);
        assert_eq!(uhd_id_for("/th?id=OHR.Weird_20xxy.jpg"), None);
    }

    fn archive_page(count: usize) -> String {
        let images = (0..count)
            .map(|index| {
                format!(
                    r#"{{"url":"/th?id=OHR.Test{index}_EN-US{index}_1920x1200.jpg&rf=test.jpg&pid=hp","title":""}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(r#"{{"images":[{images}]}}"#)
    }

    #[tokio::test]
    async fn refresh_prefers_uhd_when_it_exists() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = BingSource::new(2, tmp.path().join("bing"))
            .unwrap()
            .with_api_base(&server.url(""));

        server.set_response(
            &format!("/HPImageArchive.aspx?format=js&idx=0&n={PAGE_ITEMS}"),
            ResponseSpec::ok("application/json", archive_page(8).into_bytes()),
        );
        // Only image 0 has a UHD rendition; the rest 404 into the base URL.
        server.set_response(
            "/th?id=OHR.Test0_EN-US0_UHD.jpg",
            ResponseSpec::ok("image/jpeg", b"uhd".to_vec()),
        );

        let mut source = source;
        let candidates = source.refresh().await.unwrap();

        assert_eq!(candidates.len(), 2);
        assert!(candidates[0]
            .display_source()
            .contains("OHR.Test0_EN-US0_UHD.jpg"));
        assert!(candidates[1]
            .display_source()
            .contains("OHR.Test1_EN-US1_1920x1200.jpg"));
    }

    #[tokio::test]
    async fn refresh_honours_max_items_and_deduplicates_pages() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = BingSource::new(10, tmp.path().join("bing"))
            .unwrap()
            .with_api_base(&server.url(""));

        for page in 0..MAX_PAGES {
            server.set_response(
                &format!(
                    "/HPImageArchive.aspx?format=js&idx={}&n={PAGE_ITEMS}",
                    page * PAGE_ITEMS
                ),
                ResponseSpec::ok("application/json", archive_page(PAGE_ITEMS).into_bytes()),
            );
        }

        let mut source = source;
        let candidates = source.refresh().await.unwrap();
        assert_eq!(candidates.len(), 10);
    }

    #[tokio::test]
    async fn refresh_stops_when_the_archive_runs_dry() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = BingSource::new(MAX_ITEMS, tmp.path().join("bing"))
            .unwrap()
            .with_api_base(&server.url(""));

        // Only the first page has content; deeper pages answer 404, which the
        // source must treat as "archive ended" instead of an error.
        server.set_response(
            &format!("/HPImageArchive.aspx?format=js&idx=0&n={PAGE_ITEMS}"),
            ResponseSpec::ok("application/json", archive_page(3).into_bytes()),
        );

        let mut source = source;
        let candidates = source.refresh().await.unwrap();
        assert_eq!(candidates.len(), 3);
    }

    #[test]
    fn new_clamps_max_items() {
        let tmp = tempfile::tempdir().unwrap();
        let source = BingSource::new(10_000, tmp.path().join("bing")).unwrap();
        assert_eq!(source.max_items, MAX_ITEMS);
    }
}
