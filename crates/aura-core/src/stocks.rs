//! Desktop stock ticker feed: Eastmoney `push2` quotes → the NV_TEXT_FEED
//! payload the engine renders as plain text.
//!
//! Two providers: Eastmoney (UTF-8 JSON, no API key) is the primary, Tencent
//! (`qt.gtimg.cn`, GBK text) is the fallback. The Eastmoney edge is not
//! reachable from every network — a widget that silently shows nothing is
//! worse than one more request — so the same symbol list is rendered in both
//! providers' own id format and the fallback answers when the primary does
//! not. Like the weather widget, the daemon is the only process that goes
//! online; the engine just draws the strings.

use anyhow::Context as _;
use encoding_rs::GBK;
use serde_json::Value;
use std::time::Duration;

const QUOTE_URL: &str = "https://push2.eastmoney.com/api/qt/ulist.np/get";
const TENCENT_QUOTE_URL: &str = "https://qt.gtimg.cn/q=";

/// The market a symbol is listed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Market {
    Shanghai,
    Shenzhen,
    Beijing,
    HongKong,
    UsNasdaq,
    UsNyse,
}

impl Market {
    /// Eastmoney market id.
    pub fn eastmoney_id(self) -> &'static str {
        match self {
            Market::Shanghai => "1", // 600/601/603/605/688 A shares, 5xx funds
            Market::Shenzhen | Market::Beijing => "0", // 000/001/002/300 A shares, 15x funds, BJ
            Market::HongKong => "116",
            Market::UsNasdaq => "105",
            Market::UsNyse => "106",
        }
    }

    /// Tencent code prefix (`sh600519`, `hk00700`, `usAAPL`).
    pub fn tencent_prefix(self) -> &'static str {
        match self {
            Market::Shanghai => "sh",
            Market::Shenzhen => "sz",
            Market::Beijing => "bj",
            Market::HongKong => "hk",
            Market::UsNasdaq | Market::UsNyse => "us",
        }
    }

    fn from_eastmoney_id(id: &str) -> Option<Self> {
        match id {
            "1" => Some(Market::Shanghai),
            "0" => Some(Market::Shenzhen),
            "116" => Some(Market::HongKong),
            "105" => Some(Market::UsNasdaq),
            "106" => Some(Market::UsNyse),
            _ => None,
        }
    }
}

/// One user-written symbol, resolved to its market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub market: Market,
    pub code: String,
}

impl Symbol {
    /// The Eastmoney secids this symbol may answer on.
    ///
    /// A US ticker has two possible markets (NASDAQ / NYSE) and the quote API
    /// silently answers with the first hit, so both are requested and the
    /// parse keeps whichever came back.
    pub fn eastmoney_ids(&self) -> Vec<String> {
        match self.market {
            Market::UsNasdaq => vec![
                format!("105.{}", self.code),
                format!("106.{}", self.code),
            ],
            _ => vec![format!("{}.{}", self.market.eastmoney_id(), self.code)],
        }
    }

    /// The Tencent code for this symbol (`sh600519`).
    pub fn tencent_code(&self) -> String {
        format!("{}{}", self.market.tencent_prefix(), self.code)
    }
}

/// Parses the user's symbol list into resolved symbols.
pub fn parse_symbols(raw: &str) -> Vec<Symbol> {
    raw.split([',', ';', ' ', '\n', '\t'])
        .filter_map(|part| parse_symbol(part.trim()))
        .collect()
}

/// Resolves one user-written symbol.
fn parse_symbol(text: &str) -> Option<Symbol> {
    if text.is_empty() {
        return None;
    }
    // Already a market-qualified id ("1.000001").
    if let Some((market, code)) = text.split_once('.') {
        if let Some(market) = Market::from_eastmoney_id(market) {
            if !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Some(Symbol {
                    market,
                    code: code.to_ascii_uppercase(),
                });
            }
        }
        return None;
    }
    let lower = text.to_ascii_lowercase();
    for (prefix, market) in [
        ("sh", Market::Shanghai),
        ("sz", Market::Shenzhen),
        ("bj", Market::Beijing),
        ("hk", Market::HongKong),
        ("us", Market::UsNasdaq),
    ] {
        if let Some(code) = lower.strip_prefix(prefix) {
            if code.is_empty() {
                return None;
            }
            return Some(Symbol {
                market,
                code: code.to_ascii_uppercase(),
            });
        }
    }
    // A bare 6-digit A-share code: the leading digit picks the market.
    if text.len() == 6 && text.chars().all(|c| c.is_ascii_digit()) {
        let market = match text.chars().next() {
            Some('6') | Some('5') | Some('9') => Market::Shanghai,
            Some('4') | Some('8') => Market::Beijing,
            _ => Market::Shenzhen,
        };
        return Some(Symbol {
            market,
            code: text.to_string(),
        });
    }
    // Anything else that looks like a US ticker (letters only).
    if text.chars().all(|c| c.is_ascii_alphabetic()) {
        return Some(Symbol {
            market: Market::UsNasdaq,
            code: text.to_ascii_uppercase(),
        });
    }
    None
}

/// Maps a user-written symbol to the market ids that may carry it.
pub fn resolve_symbol(raw: &str) -> Vec<String> {
    parse_symbol(raw)
        .map(|symbol| symbol.eastmoney_ids())
        .unwrap_or_default()
}

/// Resolves a whole list, dropping symbols the mapping does not understand.
pub fn resolve_symbols(raw: &str) -> Vec<String> {
    parse_symbols(raw)
        .iter()
        .flat_map(|symbol| symbol.eastmoney_ids())
        .collect()
}

/// The quote URL for a set of market-qualified ids.
pub fn quotes_url(secids: &[String]) -> String {
    format!(
        "{QUOTE_URL}?fields=f1,f2,f3,f4,f12,f13,f14&secids={}",
        secids.join(",")
    )
}

/// The Tencent quote URL for a set of codes.
pub fn tencent_url(codes: &[String]) -> String {
    format!("{TENCENT_QUOTE_URL}{}", codes.join(","))
}

/// One quote, already scaled into real units.
#[derive(Debug, Clone, PartialEq)]
pub struct Quote {
    pub name: String,
    pub code: String,
    pub price: f64,
    /// Absolute change against the previous close.
    pub change: f64,
    /// Percentage change against the previous close.
    pub change_pct: f64,
    /// Decimal places the price is quoted with (2 for A shares, 3 for some
    /// US tickers) — used to print the price without trailing noise.
    pub decimals: u32,
}

/// One quote as the API returns it.
#[derive(Debug, Clone, PartialEq)]
struct RawQuote {
    decimals: u32,
    price: f64,
    change: f64,
    change_pct: f64,
    code: String,
    name: String,
}

/// Parses the API payload. The `f` fields are fixed-point: `f2`/`f4` carry
/// `10^f1` decimals, `f3` is the percentage in hundredths.
pub fn parse_quotes(json: &Value) -> Vec<Quote> {
    let Some(diff) = json.pointer("/data/diff").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<Quote> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in diff {
        let Some(raw) = parse_raw(item) else {
            continue;
        };
        // A US ticker is requested from two markets; the first hit wins.
        if seen.iter().any(|code| code == &raw.code) {
            continue;
        }
        seen.push(raw.code.clone());
        out.push(Quote {
            name: raw.name,
            code: raw.code,
            price: raw.price,
            change: raw.change,
            change_pct: raw.change_pct,
            decimals: raw.decimals,
        });
    }
    out
}

fn parse_raw(item: &Value) -> Option<RawQuote> {
    // `f1` is untrusted network data: an absurd value would either wrap the
    // i32 exponent (blowing up the price scale) or make format! allocate a
    // huge decimal string. A quote never needs more than 8 decimal places.
    let decimals = (item.get("f1").and_then(Value::as_u64).unwrap_or(2) as u32).clamp(0, 8);
    let scale = 10f64.powi(decimals as i32);
    let price_raw = item.get("f2").and_then(Value::as_f64)?;
    let code = item.get("f12").and_then(Value::as_str)?.to_string();
    let name = item
        .get("f14")
        .and_then(Value::as_str)
        .unwrap_or(code.as_str())
        .to_string();
    // f4 (absolute change) is missing on some rows; fall back to the
    // percentage so the line still carries a direction.
    let change = item.get("f4").and_then(Value::as_f64).map(|v| v / scale);
    let change_pct = item.get("f3").and_then(Value::as_f64).map(|v| v / 100.0);
    let change = match (change, change_pct) {
        (Some(change), _) => change,
        // f4 missing: rebuild the absolute change from the percentage.
        (None, Some(pct)) => pct / 100.0 * (price_raw / scale),
        (None, None) => 0.0,
    };
    let change_pct = change_pct.unwrap_or(0.0);
    Some(RawQuote {
        decimals,
        price: price_raw / scale,
        change,
        change_pct,
        code,
        name,
    })
}

/// Fetcher with a direct-connection fallback: the shared client carries the
/// user's `proxy`, and the proxy can be down while Eastmoney is perfectly
/// reachable directly. Only connection-level failures trigger the fallback.
pub struct QuoteFetcher {
    primary: reqwest::Client,
    fallback: Option<reqwest::Client>,
}

impl QuoteFetcher {
    pub fn new(primary: reqwest::Client) -> Self {
        Self {
            primary,
            fallback: reqwest::Client::builder().build().ok(),
        }
    }

    async fn get_bytes(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let mut last_connect_error: Option<reqwest::Error> = None;
        for client in [&self.primary].into_iter().chain(self.fallback.as_ref()) {
            let result = client
                .get(url)
                .timeout(Duration::from_secs(8))
                .send()
                .await;
            match result {
                Ok(resp) => {
                    return Ok(resp.error_for_status()?.bytes().await?.to_vec());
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

    async fn get_json(&self, url: &str) -> anyhow::Result<Value> {
        let bytes = self.get_bytes(url).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Fetches the quotes for the given market-qualified ids.
    pub async fn quotes(&self, symbols: &[Symbol]) -> anyhow::Result<Vec<Quote>> {
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let secids: Vec<String> = symbols
            .iter()
            .flat_map(|symbol| symbol.eastmoney_ids())
            .collect();
        match self.get_json(&quotes_url(&secids)).await {
            Ok(json) => {
                let quotes = parse_quotes(&json);
                if !quotes.is_empty() {
                    return Ok(quotes);
                }
            }
            Err(error) => {
                tracing::debug!(%error, "eastmoney quotes unavailable; trying tencent");
            }
        }
        let codes: Vec<String> = symbols.iter().map(|symbol| symbol.tencent_code()).collect();
        let bytes = self.get_bytes(&tencent_url(&codes)).await?;
        let quotes = parse_tencent_quotes(&bytes);
        if quotes.is_empty() {
            anyhow::bail!("no quotes from eastmoney or tencent");
        }
        Ok(quotes)
    }
}

/// Parses Tencent's `qt.gtimg.cn` payload (GBK text, `~`-separated fields).
///
/// The field layout is stable across markets: `[1]` name, `[2]` code,
/// `[3]` price, `[4]` previous close, `[31]` absolute change, `[32]` percentage
/// change. The price's own decimal count decides how many decimals to print
/// (2 for A shares, 3 for some HK stocks).
pub fn parse_tencent_quotes(bytes: &[u8]) -> Vec<Quote> {
    let (text, _, _) = GBK.decode(bytes);
    let mut out: Vec<Quote> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("v_") {
            continue;
        }
        let Some((_, payload)) = line.split_once('=') else {
            continue;
        };
        let payload = payload.trim().trim_end_matches(';').trim_matches('"');
        let fields: Vec<&str> = payload.split('~').collect();
        if fields.len() < 33 {
            continue;
        }
        let name = fields[1].trim();
        let code = fields[2].trim();
        let price_text = fields[3].trim();
        if name.is_empty() || code.is_empty() {
            continue;
        }
        let Some(price) = price_text.parse::<f64>().ok() else {
            continue;
        };
        let change = fields[31].trim().parse::<f64>().unwrap_or(0.0);
        let change_pct = fields[32].trim().parse::<f64>().unwrap_or(0.0);
        out.push(Quote {
            name: name.to_string(),
            code: code.to_string(),
            price,
            change,
            change_pct,
            decimals: decimals_of(price_text),
        });
    }
    out
}

/// The number of decimal places a price string carries.
fn decimals_of(text: &str) -> u32 {
    match text.split_once('.') {
        Some((_, fraction)) => fraction.chars().filter(|c| c.is_ascii_digit()).count() as u32,
        None => 0,
    }
}

/// Formats the quotes for the engine's text widget, one line per symbol:
///
/// ```text
/// 上证指数 3533.79 ▼1.23%
/// 贵州茅台 1485.75 ▲1.75%
/// ```
pub fn format_quotes(quotes: &[Quote]) -> String {
    quotes
        .iter()
        .map(|quote| {
            let arrow = if quote.change_pct > 0.0 {
                "▲"
            } else if quote.change_pct < 0.0 {
                "▼"
            } else {
                "—"
            };
            format!(
                "{} {} {}{:.2}%",
                quote.name,
                format_price(quote.price, quote.decimals),
                arrow,
                quote.change_pct.abs()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_price(price: f64, decimals: u32) -> String {
    // Defensive clamp: callers already clamp f1 at parse time, but this keeps
    // the formatter safe if it is ever fed a value from another source.
    format!("{price:.prec$}", prec = decimals.clamp(0, 8) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quote_precision_is_clamped_to_a_sane_range() {
        // f1 is network data: absurd values must not wrap the exponent or
        // make format! build a giant decimal string.
        let quote = parse_raw(&json!({
            "f1": 1_000_000u64, "f2": 12.5, "f3": 1.0,
            "f12": "600519", "f14": "测试"
        }));
        let quote = quote.expect("valid quote");
        assert_eq!(quote.decimals, 8);
        assert_eq!(format_price(12.5, quote.decimals), "12.50000000");
        // Formatter itself is defensive even if fed directly.
        assert_eq!(format_price(1.0, u32::MAX), "1.00000000");
    }

    #[test]
    fn resolves_a_share_symbols_by_market() {
        assert_eq!(resolve_symbol("600519"), vec!["1.600519".to_string()]);
        assert_eq!(resolve_symbol("000001"), vec!["0.000001".to_string()]);
        assert_eq!(resolve_symbol("sh600519"), vec!["1.600519".to_string()]);
        assert_eq!(resolve_symbol("sz000001"), vec!["0.000001".to_string()]);
        assert_eq!(resolve_symbol("430047"), vec!["0.430047".to_string()]);
        assert_eq!(resolve_symbol("1.000001"), vec!["1.000001".to_string()]);
    }

    #[test]
    fn resolves_hk_and_us_symbols() {
        assert_eq!(resolve_symbol("hk00700"), vec!["116.00700".to_string()]);
        assert_eq!(
            resolve_symbol("usAAPL"),
            vec!["105.AAPL".to_string(), "106.AAPL".to_string()]
        );
        assert_eq!(resolve_symbol("AAPL"), vec!["105.AAPL".to_string(), "106.AAPL".to_string()]);
        assert!(resolve_symbol("").is_empty());
        assert!(resolve_symbol("???").is_empty());
    }

    #[test]
    fn resolves_a_symbol_list() {
        let ids = resolve_symbols("1.000001, 600519 ,usAAPL");
        assert_eq!(
            ids,
            vec![
                "1.000001".to_string(),
                "1.600519".to_string(),
                "105.AAPL".to_string(),
                "106.AAPL".to_string(),
            ]
        );
    }

    #[test]
    fn quote_url_carries_fields_and_ids() {
        let url = quotes_url(&["1.600519".to_string(), "105.AAPL".to_string()]);
        assert!(url.contains("fields=f1,f2,f3,f4,f12,f13,f14"));
        assert!(url.ends_with("secids=1.600519,105.AAPL"));
    }

    #[test]
    fn tencent_codes_follow_the_market_prefixes() {
        let symbols = parse_symbols("600519,000001,hk00700,usAAPL");
        let codes: Vec<String> = symbols.iter().map(|s| s.tencent_code()).collect();
        assert_eq!(
            codes,
            vec![
                "sh600519".to_string(),
                "sz000001".to_string(),
                "hk00700".to_string(),
                "usAAPL".to_string(),
            ]
        );
        assert_eq!(
            tencent_url(&["sh600519".to_string(), "usAAPL".to_string()]),
            "https://qt.gtimg.cn/q=sh600519,usAAPL"
        );
    }

    #[test]
    fn parses_tencent_gbk_quotes() {
        let bytes = tencent_payload(&["600519", "1485.75", "25.54", "1.75"], "贵州茅台");
        let quotes = parse_tencent_quotes(&bytes);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].name, "贵州茅台");
        assert_eq!(quotes[0].code, "600519");
        assert!((quotes[0].price - 1485.75).abs() < 1e-9);
        assert!((quotes[0].change - 25.54).abs() < 1e-9);
        assert!((quotes[0].change_pct - 1.75).abs() < 1e-9);
        assert_eq!(quotes[0].decimals, 2);
    }

    #[test]
    fn tencent_quotes_keep_the_price_decimal_count() {
        let bytes = tencent_payload(&["00700", "344.000", "-4.400", "-1.26"], "腾讯控股");
        let quotes = parse_tencent_quotes(&bytes);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].name, "腾讯控股");
        assert_eq!(quotes[0].decimals, 3);
        assert!((quotes[0].change_pct - (-1.26)).abs() < 1e-9);
        assert_eq!(format_quotes(&quotes), "腾讯控股 344.000 ▼1.26%");
    }

    #[test]
    fn tencent_payload_without_a_quote_is_skipped() {
        let payload = "v_sh600519=\"\";";
        let bytes = GBK.encode(payload).0;
        assert!(parse_tencent_quotes(&bytes).is_empty());
    }

    #[test]
    fn parses_fixed_point_quotes() {
        let json = json!({
            "rc": 0,
            "data": {
                "total": 2,
                "diff": [
                    {"f1": 2, "f2": 353379, "f3": -123, "f4": -4383, "f12": "000001", "f13": 1, "f14": "上证指数"},
                    {"f1": 3, "f2": 342560, "f3": -190, "f4": -6650, "f12": "AAPL", "f13": 105, "f14": "苹果"},
                ]
            }
        });
        let quotes = parse_quotes(&json);
        assert_eq!(quotes.len(), 2);
        assert_eq!(quotes[0].name, "上证指数");
        assert!((quotes[0].price - 3533.79).abs() < 1e-6);
        assert!((quotes[0].change_pct - (-1.23)).abs() < 1e-6);
        assert!((quotes[0].change - (-43.83)).abs() < 1e-6);
        assert!((quotes[1].price - 342.56).abs() < 1e-6);
    }

    #[test]
    fn duplicate_codes_from_two_us_markets_keep_the_first_hit() {
        let json = json!({
            "data": {"diff": [
                {"f1": 3, "f2": 342560, "f3": -190, "f4": -6650, "f12": "AAPL", "f13": 105, "f14": "苹果"},
                {"f1": 3, "f2": 342000, "f3": -200, "f4": -7000, "f12": "AAPL", "f13": 106, "f14": "苹果"},
            ]}
        });
        let quotes = parse_quotes(&json);
        assert_eq!(quotes.len(), 1);
        assert!((quotes[0].price - 342.56).abs() < 1e-6);
    }

    #[test]
    fn formats_one_line_per_quote_with_direction_arrows() {
        let quotes = vec![
            Quote {
                name: "上证指数".into(),
                code: "000001".into(),
                price: 3533.79,
                change: -43.83,
                change_pct: -1.23,
                decimals: 2,
            },
            Quote {
                name: "贵州茅台".into(),
                code: "600519".into(),
                price: 1485.75,
                change: 25.54,
                change_pct: 1.75,
                decimals: 2,
            },
        ];
        let text = format_quotes(&quotes);
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("上证指数 3533.79 ▼1.23%"));
        assert_eq!(lines.next(), Some("贵州茅台 1485.75 ▲1.75%"));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn missing_change_fields_do_not_panic() {
        let json = json!({"data": {"diff": [{"f1": 2, "f2": 1000, "f12": "X", "f14": "X"}]}});
        let quotes = parse_quotes(&json);
        assert_eq!(quotes.len(), 1);
        assert!((quotes[0].price - 10.0).abs() < 1e-9);
        assert_eq!(quotes[0].change_pct, 0.0);
    }

    /// Live smoke test: it proves the URL, the fixed-point scaling and the
    /// JSON shape still match the real endpoint — and that the Tencent
    /// fallback answers when Eastmoney's edge is unreachable. Ignored by
    /// default because it needs the network.
    #[tokio::test]
    #[ignore = "needs network access"]
    async fn live_endpoint_returns_quotes() {
        let symbols = parse_symbols("1.000001,600519");
        assert_eq!(symbols.len(), 2);
        let fetcher = QuoteFetcher::new(crate::sources::rss::shared_client().clone());
        let quotes = fetcher.quotes(&symbols).await.expect("live quotes");
        assert!(!quotes.is_empty(), "no quotes returned");
        let text = format_quotes(&quotes);
        assert!(text.contains('\n') || text.contains(' '), "{text}");
        println!("live quotes: {text}");
    }

    /// Live smoke test of the fallback provider alone: the Tencent endpoint
    /// must answer with the same symbols the Eastmoney path uses.
    #[tokio::test]
    #[ignore = "needs network access"]
    async fn live_tencent_endpoint_returns_quotes() {
        let symbols = parse_symbols("600519,hk00700,usAAPL");
        let codes: Vec<String> = symbols.iter().map(|s| s.tencent_code()).collect();
        let fetcher = QuoteFetcher::new(crate::sources::rss::shared_client().clone());
        let bytes = fetcher
            .get_bytes(&tencent_url(&codes))
            .await
            .expect("live tencent quotes");
        let quotes = parse_tencent_quotes(&bytes);
        assert!(!quotes.is_empty(), "no tencent quotes returned");
        let text = format_quotes(&quotes);
        println!("live tencent quotes: {text}");
    }
    /// Builds a Tencent payload with the real field layout:  name,
    ///  code,  price,  change,  percentage change.
    /// Builds a Tencent payload with the real field layout: `[1]` name,
    /// `[2]` code, `[3]` price, `[31]` change, `[32]` percentage change.
    fn tencent_payload(quote: &[&str; 4], name: &str) -> Vec<u8> {
        let mut fields = vec!["0".to_string(); 33];
        fields[1] = name.to_string();
        fields[2] = quote[0].to_string();
        fields[3] = quote[1].to_string();
        fields[4] = quote[1].to_string();
        fields[30] = "20261120161447".to_string();
        fields[31] = quote[2].to_string();
        fields[32] = quote[3].to_string();
        let payload = format!("v_{}=\"{}~\";", quote[0], fields.join("~"));
        GBK.encode(&payload).0.to_vec()
    }

}
