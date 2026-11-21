//! Pixabay image source.
//!
//! Queries the Pixabay REST API (`https://pixabay.com/api/`, a free API key
//! is required) for photos and produces one candidate per hit. The best
//! rendition the hit carries wins: the original-size `imageURL` first, then
//! the 1920px `fullHDURL`, then the always-present 1280px `largeImageURL`.
//! Image downloads reuse the RSS download/cache pipeline, so candidates are
//! produced with `Origin::Rss` semantics (remote, prefetchable, hashed cache
//! files) — the same approach the Wallhaven source takes.

use crate::config::SourceConfig;
use crate::errors::Result;
use crate::sources::rss::find_cached_image_path;
use crate::sources::{image_id, ImageCandidate, ImageSource, SourceKind};
use anyhow::Context;
use async_trait::async_trait;
use reqwest::Client;
use std::fs;
use std::path::PathBuf;
use url::Url;

const DEFAULT_API_BASE: &str = "https://pixabay.com/api/";

pub const DEFAULT_MAX_ITEMS: usize = 24;
/// The API rejects a `per_page` outside 3..=200; keep a safety margin under
/// the documented ceiling.
pub const MAX_PER_PAGE: usize = 100;

/// The two orderings the API honours, as the config file spells them.
pub const ORDERS: &[&str] = &["latest", "popular"];

#[derive(Debug, Clone)]
pub struct PixabaySource {
    query: Option<String>,
    order: String,
    max_items: usize,
    api_key: String,
    download_dir: PathBuf,
    api_base: String,
    client: Client,
}

impl PixabaySource {
    pub fn new(source: &SourceConfig, download_dir: PathBuf) -> Result<Self> {
        let (query, order, max_items, api_key) = match source {
            SourceConfig::Pixabay {
                query,
                order,
                max_items,
                api_key,
            } => (
                query.clone(),
                order.clone().unwrap_or_else(|| "latest".to_string()),
                *max_items,
                api_key.clone().unwrap_or_default(),
            ),
            _ => anyhow::bail!("not a pixabay source"),
        };

        let order = normalize_order(&order);
        fs::create_dir_all(&download_dir)
            .with_context(|| format!("failed to create {}", download_dir.display()))?;

        Ok(Self {
            query: query
                .map(|query| query.trim().to_string())
                .filter(|query| !query.is_empty()),
            order,
            max_items: max_items.clamp(1, MAX_PER_PAGE),
            api_key: api_key.trim().to_string(),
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

    fn search_url(&self) -> Result<Url> {
        if self.api_key.is_empty() {
            anyhow::bail!("Pixabay API Key 未配置，请在设置里填写后重试");
        }
        let mut url = Url::parse(&self.api_base)
            .with_context(|| format!("invalid pixabay api base {}", self.api_base))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("key", &self.api_key);
            if let Some(q) = &self.query {
                query.append_pair("q", q);
            }
            query.append_pair("image_type", "photo");
            query.append_pair("orientation", "landscape");
            query.append_pair("order", &self.order);
            query.append_pair("per_page", &self.max_items.to_string());
            query.append_pair("page", "1");
        }
        Ok(url)
    }

    async fn fetch_hits(&self) -> Result<Vec<String>> {
        let url = self.search_url()?;
        let (body, _content_type) = super::get_bytes_with_retry(&self.client, url.as_str())
            .await
            .context("pixabay request failed")?;

        let json: serde_json::Value =
            serde_json::from_slice(&body).context("failed to parse pixabay response")?;

        // An authenticated-but-rejected request can come back as HTTP 200 with
        // `{"error": true, "message": "…"}`; surface the message either way.
        if json.get("error").and_then(|value| value.as_bool()) == Some(true) {
            let message = json
                .get("message")
                .and_then(|value| value.as_str())
                .unwrap_or("pixabay rejected the request");
            anyhow::bail!("pixabay: {message}");
        }

        let hits = json
            .get("hits")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();

        Ok(hits.iter().filter_map(|hit| best_image_url(hit)).collect())
    }
}

/// The largest rendition this hit carries, preferring the original over the
/// 1920px one over the always-present 1280px one.
fn best_image_url(hit: &serde_json::Value) -> Option<String> {
    for key in ["imageURL", "fullHDURL", "largeImageURL"] {
        if let Some(url) = hit.get(key).and_then(|value| value.as_str()) {
            let url = url.trim();
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// The API only understands `latest` and `popular`; anything else degrades to
/// `latest` instead of silently empty results.
fn normalize_order(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase();
    if lowered == "popular" {
        "popular".to_string()
    } else {
        "latest".to_string()
    }
}

#[async_trait]
impl ImageSource for PixabaySource {
    fn name(&self) -> &str {
        "pixabay"
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Pixabay
    }

    async fn refresh(&mut self) -> Result<Vec<ImageCandidate>> {
        let image_urls = self.fetch_hits().await?;

        let mut candidates = Vec::new();
        for image_url in image_urls.into_iter().take(self.max_items) {
            let mtime = find_cached_image_path(&self.download_dir, &image_url)?
                .and_then(|path| fs::metadata(&path).ok())
                .and_then(|meta| meta.modified().ok());
            candidates.push(ImageCandidate::rss(
                image_id("pixabay", &PathBuf::from(&image_url)),
                image_url,
                self.download_dir.clone(),
                mtime,
            ));
        }
        Ok(candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::rss::test_support::{ResponseSpec, TestServer};
    use crate::sources::ImageSource;

    fn pixabay_config(api_key: Option<&str>) -> SourceConfig {
        SourceConfig::Pixabay {
            query: Some("aurora".to_string()),
            order: None,
            max_items: 5,
            api_key: api_key.map(str::to_string),
        }
    }

    #[test]
    fn missing_api_key_fails_the_query_url_with_a_clear_message() {
        let source = PixabaySource::new(&pixabay_config(None), PathBuf::from("px")).unwrap();
        let error = source.search_url().unwrap_err().to_string();
        assert!(error.contains("API Key"), "error was {error}");
    }

    #[test]
    fn search_url_carries_query_order_and_paging() {
        let source =
            PixabaySource::new(&pixabay_config(Some("key-1")), PathBuf::from("px")).unwrap();
        let params: std::collections::HashMap<String, String> = source
            .search_url()
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(params.get("key").map(String::as_str), Some("key-1"));
        assert_eq!(params.get("q").map(String::as_str), Some("aurora"));
        assert_eq!(params.get("image_type").map(String::as_str), Some("photo"));
        assert_eq!(
            params.get("orientation").map(String::as_str),
            Some("landscape")
        );
        assert_eq!(params.get("order").map(String::as_str), Some("latest"));
        assert_eq!(params.get("per_page").map(String::as_str), Some("5"));
    }

    #[test]
    fn normalises_unknown_orderings_to_latest() {
        assert_eq!(normalize_order("popular"), "popular");
        assert_eq!(normalize_order("POPULAR"), "popular");
        assert_eq!(normalize_order("nonsense"), "latest");
        assert_eq!(normalize_order(""), "latest");
    }

    #[test]
    fn picks_the_largest_available_rendition() {
        let hit = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap();
        assert_eq!(
            best_image_url(&hit(
                r#"{"imageURL":"https://x/full.jpg","largeImageURL":"https://x/large.jpg"}"#
            ))
            .as_deref(),
            Some("https://x/full.jpg")
        );
        assert_eq!(
            best_image_url(&hit(
                r#"{"fullHDURL":"https://x/fhd.jpg","largeImageURL":"https://x/large.jpg"}"#
            ))
            .as_deref(),
            Some("https://x/fhd.jpg")
        );
        assert_eq!(
            best_image_url(&hit(r#"{"largeImageURL":"https://x/large.jpg"}"#)).as_deref(),
            Some("https://x/large.jpg")
        );
        assert_eq!(best_image_url(&hit(r#"{}"#)), None);
    }

    #[tokio::test]
    async fn refresh_fetches_candidates_from_api_and_does_not_download_images() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = PixabaySource::new(&pixabay_config(Some("key-1")), tmp.path().join("px"))
            .unwrap()
            .with_api_base(&server.url("/"));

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
                br#"{"total":2,"hits":[{"imageURL":"https://pixabay.com/get/a.jpg"},{"largeImageURL":"https://pixabay.com/get/b.jpg"}]}"#
                    .to_vec(),
            ),
        );

        let mut source = source;
        let candidates = source.refresh().await.unwrap();

        assert_eq!(candidates.len(), 2);
        assert!(server.hits(&search_path) >= 1);
        for candidate in &candidates {
            assert_eq!(candidate.origin, crate::sources::Origin::Rss);
            assert!(!candidate.id.is_empty());
        }
    }

    #[tokio::test]
    async fn a_pixabay_error_body_becomes_a_clear_failure() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = PixabaySource::new(&pixabay_config(Some("bad-key")), tmp.path().join("px"))
            .unwrap()
            .with_api_base(&server.url("/"));

        let search_path = {
            let url = source.search_url().unwrap();
            format!("{}?{}", url.path(), url.query().unwrap_or_default())
        };
        server.set_response(
            &search_path,
            ResponseSpec::ok(
                "application/json",
                br#"{"error":true,"message":"invalid key"}"#.to_vec(),
            ),
        );

        let mut source = source;
        let error = source.refresh().await.unwrap_err().to_string();
        assert!(error.contains("invalid key"), "error was {error}");
    }
}
