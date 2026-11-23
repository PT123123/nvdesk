//! Desktop weather widget feed: Open-Meteo geocoding + current conditions,
//! formatted into the NV_TEXT_FEED payload for the engine's text widget.
//!
//! Open-Meteo needs no API key and is proxy-friendly (the shared reqwest
//! client applies the user's `proxy` setting). The engine stays dumb: it
//! renders whatever strings the daemon pushes.

use anyhow::Context as _;
use serde_json::Value;
use std::time::Duration;

const GEOCODE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";

/// One geocode hit (Open-Meteo /v1/search, count=1).
#[derive(Debug, Clone, PartialEq)]
pub struct GeoPlace {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// Current conditions — only the fields the widget renders.
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentWeather {
    pub temp_c: f64,
    pub weather_code: u32,
    pub wind_kmh: f64,
    pub humidity: u32,
}

pub fn geocode_url(city: &str) -> String {
    format!(
        "{GEOCODE_URL}?name={}&count=1&language=zh&format=json",
        urlencode(city)
    )
}

pub fn forecast_url(place: &GeoPlace) -> String {
    format!(
        "{FORECAST_URL}?latitude={:.4}&longitude={:.4}&current=temperature_2m,weather_code,wind_speed_10m,relative_humidity_2m&timezone=auto",
        place.latitude, place.longitude
    )
}

/// Fetcher with a direct-connection fallback: the shared client may carry the
/// user's `proxy`, and the proxy can be down while the destination host is
/// perfectly reachable directly (Open-Meteo is, wallhaven is not). Only
/// connection-level failures trigger the fallback.
pub struct WeatherFetcher {
    primary: reqwest::Client,
    fallback: Option<reqwest::Client>,
}

impl WeatherFetcher {
    pub fn new(primary: reqwest::Client) -> Self {
        Self { primary, fallback: reqwest::Client::builder().build().ok() }
    }

    async fn get_json(&self, url: &str) -> anyhow::Result<Value> {
        let mut last_connect_error: Option<reqwest::Error> = None;
        for client in [&self.primary].into_iter().chain(self.fallback.as_ref()) {
            let result = client
                .get(url)
                .timeout(Duration::from_secs(8))
                .send()
                .await;
            match result {
                Ok(resp) => {
                    return Ok(resp.error_for_status()?.json::<Value>().await?);
                }
                Err(error) if error.is_connect() || error.is_request() => {
                    last_connect_error = Some(error);
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(anyhow::anyhow!(last_connect_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no client available".into())))
        .context(format!("request failed on all clients: {url}"))
    }

    /// Resolve a city name to coordinates.
    pub async fn geocode(&self, city: &str) -> anyhow::Result<GeoPlace> {
        let json = self.get_json(&geocode_url(city)).await?;
        let place = json
            .pointer("/results/0")
            .context("geocoding found no match for the city name")?;
        Ok(GeoPlace {
            name: place
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(city)
                .to_string(),
            latitude: place.get("latitude").and_then(|v| v.as_f64()).unwrap_or(0.0),
            longitude: place.get("longitude").and_then(|v| v.as_f64()).unwrap_or(0.0),
        })
    }

    /// Fetch current conditions for a place.
    pub async fn current(&self, place: &GeoPlace) -> anyhow::Result<CurrentWeather> {
        let json = self.get_json(&forecast_url(place)).await?;
        let cur = &json["current"];
        Ok(CurrentWeather {
            temp_c: cur["temperature_2m"].as_f64().unwrap_or(0.0),
            weather_code: cur["weather_code"].as_u64().unwrap_or(0) as u32,
            wind_kmh: cur["wind_speed_10m"].as_f64().unwrap_or(0.0),
            humidity: cur["relative_humidity_2m"].as_u64().unwrap_or(0) as u32,
        })
    }
}

/// Open-Meteo WMO weather interpretation codes → short Chinese label.
pub fn weather_code_cn(code: u32) -> &'static str {
    match code {
        0 => "晴",
        1 => "大致晴朗",
        2 => "局部多云",
        3 => "阴",
        45 | 48 => "雾",
        51 => "轻毛毛雨",
        53 => "毛毛雨",
        55 => "浓毛毛雨",
        56 | 57 => "冻毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        66 | 67 => "冻雨",
        71 => "小雪",
        73 => "中雪",
        75 => "大雪",
        77 => "雪粒",
        80 => "小阵雨",
        81 => "阵雨",
        82 => "强阵雨",
        85 | 86 => "阵雪",
        95 => "雷暴",
        96 | 99 => "雷暴伴冰雹",
        _ => "未知",
    }
}

/// Two-line widget payload (rendered by the engine's text widget, `\n`-broken):
///   北京  晴
///   23.4°C   湿度 42%   风 8.2 km/h
pub fn format_weather(place: &str, weather: &CurrentWeather) -> String {
    format!(
        "{place}  {}\n{:.1}°C   湿度 {}%   风 {:.1} km/h",
        weather_code_cn(weather.weather_code),
        weather.temp_c,
        weather.humidity,
        weather.wind_kmh
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geocode_url_encodes_chinese_city() {
        let url = geocode_url("北京");
        assert!(url.starts_with("https://geocoding-api.open-meteo.com/v1/search?name=%E5%8C%97%E4%BA%AC"));
        assert!(url.contains("count=1&language=zh"));
    }

    #[test]
    fn forecast_url_carries_rounded_coords() {
        let place = GeoPlace { name: "x".into(), latitude: 39.9042, longitude: 116.4074 };
        let url = forecast_url(&place);
        assert!(url.contains("latitude=39.9042&longitude=116.4074"));
        assert!(url.contains("current=temperature_2m"));
    }

    #[test]
    fn weather_codes_map_to_chinese_labels() {
        assert_eq!(weather_code_cn(0), "晴");
        assert_eq!(weather_code_cn(3), "阴");
        assert_eq!(weather_code_cn(61), "小雨");
        assert_eq!(weather_code_cn(95), "雷暴");
        assert_eq!(weather_code_cn(42), "未知");
    }

    #[test]
    fn format_weather_two_lines() {
        let w = CurrentWeather {
            temp_c: 23.44,
            weather_code: 0,
            wind_kmh: 8.25,
            humidity: 42,
        };
        let text = format_weather("北京", &w);
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("北京  晴"));
        assert_eq!(lines.next(), Some("23.4°C   湿度 42%   风 8.2 km/h"));
        assert_eq!(lines.next(), None);
    }
}
