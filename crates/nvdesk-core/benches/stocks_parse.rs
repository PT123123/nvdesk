//! Stock quote parsing and formatting benchmarks.
//!
//! Covers the three hot paths of the stocks widget:
//!   1. symbol-list parsing + market resolution (config change / reload)
//!   2. Eastmoney JSON quote parsing (every refresh)
//!   3. text formatting for the engine feed (every refresh)

use criterion::{criterion_group, criterion_main, Criterion};
use nvdesk_core::stocks::*;
use serde_json::json;

fn bench_parse_symbols_single(c: &mut Criterion) {
    c.bench_function("stocks/parse_symbol_600519", |b| {
        b.iter(|| {
            let _ = resolve_symbol("600519");
        });
    });
}

fn bench_parse_symbol_list(c: &mut Criterion) {
    // A typical mixed list: indices, A shares, HK, US.
    let raw = "1.000001,0.399001,600519,sh600519,sz000001,hk00700,usAAPL,AAPL";
    c.bench_function("stocks/parse_symbol_list_8", |b| {
        b.iter(|| {
            let _ = parse_symbols(raw);
        });
    });
}

fn bench_resolve_symbols(c: &mut Criterion) {
    let raw = "1.000001,0.399001,600519,sh600519,sz000001,hk00700,usAAPL,AAPL";
    c.bench_function("stocks/resolve_symbols_8", |b| {
        b.iter(|| {
            let _ = resolve_symbols(raw);
        });
    });
}

fn bench_quotes_url(c: &mut Criterion) {
    let secids: Vec<String> = vec![
        "1.000001".into(),
        "0.399001".into(),
        "1.600519".into(),
        "105.AAPL".into(),
        "106.AAPL".into(),
        "116.00700".into(),
    ];
    c.bench_function("stocks/quotes_url_6_ids", |b| {
        b.iter(|| {
            let _ = quotes_url(&secids);
        });
    });
}

/// Builds a realistic Eastmoney payload with 8 quotes.
fn eastmoney_payload() -> serde_json::Value {
    json!({
        "rc": 0,
        "data": {
            "total": 8,
            "diff": [
                {"f1": 2, "f2": 353379, "f3": -123, "f4": -4383, "f12": "000001", "f13": 1, "f14": "上证指数"},
                {"f1": 2, "f2": 10854, "f3": 45, "f4": 478, "f12": "399001", "f13": 0, "f14": "深证成指"},
                {"f1": 2, "f2": 148575, "f3": 175, "f4": 2554, "f12": "600519", "f13": 1, "f14": "贵州茅台"},
                {"f1": 2, "f2": 28600, "f3": -56, "f4": -162, "f12": "000001", "f13": 0, "f14": "平安银行"},
                {"f1": 2, "f2": 34400, "f3": -126, "f4": -440, "f12": "00700", "f13": 116, "f14": "腾讯控股"},
                {"f1": 3, "f2": 342560, "f3": -190, "f4": -6650, "f12": "AAPL", "f13": 105, "f14": "苹果"},
                {"f1": 3, "f2": 342000, "f3": -200, "f4": -7000, "f12": "AAPL", "f13": 106, "f14": "苹果"},
                {"f1": 2, "f2": 6900, "f3": 120, "f4": 750, "f12": "601398", "f13": 1, "f14": "工商银行"}
            ]
        }
    })
}

fn bench_parse_eastmoney(c: &mut Criterion) {
    let payload = eastmoney_payload();
    c.bench_function("stocks/parse_eastmoney_8_quotes", |b| {
        b.iter(|| {
            let _ = parse_quotes(&payload);
        });
    });
}

/// Tencent GBK payload builder (mirrors the test helper in stocks.rs).
fn tencent_payload(rows: &[(&str, &str, &str, &str)]) -> Vec<u8> {
    use encoding_rs::GBK;
    let mut out = String::new();
    for (code, price, change, pct) in rows {
        let mut fields = vec!["0".to_string(); 33];
        fields[1] = format!("名称{code}");
        fields[2] = code.to_string();
        fields[3] = price.to_string();
        fields[4] = price.to_string();
        fields[30] = "20261120161447".to_string();
        fields[31] = change.to_string();
        fields[32] = pct.to_string();
        out.push_str(&format!("v_{}=\"{}~\";", code, fields.join("~")));
    }
    GBK.encode(&out).0.to_vec()
}

fn bench_parse_tencent(c: &mut Criterion) {
    let rows = [
        ("600519", "1485.75", "25.54", "1.75"),
        ("000001", "10.85", "-0.05", "-0.46"),
        ("00700", "344.000", "-4.400", "-1.26"),
        ("AAPL", "342.560", "-6.650", "-1.90"),
        ("601398", "6.90", "0.075", "1.20"),
    ];
    let bytes = tencent_payload(&rows);

    c.bench_function("stocks/parse_tencent_gbk_5_quotes", |b| {
        b.iter(|| {
            let _ = parse_tencent_quotes(&bytes);
        });
    });
}

fn bench_format_quotes(c: &mut Criterion) {
    let quotes = vec![
        Quote { name: "上证指数".into(), code: "000001".into(), price: 3533.79, change: -43.83, change_pct: -1.23, decimals: 2 },
        Quote { name: "深证成指".into(), code: "399001".into(), price: 10854.0, change: 47.8, change_pct: 0.45, decimals: 2 },
        Quote { name: "贵州茅台".into(), code: "600519".into(), price: 1485.75, change: 25.54, change_pct: 1.75, decimals: 2 },
        Quote { name: "平安银行".into(), code: "000001".into(), price: 10.85, change: -0.05, change_pct: -0.46, decimals: 2 },
        Quote { name: "腾讯控股".into(), code: "00700".into(), price: 344.0, change: -4.4, change_pct: -1.26, decimals: 3 },
        Quote { name: "苹果".into(), code: "AAPL".into(), price: 342.56, change: -6.65, change_pct: -1.90, decimals: 3 },
    ];

    c.bench_function("stocks/format_quotes_6_lines", |b| {
        b.iter(|| {
            let _ = format_quotes(&quotes);
        });
    });
}

criterion_group!(
    benches,
    bench_parse_symbols_single,
    bench_parse_symbol_list,
    bench_resolve_symbols,
    bench_quotes_url,
    bench_parse_eastmoney,
    bench_parse_tencent,
    bench_format_quotes,
);
criterion_main!(benches);
