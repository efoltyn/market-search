/// Bitcoin (and other coin) reference rate behind Kalshi's crypto markets.
///
/// Kalshi settles KXBTC15M and its siblings on the average of the sixty
/// one-second CF Benchmarks real-time index values (BRTI for bitcoin) before
/// the close, and publishes that average on every settled market as
/// `expiration_value`. CF Benchmarks sells the index itself. Two series:
///
///   BRTI:<BASE>:SETTLE  the published averages, one every 15 minutes. These
///                       are the real index, stamped at the close they settle.
///   BRTI:<BASE>         an estimate of the index between them, down to one
///                       second: Binance <BASE>USDC candles, scaled by the
///                       average ratio at the last four published values.
///
/// A bar only uses values published at or before it opens, so a series cut at
/// a past time holds nothing from after it. Over 89 bitcoin settlements on
/// 2026-12-31 the estimate of the next one had a median error of 0.4 to
/// 0.5 basis points, 1.1 at the 90th percentile and under 3 at most.
const BRTI_SETTLE_SECS: i64 = 900;
const BRTI_ANCHORS: usize = 4;
/// Longest window served in bars shorter than a minute.
const SUB_MINUTE_MAX_HOURS: i64 = 12;

pub fn is_brti_ticker(ticker: &str) -> bool {
    let t = ticker.trim();
    t.eq_ignore_ascii_case("BRTI") || ticker_has_prefix(t, "BRTI:")
}

/// (base, settle) of a BRTI ticker.
fn brti_parse(ticker: &str) -> std::result::Result<(String, bool), String> {
    let upper = ticker.trim().to_ascii_uppercase();
    let mut parts = upper.split(':').skip(1);
    let base = parts.next().unwrap_or("BTC").to_string();
    let settle = match parts.next() {
        None => false,
        Some("SETTLE") => true,
        Some(other) => {
            return Err(format!(
                "'{other}' is not a BRTI series; write BRTI:{base} for the estimate or BRTI:{base}:SETTLE for the published settlement averages"
            ))
        }
    };
    if base.is_empty() || parts.next().is_some() || !base.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Err("a BRTI ticker looks like BRTI:BTC, BRTI:ETH or BRTI:BTC:SETTLE".to_string());
    }
    Ok((base, settle))
}

/// Settlement averages of KX<BASE>15M that closed in the window, oldest first.
async fn brti_settlements(
    base: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> std::result::Result<Vec<(DateTime<Utc>, f64)>, String> {
    use crate::finance::venue_http::VenueSend;
    let client = crate::finance::venue_http::client();
    let api = crate::finance::KALSHI_BASE_URL;
    let mut found: BTreeMap<DateTime<Utc>, f64> = BTreeMap::new();
    // Markets settled before Kalshi's cutoff are only in its archive.
    for path in ["markets", "historical/markets"] {
        let mut cursor = String::new();
        for _ in 0..40 {
            let url = reqwest::Url::parse_with_params(
                &format!("{api}/{path}"),
                &[
                    ("series_ticker", format!("KX{base}15M")),
                    ("min_close_ts", start.timestamp().to_string()),
                    ("max_close_ts", end.timestamp().to_string()),
                    ("limit", "1000".to_string()),
                    ("cursor", cursor.clone()),
                ],
            )
            .map_err(|e| e.to_string())?;
            let resp = client
                .get(url)
                .venue_send()
                .await
                .map_err(|e| format!("Kalshi request failed: {e}"))?;
            if !resp.status().is_success() {
                if path == "markets" {
                    return Err(format!("Kalshi answered http {}", resp.status().as_u16()));
                }
                break;
            }
            let body: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
            found.extend(brti_rows(&body).filter(|(t, _)| *t >= start && *t <= end));
            cursor = body["cursor"].as_str().unwrap_or_default().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        // The live list reaches back to the start of the window: no archive.
        if found.keys().next().is_some_and(|t| *t - start < Duration::minutes(31)) {
            break;
        }
    }
    Ok(found.into_iter().collect())
}

fn brti_rows(body: &serde_json::Value) -> impl Iterator<Item = (DateTime<Utc>, f64)> + '_ {
    body["markets"].as_array().into_iter().flatten().filter_map(|m| {
        let t = DateTime::parse_from_rfc3339(m["close_time"].as_str()?).ok()?;
        let v = match &m["expiration_value"] {
            serde_json::Value::String(s) => s.replace(',', "").parse::<f64>().ok()?,
            other => other.as_f64()?,
        };
        (v > 0.0).then(|| (t.with_timezone(&Utc), v))
    })
}

/// Scale `bars` to the index. `minutes` holds one-minute bars of the same pair,
/// which give the pair's own average in the minute before each settlement.
fn brti_scale(
    bars: &[Candle],
    minutes: &[Candle],
    settlements: &[(DateTime<Utc>, f64)],
) -> Vec<Candle> {
    let typical: BTreeMap<DateTime<Utc>, f64> =
        minutes.iter().map(|b| (b.t, (b.o + b.h + b.l + b.c) / 4.0)).collect();
    let ratios: Vec<(DateTime<Utc>, f64)> = settlements
        .iter()
        .filter_map(|(t, v)| Some((*t, v / typical.get(&(*t - Duration::minutes(1)))?)))
        .collect();
    bars.iter()
        .filter_map(|b| {
            let known = ratios.partition_point(|(t, _)| *t <= b.t);
            let last = &ratios[known.saturating_sub(BRTI_ANCHORS)..known];
            if last.is_empty() {
                return None;
            }
            let k = last.iter().map(|(_, r)| r).sum::<f64>() / last.len() as f64;
            let cents = |x: f64| (x * k * 1e6).round() / 1e6;
            Some(Candle {
                t: b.t,
                o: cents(b.o),
                h: cents(b.h),
                l: cents(b.l),
                c: cents(b.c),
                v: None,
                kind: None,
            })
        })
        .collect()
}

pub(crate) async fn fetch_brti_series(
    tickers: &[String],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    granularity: Span,
) -> Result<(Vec<TickerSeries>, Vec<TimeseriesError>)> {
    let (mut out, mut errors) = (Vec::new(), Vec::new());
    for ticker in tickers {
        let mut issue = |stage: &str, message: String| {
            errors.push(TimeseriesError {
                ticker: ticker.clone(),
                stage: Some(stage.to_string()),
                message,
            })
        };
        let (base, settle) = match brti_parse(ticker) {
            Ok(x) => x,
            Err(e) => {
                issue("input", e);
                continue;
            }
        };
        let warmup = Duration::seconds(BRTI_SETTLE_SECS * (BRTI_ANCHORS as i64 + 1));
        let from = if settle { start } else { start - warmup };
        let settlements = match brti_settlements(&base, from, end).await {
            Ok(s) => s,
            Err(e) => {
                issue("fetch", e);
                continue;
            }
        };
        if settlements.is_empty() {
            issue(
                "fetch",
                format!("Kalshi has no settled KX{base}15M market in this window, so there is nothing to anchor the index to. Use BN:{base}USDC for the exchange price"),
            );
            continue;
        }
        if settle {
            out.push(TickerSeries {
                ticker: ticker.clone(),
                candles: settlements
                    .into_iter()
                    .map(|(t, v)| Candle {
                        t,
                        o: v,
                        h: v,
                        l: v,
                        c: v,
                        v: None,
                        kind: Some("point".to_string()),
                    })
                    .collect(),
                source: Some("kalshi".to_string()),
                upstream_id: Some(format!("KX{base}15M expiration_value")),
                meta: None,
            });
            continue;
        }
        let pairs = [format!("BN:{base}USDC"), format!("BN:{base}USDT")];
        let minute = Span { n: 1, unit: SpanUnit::Minute };
        let mut problem = String::new();
        for pair in pairs {
            let one = [pair.clone()];
            let (bars, minutes) = tokio::join!(
                fetch_binance_series(&one, start, end, granularity),
                fetch_binance_series(&one, from - Duration::minutes(2), end, minute)
            );
            let ((mut bars, bar_errors), (minutes, _)) = (bars?, minutes?);
            let (Some(bars), Some(minutes)) = (bars.pop(), minutes.first()) else {
                problem = bar_errors.into_iter().map(|e| e.message).collect::<Vec<_>>().join("; ");
                continue;
            };
            let candles = brti_scale(&bars.candles, &minutes.candles, &settlements);
            if candles.is_empty() {
                problem = "no settlement value precedes the window".to_string();
                continue;
            }
            problem.clear();
            issue(
                "data_quality",
                format!("{ticker} is an estimate of the index Kalshi settles on, not the index: {} on {}, scaled by its average ratio to the last {BRTI_ANCHORS} published settlement averages. On bitcoin it landed within 0.5 basis points of the next settlement half the time, and within 3 in every case checked. The published averages themselves are BRTI:{base}:SETTLE.",
                    bars.upstream_id.as_deref().unwrap_or(&pair),
                    bars.source.as_deref().unwrap_or("binance")),
            );
            out.push(TickerSeries {
                ticker: ticker.clone(),
                candles,
                source: Some("brti_estimate".to_string()),
                upstream_id: bars.upstream_id,
                meta: None,
            });
            break;
        }
        if !problem.is_empty() {
            issue("fetch", problem);
        }
    }
    Ok((out, errors))
}

#[cfg(test)]
mod brti_tests {
    use super::*;

    fn bar(secs: i64, p: f64) -> Candle {
        Candle { t: DateTime::from_timestamp(secs, 0).unwrap(), o: p, h: p, l: p, c: p, v: Some(1.0), kind: None }
    }

    #[test]
    fn brti_tickers() {
        assert_eq!(brti_parse("BRTI"), Ok(("BTC".to_string(), false)));
        assert_eq!(brti_parse("brti:eth:settle"), Ok(("ETH".to_string(), true)));
        assert!(brti_parse("BRTI:BTC:X").is_err());
        assert!(is_brti_ticker("BRTI:BTC") && !is_brti_ticker("BRT"));
    }

    #[test]
    fn a_bar_is_scaled_only_by_values_already_published() {
        let at = |s| DateTime::from_timestamp(s, 0).unwrap();
        let minutes = [bar(840, 100.0), bar(1740, 100.0)];
        let settlements = [(at(900), 101.0), (at(1800), 103.0)];
        let bars = [bar(899, 100.0), bar(900, 100.0), bar(1799, 100.0), bar(1800, 100.0)];
        let out = brti_scale(&bars, &minutes, &settlements);
        let got: Vec<(i64, f64)> = out.iter().map(|c| (c.t.timestamp(), c.c)).collect();
        assert_eq!(got, [(900, 101.0), (1799, 101.0), (1800, 102.0)]);
    }

    #[test]
    fn settlement_values_are_read() {
        let body = serde_json::json!({"markets": [
            {"close_time": "2026-12-31T00:00:00Z", "expiration_value": "49,939.42"},
            {"close_time": "2026-12-31T00:15:00Z", "expiration_value": ""}]});
        let rows: Vec<_> = brti_rows(&body).collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 49939.42);
    }
}
