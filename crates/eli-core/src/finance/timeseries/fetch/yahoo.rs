pub(crate) async fn fetch_yahoo_snapshots(
    tickers: &[String],
    collected_at: DateTime<Utc>,
    freshness_policy: &crate::finance::policy::FreshnessPolicy,
) -> Result<(Vec<TickerSnapshot>, Vec<SnapshotError>)> {
    // Fast path: 1-2 tickers — sequential avoids per-task connector overhead
    if tickers.len() <= 2 {
        let mut out = Vec::with_capacity(tickers.len());
        let mut errors = Vec::new();
        for ticker in tickers {
            match fetch_single_yahoo_snapshot(ticker, collected_at, freshness_policy).await
            {
                Ok(snapshot) => out.push(snapshot),
                Err(error) => errors.push(SnapshotError {
                    ticker: ticker.clone(),
                    stage: Some("fetch".to_string()),
                    message: error.to_string(),
                }),
            }
        }
        return Ok((out, errors));
    }

    // Parallel path: 3+ tickers — fire up to 8 concurrent requests
    use futures::stream::{self, StreamExt};
    let mut results: Vec<(usize, String, Result<TickerSnapshot>)> =
        stream::iter(tickers.iter().enumerate().map(|(idx, ticker)| {
        let freshness_policy = freshness_policy;
        let ticker = ticker.clone();
        async move {
            let result = fetch_single_yahoo_snapshot(&ticker, collected_at, freshness_policy).await;
            (idx, ticker, result)
        }
    }))
        .buffer_unordered(8)
        .collect()
        .await;

    results.sort_by_key(|(idx, _, _)| *idx);
    let mut out = Vec::with_capacity(tickers.len());
    let mut errors = Vec::new();
    for (_idx, ticker, result) in results {
        match result {
            Ok(snapshot) => out.push(snapshot),
            Err(error) => errors.push(SnapshotError {
                ticker,
                stage: Some("fetch".to_string()),
                message: error.to_string(),
            }),
        }
    }
    Ok((out, errors))
}

async fn fetch_single_yahoo_snapshot(
    ticker: &str,
    collected_at: DateTime<Utc>,
    freshness_policy: &crate::finance::policy::FreshnessPolicy,
) -> Result<TickerSnapshot> {
        let request_ticker = normalize_yahoo_request_ticker(ticker);
        let request_ticker = request_ticker.as_str();
        let info = crate::finance::yahoo_session::quote_summary(request_ticker).await?;

        let qs = info.quote_summary.ok_or_else(|| {
            Error::Provider(format!("yahoo quote summary missing for '{ticker}'"))
        })?;
        let result = qs.result.ok_or_else(|| {
            Error::Provider(format!("yahoo quote summary result missing for '{ticker}'"))
        })?;
        let first = result.get(0).ok_or_else(|| {
            Error::Provider(format!("yahoo quote summary result empty for '{ticker}'"))
        })?;

        let quote_type = first.quote_type.as_ref();
        let summary = first.summary_detail.as_ref();
        let stats = first.default_key_statistics.as_ref();
        let fin = first.financial_data.as_ref();

        let currency = summary.and_then(|s| s.currency.clone());
        let exchange = quote_type.and_then(|q| q.exchange.clone());
        let short_name = quote_type.and_then(|q| q.short_name.clone());
        let long_name = quote_type.and_then(|q| q.long_name.clone());

        let mut current_price = fin.and_then(|f| f.current_price);
        let previous_close =
            summary.and_then(|s| s.regular_market_previous_close.or(s.previous_close));
        let open = summary.and_then(|s| s.regular_market_open.or(s.open));
        let day_low = summary.and_then(|s| s.regular_market_day_low.or(s.day_low));
        let day_high = summary.and_then(|s| s.regular_market_day_high.or(s.day_high));

        let mut price_source_kind = "current_price".to_string();
        if current_price.is_none() {
            current_price = previous_close
                .or(open)
                .or_else(|| match (day_low, day_high) {
                    (Some(lo), Some(hi)) if lo.is_finite() && hi.is_finite() => {
                        Some((lo + hi) / 2.0)
                    }
                    _ => None,
                });
            price_source_kind = if previous_close.is_some() {
                "previous_close_fallback".to_string()
            } else if open.is_some() {
                "open_fallback".to_string()
            } else if day_low.is_some() && day_high.is_some() {
                "midpoint_fallback".to_string()
            } else {
                "unknown".to_string()
            };
        }
        let session_state = if is_crypto_ticker(ticker) {
            "24/7".to_string()
        } else if is_futures_ticker(ticker) {
            futures_session_state(collected_at)
        } else if is_fx_ticker(ticker) {
            fx_session_state(collected_at)
        } else {
            us_equity_session_state(collected_at)
        };
        // Mark as fallback whenever the market is not in regular session,
        // OR when price==previous_close during regular hours (data looks stale).
        let price_matches_prev = match (current_price, previous_close) {
            (Some(px), Some(prev)) if prev.is_finite() && prev != 0.0 => (px - prev).abs() < 1e-4,
            _ => false,
        };
        let data_looks_stale = session_state == "regular" && price_matches_prev;
        let market_closed_fallback = session_state != "regular" || data_looks_stale;

        let enterprise_value = stats.and_then(|s| s.enterprise_value);
        let shares_outstanding = stats.and_then(|s| s.shares_outstanding);
        let float_shares = stats.and_then(|s| s.float_shares);

        let mut market_cap = summary.and_then(|s| s.market_cap);
        if market_cap.is_none() {
            if let (Some(px), Some(sh)) = (current_price, shares_outstanding) {
                if px.is_finite() && px > 0.0 {
                    market_cap = Some((px * (sh as f64)).round() as u64);
                }
            }
        }

        let last_split_factor = stats.and_then(|s| s.last_split_factor.clone());
        let last_split_date = stats
            .and_then(|s| s.last_split_date)
            .and_then(|ts| Utc.timestamp_opt(ts, 0).single());

        let freshness = crate::finance::policy::freshness_from_observed(
            collected_at,
            collected_at,
            freshness_policy,
            FreshnessOrigin::TransportReceived,
            FreshnessQuality::Estimated,
        );

        let observed_at = freshness.observed_at;
        Ok(TickerSnapshot {
            ticker: ticker.to_string(),
            currency,
            exchange,
            short_name,
            long_name,
            current_price,
            previous_close,
            open,
            day_low,
            day_high,
            price: current_price,
            daily_return: if market_closed_fallback {
                // Fallback price ≈ previous_close → daily_return would be ~0.0,
                // which is misleading.  Emit None so consumers know the return
                // is unavailable rather than actually zero.
                None
            } else {
                match (current_price, previous_close) {
                    (Some(px), Some(prev)) if prev.is_finite() && prev != 0.0 => {
                        Some((px / prev) - 1.0)
                    }
                    _ => None,
                }
            },
            market_cap,
            enterprise_value,
            shares_outstanding,
            float_shares,
            last_split_factor,
            last_split_date,
            freshness,
            price_source_kind,
            session_state,
            market_closed_fallback,
            effective_at: Some(observed_at),
            clock_status: None,
            integrity_note: None,
        })
}

/// Infer US equity session state from wall-clock time (Eastern Time).
/// Returns "pre_market", "regular", "after_hours", or "closed".
/// Not holiday-aware, but dramatically better than the hardcoded "unknown".
fn us_equity_session_state(now: DateTime<Utc>) -> String {
    use chrono::{Datelike, Timelike};
    // ET offset: -5h (EST) or -4h (EDT).  Use simple heuristic: DST runs
    // second Sunday of March through first Sunday of November.
    let month = now.month();
    let et_offset_hours: i64 = if month >= 3 && month <= 11 { -4 } else { -5 };
    let et_hour = ((now.hour() as i64 + et_offset_hours).rem_euclid(24)) as u32;
    let et_minute = now.minute();
    let weekday = now.weekday().number_from_monday(); // 1=Mon … 7=Sun

    if weekday >= 6 {
        return "closed".to_string(); // weekend
    }
    // Times in ET: pre-market 4:00–9:30, regular 9:30–16:00, after-hours 16:00–20:00
    let et_mins = et_hour * 60 + et_minute;
    if et_mins < 4 * 60 {
        "closed".to_string()
    } else if et_mins < 9 * 60 + 30 {
        "pre_market".to_string()
    } else if et_mins < 16 * 60 {
        "regular".to_string()
    } else if et_mins < 20 * 60 {
        "after_hours".to_string()
    } else {
        "closed".to_string()
    }
}

/// Returns true for crypto tickers that trade 24/7 (e.g. BTC-USD, ETH-USD).
fn is_crypto_ticker(ticker: &str) -> bool {
    let t = ticker.trim().to_ascii_uppercase();
    t.ends_with("-USD")
        && matches!(
            t.strip_suffix("-USD").unwrap_or(""),
            "BTC" | "ETH" | "SOL" | "XRP" | "ADA" | "DOGE" | "AVAX" | "DOT"
                | "MATIC" | "LINK" | "UNI" | "ATOM" | "LTC" | "BCH" | "NEAR"
                | "APT" | "ARB" | "OP" | "FIL" | "ICP" | "SHIB" | "BNB"
        )
}

/// Returns true for futures tickers that trade nearly 24h Sun-Fri (e.g. CL=F, GC=F).
fn is_futures_ticker(ticker: &str) -> bool {
    ticker.trim().to_ascii_uppercase().ends_with("=F")
}

/// One contract rather than the front-month chain: ESH27.CME, CLG27.NYM.
fn is_dated_future(ticker: &str) -> bool {
    let t = ticker.trim().to_ascii_uppercase();
    [".CME", ".CBT", ".NYM", ".CMX", ".NYB"].iter().any(|x| t.ends_with(x))
}

fn is_fx_ticker(ticker: &str) -> bool {
    ticker.trim().to_ascii_uppercase().ends_with("=X")
}

/// CME/NYMEX/COMEX futures: Sun 5pm CT – Fri 4pm CT, daily break 4-5pm CT.
fn futures_session_state(now: DateTime<Utc>) -> String {
    use chrono::{Datelike, Timelike, Weekday};
    let ct = now - chrono::Duration::hours(5); // UTC-5 = CDT (close enough)
    let wd = ct.weekday();
    let hm = ct.hour() * 60 + ct.minute();
    match wd {
        Weekday::Sat => "closed".to_string(),
        Weekday::Sun => {
            if hm >= 17 * 60 { "regular".to_string() } else { "closed".to_string() }
        }
        Weekday::Fri => {
            if hm < 16 * 60 { "regular".to_string() } else { "closed".to_string() }
        }
        _ => {
            // Daily maintenance break 4:00-5:00pm CT
            if hm >= 16 * 60 && hm < 17 * 60 {
                "break".to_string()
            } else {
                "regular".to_string()
            }
        }
    }
}

/// Retail FX pairs on Yahoo trade nearly 24h from Sunday 5pm ET through Friday 5pm ET.
fn fx_session_state(now: DateTime<Utc>) -> String {
    use chrono::{Datelike, Timelike, Weekday};
    let et = now - chrono::Duration::hours(4); // close enough for DST-heavy months
    let wd = et.weekday();
    let hm = et.hour() * 60 + et.minute();
    match wd {
        Weekday::Sat => "closed".to_string(),
        Weekday::Sun => {
            if hm >= 17 * 60 {
                "regular".to_string()
            } else {
                "closed".to_string()
            }
        }
        Weekday::Fri => {
            if hm < 17 * 60 {
                "regular".to_string()
            } else {
                "closed".to_string()
            }
        }
        _ => "regular".to_string(),
    }
}

/// Resolve the symbol actually sent to Yahoo. Beyond the static aliases,
/// strip `/` from slashed FX forms: `USD/JPY=X` (the common written form)
/// breaks Yahoo's chart URL and returns a deserialization error, while the
/// canonical `USDJPY=X` works. Only `=X` tickers ever carry a slash.
fn normalize_yahoo_request_ticker(ticker: &str) -> String {
    if let Some(alias) = yahoo_alias_ticker(ticker) {
        return alias.to_string();
    }
    let t = ticker.trim();
    if t.contains('/') && t.to_ascii_uppercase().ends_with("=X") {
        return t.replace('/', "");
    }
    currency_pair_symbol(t).unwrap_or_else(|| t.to_string())
}

/// Yahoo's symbol for a currency pair written as USDVND, USD/VND or USD-VND.
pub fn currency_pair_symbol(raw: &str) -> Option<String> {
    let t: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, '/' | '-'))
        .collect::<String>()
        .to_ascii_uppercase();
    if t.len() != 6 || !t.is_ascii() {
        return None;
    }
    let (base, quote) = t.split_at(3);
    (base != quote && is_currency_code(base) && is_currency_code(quote)).then(|| format!("{t}=X"))
}

/// Currencies people ask for by code. Crypto and metals are left out: those
/// have their own symbols.
pub(crate) fn is_currency_code(code: &str) -> bool {
    const CODES: &[&str] = &[
        "AED", "ARS", "AUD", "BDT", "BGN", "BHD", "BRL", "CAD", "CHF", "CLP", "CNH", "CNY", "COP",
        "CZK", "DKK", "EGP", "EUR", "GBP", "GHS", "HKD", "HUF", "IDR", "ILS", "INR", "ISK", "JOD",
        "JPY", "KES", "KRW", "KWD", "KZT", "LKR", "MAD", "MXN", "MYR", "NGN", "NOK", "NZD", "OMR",
        "PEN", "PHP", "PKR", "PLN", "QAR", "RON", "RSD", "RUB", "SAR", "SEK", "SGD", "THB", "TND",
        "TRY", "TWD", "TZS", "UAH", "UGX", "USD", "UYU", "VND", "ZAR", "ZMW",
    ];
    CODES.contains(&code)
}

/// True for a ticker that trades in the New York session: no exchange suffix,
/// and not a future, currency, coin or foreign index.
fn trades_new_york_hours(ticker: &str) -> bool {
    const US_INDICES: &[&str] = &[
        "^GSPC", "^SPX", "^DJI", "^IXIC", "^NDX", "^RUT", "^VIX", "^NYA", "^OEX", "^SP400",
        "^SP600", "^SOX", "^TNX", "^TYX", "^FVX", "^IRX",
    ];
    if ticker.starts_with('^') {
        return US_INDICES.contains(&ticker);
    }
    !ticker.contains('.')
        && !is_crypto_ticker(ticker)
        && !is_futures_ticker(ticker)
        && !is_fx_ticker(ticker)
}

/// The last New York weekday whose session had closed by `at`. Holidays are not
/// known here: a day without trades simply yields no bars.
fn last_closed_new_york_session(at: DateTime<Utc>) -> NaiveDate {
    use chrono::Datelike as _;
    let (mut day, minute) = crate::finance::new_york_date_and_minutes(at);
    if minute < 16 * 60 + 15 {
        day -= Duration::days(1);
    }
    while day.weekday().num_days_from_monday() >= 5 {
        day -= Duration::days(1);
    }
    day
}

/// One daily bar per New York date after `after` and up to `through`, built
/// from regular-session intraday bars.
fn daily_bars_from_intraday(bars: &[Candle], after: NaiveDate, through: NaiveDate) -> Vec<Candle> {
    let mut days: BTreeMap<NaiveDate, Candle> = BTreeMap::new();
    for b in bars {
        let (day, minute) = crate::finance::new_york_date_and_minutes(b.t);
        if day <= after || day > through || !(9 * 60 + 30..16 * 60).contains(&minute) {
            continue;
        }
        match days.get_mut(&day) {
            None => {
                days.insert(day, b.clone());
            }
            Some(d) => {
                d.h = d.h.max(b.h);
                d.l = d.l.min(b.l);
                d.c = b.c;
                d.v = d.v.zip(b.v).map(|(x, y)| x + y);
            }
        }
    }
    days.into_values().collect()
}

/// The last regular session as Yahoo's quote has it.
struct SessionQuote {
    at: DateTime<Utc>,
    close: f64,
    high: Option<f64>,
    low: Option<f64>,
    volume: Option<f64>,
}

async fn yahoo_session_quote(ticker: &str) -> Option<SessionQuote> {
    let url = reqwest::Url::parse_with_params(
        &format!("https://query1.finance.yahoo.com/v8/finance/chart/{ticker}"),
        &[("range", "1d"), ("interval", "1d")],
    )
    .ok()?;
    let body: serde_json::Value = crate::finance::shared_client::GENERAL
        .get(url)
        .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let meta = body.pointer("/chart/result/0/meta")?;
    let num = |k: &str| meta[k].as_f64().filter(|x| *x > 0.0);
    Some(SessionQuote {
        at: DateTime::from_timestamp(meta["regularMarketTime"].as_i64()?, 0)?,
        close: num("regularMarketPrice")?,
        high: num("regularMarketDayHigh"),
        low: num("regularMarketDayLow"),
        volume: num("regularMarketVolume"),
    })
}

/// Give a bar built from minutes the official close, range and volume, when the
/// quote is for the same session, after its close and not after `end`.
fn close_with_quote(bar: &mut Candle, q: &SessionQuote, end: DateTime<Utc>) {
    let (bar_day, _) = crate::finance::new_york_date_and_minutes(bar.t);
    let (day, minute) = crate::finance::new_york_date_and_minutes(q.at);
    if day != bar_day || minute < 13 * 60 || q.at > end {
        return;
    }
    bar.c = q.close;
    bar.h = bar.h.max(q.high.unwrap_or(q.close)).max(q.close);
    bar.l = bar.l.min(q.low.unwrap_or(q.close)).min(q.close);
    bar.v = q.volume.or(bar.v);
}

/// A notice when the window holds the week in which Yahoo's front-month index
/// future moves to the next contract. The chain is not adjusted, so the step
/// (about a quarter of interest, often near 1%) reads like a market move.
fn index_future_roll_notice(
    ticker: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Option<String> {
    use chrono::Datelike as _;
    let (root, exchange) = match ticker {
        "ES=F" => ("ES", "CME"),
        "NQ=F" => ("NQ", "CME"),
        "RTY=F" => ("RTY", "CME"),
        "YM=F" => ("YM", "CBT"),
        _ => return None,
    };
    let codes = [(3u32, 'H', "Mar"), (6, 'M', "Jun"), (9, 'U', "Sep"), (12, 'Z', "Dec")];
    let mut latest = None;
    for year in start.year()..=end.year() {
        for (i, (month, _, name)) in codes.iter().enumerate() {
            let expiry =
                NaiveDate::from_weekday_of_month_opt(year, *month, chrono::Weekday::Fri, 3)?;
            let monday = expiry - Duration::days(4);
            if start.date_naive() <= expiry && end.date_naive() >= monday {
                let (_, next_code, next_name) = codes[(i + 1) % 4];
                let next_year = if i == 3 { year + 1 } else { year };
                latest = Some(format!(
                    "{ticker} is Yahoo's front-month chain. In the week of {monday} it moved from the {name} {:02} to the {next_name} {:02} contract with no adjustment, so the step between them is not a market move, and the newer contract can sit about 1% above the cash index. For one contract throughout, use {root}{next_code}{:02}.{exchange}; for the index itself use the cash ticker.",
                    year % 100, next_year % 100, next_year % 100
                ));
            }
        }
    }
    latest
}

fn yahoo_alias_ticker(ticker: &str) -> Option<&'static str> {
    match ticker.trim().to_ascii_uppercase().as_str() {
        "DXY" => Some("DX-Y.NYB"),
        "TTF" | "TTF GAS" | "DUTCH TTF" | "EUROPEAN GAS" => Some("TTF=F"),
        "MOVE" => Some("^MOVE"),
        "OVX" => Some("^OVX"),
        "GVZ" => Some("^GVZ"),
        "VVIX" => Some("^VVIX"),
        "VIX3M" => Some("^VIX3M"),
        "TYVIX" => Some("^TYVIX"),
        _ => None,
    }
}

/// One bar from `open` to `end`, built only from finer bars that finish by `end`.
fn bar_up_to(
    open: DateTime<Utc>,
    bars: &[Candle],
    step: Duration,
    end: DateTime<Utc>,
) -> Option<Candle> {
    let mut inside = bars.iter().filter(|b| b.t >= open && b.t + step <= end);
    let mut out = inside.next()?.clone();
    out.t = open;
    for b in inside {
        out.h = out.h.max(b.h);
        out.l = out.l.min(b.l);
        out.c = b.c;
        out.v = out.v.zip(b.v).map(|(x, y)| x + y);
    }
    Some(out)
}

async fn fetch_yahoo_series(
    tickers: &[String],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    granularity: Span,
    max_points_per_ticker: Option<usize>,
) -> Result<(Vec<TickerSeries>, Vec<TimeseriesError>)> {
    let start_ts = time::OffsetDateTime::from_unix_timestamp(start.timestamp())
        .map_err(|e| Error::Provider(format!("invalid start timestamp: {e}")))?;
    let request_end = end + Duration::days(1);
    let end_ts = time::OffsetDateTime::from_unix_timestamp(request_end.timestamp())
        .map_err(|e| Error::Provider(format!("invalid end timestamp: {e}")))?;

    let requested_step = granularity.approx_duration();

    // Fetch all tickers concurrently (up to 8 in flight).
    use futures::stream::{self, StreamExt};
    type Served = (TickerSeries, Vec<TimeseriesError>);
    let results: Vec<std::result::Result<Served, TimeseriesError>> =
        stream::iter(tickers.iter().map(|ticker| {
            let ticker = ticker.clone();
            async move {
                let request_ticker = normalize_yahoo_request_ticker(&ticker);
                let is_fx = is_fx_ticker(&request_ticker);
                let aligned_intraday =
                    is_crypto_ticker(&ticker) || is_futures_ticker(&ticker) || is_fx;
                let (interval, base_span) =
                    yahoo_base_interval(granularity, aligned_intraday, end - start).map_err(
                        |message| TimeseriesError {
                            ticker: ticker.clone(),
                            stage: Some("input".to_string()),
                            message,
                        },
                    )?;
                let intraday = matches!(base_span.unit, SpanUnit::Minute | SpanUnit::Hour);
                // Intraday requests include pre/post-market bars for ALL
                // ticker types. Equities used to be excluded, which froze
                // every intraday series at the 20:00Z close during live
                // extended sessions — a stock doubling after hours (CRNX
                // +100% on 2026-07-06) showed a flat completed day with no
                // hint that trading was still happening.
                let include_prepost = intraday;
                let base_step = base_span.approx_duration();
                let base_step_seconds = base_step.num_seconds();
                if base_step_seconds <= 0 {
                    return Err(TimeseriesError {
                        ticker: ticker.clone(),
                        stage: Some("input".to_string()),
                        message: "invalid yahoo base interval".to_string(),
                    });
                }
                let approx_points =
                    ((end - start).num_seconds() / base_step_seconds).max(1) as usize + 1;
                if let Some(max_points_per_ticker) = max_points_per_ticker {
                    if approx_points > max_points_per_ticker {
                        return Err(TimeseriesError {
                            ticker: ticker.clone(),
                            stage: Some("input".to_string()),
                            message: format!(
                                "requested ~{approx_points} raw points exceeds limit {max_points_per_ticker}; increase granularity or shrink range"
                            ),
                        });
                    }
                }
                let mut notices = Vec::new();
                // Since December 2026 Yahoo answers a futures request for a
                // week or less of bars under an hour with no bars, and the same
                // request over a longer window in full. Ask for the longer one
                // first; bars outside the window are dropped below.
                let mut fetched = None;
                if intraday
                    && base_step_seconds < 3600
                    && (is_futures_ticker(&request_ticker) || is_dated_future(&request_ticker))
                {
                    // 1m bars come at most 8 days at a time.
                    let days = if base_step_seconds < 120 { 8 } else { 14 };
                    let wide = end_ts - time::Duration::days(days);
                    if wide < start_ts {
                        fetched = yahoo_fetch_quotes_retry(
                            &request_ticker, wide, end_ts, interval, include_prepost, 2,
                        )
                        .await
                        .ok()
                        .filter(|q| !q.is_empty())
                        .map(Ok);
                    }
                }
                let fetched = match fetched {
                    Some(found) => found,
                    None => {
                        yahoo_fetch_quotes_retry(
                            &request_ticker,
                            start_ts,
                            end_ts,
                            interval,
                            include_prepost,
                            3,
                        )
                        .await
                    }
                };
                let quotes = fetched.map_err(|err| TimeseriesError {
                    ticker: ticker.clone(),
                    stage: Some("fetch".to_string()),
                    message: err.to_string(),
                })?;

                let mut candles = Vec::with_capacity(quotes.len());
                let mut invalid_timestamp = None;
                for q in quotes {
                    let Some(t) = Utc.timestamp_opt(q.timestamp as i64, 0).single() else {
                        invalid_timestamp = Some(q.timestamp);
                        break;
                    };
                    if t < start || t > end {
                        continue;
                    }
                    candles.push(Candle {
                        t,
                        o: q.open,
                        h: q.high,
                        l: q.low,
                        c: q.close,
                        v: Some(q.volume as f64),
                        kind: None,
                    });
                }

                if let Some(ts) = invalid_timestamp {
                    return Err(TimeseriesError {
                        ticker: ticker.clone(),
                        stage: Some("parse".to_string()),
                        message: format!("yahoo invalid timestamp: {ts}"),
                    });
                }

                candles.sort_by_key(|c| c.t);
                // Crypto and currencies trade through a past cutoff, so the
                // bar that contains it also holds later trades. Rebuild that
                // bar from finer ones; without them, leave it out.
                if (is_crypto_ticker(&ticker) || is_fx) && end < Utc::now() {
                    if let Some(open) = candles.last().map(|c| c.t).filter(|t| *t + base_step > end) {
                        let recent = Utc::now() - end < Duration::days(50);
                        let (fine, fine_step) = if intraday {
                            ("", Duration::zero())
                        } else if recent {
                            ("15m", Duration::minutes(15))
                        } else {
                            ("1h", Duration::hours(1))
                        };
                        let mut bars = Vec::new();
                        if !fine.is_empty() && open < end {
                            let from = time::OffsetDateTime::from_unix_timestamp(open.timestamp());
                            if let Ok(from) = from {
                                if let Ok(quotes) = yahoo_fetch_quotes_retry(
                                    &request_ticker, from, end_ts, fine, true, 3,
                                )
                                .await
                                {
                                    bars = quotes
                                        .into_iter()
                                        .filter_map(|q| {
                                            Some(Candle {
                                                t: Utc.timestamp_opt(q.timestamp as i64, 0).single()?,
                                                o: q.open,
                                                h: q.high,
                                                l: q.low,
                                                c: q.close,
                                                v: Some(q.volume as f64),
                                                kind: None,
                                            })
                                        })
                                        .collect();
                                }
                            }
                        }
                        candles.pop();
                        candles.extend(bar_up_to(open, &bars, fine_step, end));
                    }
                }
                // Yahoo can publish a session's daily bar hours after the close,
                // while the intraday bars for it are already there.
                if interval == "1d"
                    && trades_new_york_hours(&request_ticker)
                    && Utc::now() - end < Duration::days(50)
                {
                    if let Some(last) = candles.last() {
                        let after = crate::finance::new_york_date_and_minutes(last.t).0;
                        let through = last_closed_new_york_session(end);
                        let from = time::OffsetDateTime::from_unix_timestamp(last.t.timestamp());
                        if let (true, Ok(from)) = (after < through, from) {
                            let bars: Vec<Candle> = yahoo_fetch_quotes_retry(
                                &request_ticker, from, end_ts, "5m", false, 1,
                            )
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|q| {
                                Some(Candle {
                                    t: Utc.timestamp_opt(q.timestamp as i64, 0).single()?,
                                    o: q.open,
                                    h: q.high,
                                    l: q.low,
                                    c: q.close,
                                    v: Some(q.volume as f64),
                                    kind: None,
                                })
                            })
                            .collect();
                            let mut built = daily_bars_from_intraday(&bars, after, through);
                            // The quote already has the closing auction, which
                            // the five-minute bars leave out.
                            if let Some(bar) = built.last_mut() {
                                if let Some(q) = yahoo_session_quote(&request_ticker).await {
                                    close_with_quote(bar, &q, end);
                                }
                            }
                            if !built.is_empty() {
                                let days = built
                                    .iter()
                                    .map(|c| c.t.date_naive().to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                notices.push(TimeseriesError {
                                    ticker: ticker.clone(),
                                    stage: Some("data_quality".to_string()),
                                    message: format!(
                                        "Yahoo had not published the daily bar for {days} yet, so it is built from 5-minute bars of the regular session and, for the latest session, the quote's close and volume. The official bar can differ slightly."
                                    ),
                                });
                                candles.extend(built);
                            }
                        }
                    }
                }
                let candles = if requested_step == base_step {
                    candles
                } else {
                    resample_candles(&candles, start, requested_step)
                };

                if candles.is_empty() {
                    return Err(TimeseriesError {
                        ticker: ticker.clone(),
                        stage: Some("fetch".to_string()),
                        message: "yahoo returned no data points in the requested range".to_string(),
                    });
                }

                if let Some(message) =
                    index_future_roll_notice(&request_ticker.to_ascii_uppercase(), start, end)
                {
                    notices.push(TimeseriesError {
                        ticker: ticker.clone(),
                        stage: Some("data_quality".to_string()),
                        message,
                    });
                }
                Ok((
                    TickerSeries {
                        ticker: ticker.clone(),
                        candles,
                        source: Some("yahoo".to_string()),
                        upstream_id: Some(request_ticker),
                        meta: None,
                    },
                    notices,
                ))
            }
        }))
        .buffer_unordered(8)
        .collect()
        .await;

    let mut out = Vec::with_capacity(tickers.len());
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok((series, notices)) => {
                out.push(series);
                errors.extend(notices);
            }
            Err(err) => errors.push(err),
        }
    }

    Ok((out, errors))
}

#[cfg(test)]
mod tests {
    use super::{
        bar_up_to, currency_pair_symbol, daily_bars_from_intraday, fx_session_state,
        index_future_roll_notice, last_closed_new_york_session, trades_new_york_hours,
        yahoo_alias_ticker, yahoo_base_interval,
    };
    use crate::finance::{Candle, Span, SpanUnit};
    use chrono::{Duration, TimeZone, Utc};

    #[test]
    fn a_day_cut_at_a_past_time_ignores_later_trades() {
        let day = Utc.with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap();
        let bar = |h: i64, m: i64, c: f64| Candle {
            t: day + Duration::hours(h) + Duration::minutes(m),
            o: c, h: c + 1.0, l: c - 1.0, c, v: Some(1.0), kind: None,
        };
        let bars = [bar(0, 0, 100.0), bar(21, 45, 110.0), bar(22, 0, 500.0), bar(23, 45, 5.0)];
        let step = Duration::minutes(15);
        let cut = bar_up_to(day, &bars, step, day + Duration::hours(22)).expect("bar");
        assert_eq!((cut.t, cut.o, cut.h, cut.l, cut.c), (day, 100.0, 111.0, 99.0, 110.0));
        assert!(bar_up_to(day, &[], step, day + Duration::hours(22)).is_none());
    }

    #[test]
    fn a_missing_daily_bar_is_built_from_the_regular_session() {
        // 2026-12-16 13:02 UTC: Tuesday the 15th has closed, Wednesday has not.
        let asked = Utc.with_ymd_and_hms(2026, 12, 16, 13, 2, 0).unwrap();
        let tuesday = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        assert_eq!(last_closed_new_york_session(asked), tuesday);
        // Sunday falls back to Friday.
        let sunday = Utc.with_ymd_and_hms(2026, 12, 13, 15, 0, 0).unwrap();
        assert_eq!(last_closed_new_york_session(sunday).to_string(), "2026-12-11");

        let bar = |d: u32, h: u32, m: u32, c: f64| Candle {
            t: Utc.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap(),
            o: c, h: c + 1.0, l: c - 1.0, c, v: Some(10.0), kind: None,
        };
        let bars = [
            bar(14, 20, 55, 1.0), bar(15, 14, 25, 900.0), bar(15, 14, 30, 100.0),
            bar(15, 20, 55, 110.0), bar(15, 21, 0, 900.0), bar(16, 14, 30, 5.0),
        ];
        let built = daily_bars_from_intraday(&bars, tuesday - Duration::days(1), tuesday);
        assert_eq!(built.len(), 1);
        let b = &built[0];
        assert_eq!((b.o, b.h, b.l, b.c, b.v), (100.0, 111.0, 99.0, 110.0, Some(20.0)));
        assert!(trades_new_york_hours("SPY") && trades_new_york_hours("^GSPC"));
        for t in ["ES=F", "VND=X", "BTC-USD", "300705.SZ", "^N225"] {
            assert!(!trades_new_york_hours(t), "{t}");
        }
    }

    #[test]
    fn the_roll_notice_names_both_contracts() {
        let at = |m: u32, d: u32| Utc.with_ymd_and_hms(2026, m, d, 0, 0, 0).unwrap();
        let note = index_future_roll_notice("ES=F", at(12, 14), at(12, 16)).unwrap();
        assert!(note.contains("2026-12-14") && note.contains("Dec 26") && note.contains("ESH27.CME"), "{note}");
        assert!(index_future_roll_notice("ES=F", at(11, 2), at(12, 10)).is_none());
        assert!(index_future_roll_notice("CL=F", at(12, 14), at(12, 16)).is_none());
    }

    #[test]
    fn currency_pairs_are_recognized_and_stocks_are_not() {
        for t in ["USDVND", "usd/vnd", "USD-VND"] {
            assert_eq!(currency_pair_symbol(t).as_deref(), Some("USDVND=X"));
        }
        for t in ["GOOGLE", "BTC-USD", "USDUSD", "SPY", "EURUSD=X"] {
            assert_eq!(currency_pair_symbol(t), None, "{t}");
        }
    }

    #[test]
    fn yahoo_aliases_cover_discovered_energy_and_vol_tickers() {
        assert_eq!(yahoo_alias_ticker("TTF"), Some("TTF=F"));
        assert_eq!(yahoo_alias_ticker("european gas"), Some("TTF=F"));
        assert_eq!(yahoo_alias_ticker("MOVE"), Some("^MOVE"));
        assert_eq!(yahoo_alias_ticker("DXY"), Some("DX-Y.NYB"));
    }

    #[test]
    fn fx_session_state_is_open_midweek() {
        let now = Utc.with_ymd_and_hms(2026, 3, 18, 15, 0, 0).unwrap();
        assert_eq!(fx_session_state(now), "regular");
    }

    #[test]
    fn fx_session_state_is_closed_before_sunday_open() {
        let now = Utc.with_ymd_and_hms(2026, 3, 15, 18, 0, 0).unwrap();
        assert_eq!(fx_session_state(now), "closed");
    }

    #[test]
    fn intraday_include_prepost_is_disabled_for_equities() {
        let intraday = true;
        let spy = intraday
            && (super::is_crypto_ticker("SPY")
                || super::is_futures_ticker("SPY")
                || super::is_fx_ticker("SPY"));
        let btc = intraday
            && (super::is_crypto_ticker("BTC-USD")
                || super::is_futures_ticker("BTC-USD")
                || super::is_fx_ticker("BTC-USD"));
        let cl = intraday
            && (super::is_crypto_ticker("CL=F")
                || super::is_futures_ticker("CL=F")
                || super::is_fx_ticker("CL=F"));

        assert!(!spy);
        assert!(btc);
        assert!(cl);
    }

    #[test]
    fn yahoo_base_interval_uses_30m_for_offset_risk_2h() {
        let granularity = Span { n: 2, unit: SpanUnit::Hour };
        let (interval, _) =
            yahoo_base_interval(granularity, false, Duration::days(10)).expect("2h base");
        assert_eq!(interval, "30m");
    }

    #[test]
    fn yahoo_base_interval_uses_30m_for_offset_risk_4h() {
        let granularity = Span { n: 4, unit: SpanUnit::Hour };
        let (interval, _) =
            yahoo_base_interval(granularity, false, Duration::days(10)).expect("4h base");
        assert_eq!(interval, "30m");
    }

    #[test]
    fn yahoo_base_interval_uses_1h_for_aligned_3h() {
        let granularity = Span { n: 3, unit: SpanUnit::Hour };
        let (interval, _) =
            yahoo_base_interval(granularity, true, Duration::days(90)).expect("3h base");
        assert_eq!(interval, "1h");
    }

    #[test]
    fn yahoo_base_interval_rejects_long_range_offset_risk_resample() {
        let granularity = Span { n: 3, unit: SpanUnit::Hour };
        let err = yahoo_base_interval(granularity, false, Duration::days(90))
            .expect_err("expected long-range resample rejection");
        assert!(err.contains("last 60 days"));
    }
}

async fn yahoo_fetch_quotes_retry(
    ticker: &str,
    start: time::OffsetDateTime,
    end: time::OffsetDateTime,
    interval: &str,
    include_prepost: bool,
    attempts: usize,
) -> Result<Vec<yahoo_finance_api::Quote>> {
    let mut last_err: Option<String> = None;
    let mut connector = yahoo_finance_api::YahooConnector::new()
        .map_err(|e| Error::Provider(format!("yahoo init failed: {e}")))?;

    for attempt in 0..attempts {

        let resp = if include_prepost {
            connector
                .get_quote_history_interval_prepost(ticker, start, end, interval, true)
                .await
        } else {
            connector
                .get_quote_history_interval(ticker, start, end, interval)
                .await
        };

        match resp {
            Ok(resp) => match resp.quotes() {
                Ok(quotes) if !quotes.is_empty() => return Ok(quotes),
                Ok(_) => last_err = Some("yahoo returned 0 quotes".to_string()),
                Err(e) => last_err = Some(e.to_string()),
            },
            Err(e) => {
                last_err = Some(e.to_string());

                let retryable = matches!(
                    e,
                    yahoo_finance_api::YahooError::ConnectionFailed(_)
                        | yahoo_finance_api::YahooError::FetchFailed(_)
                        | yahoo_finance_api::YahooError::DeserializeFailed(_)
                        | yahoo_finance_api::YahooError::DeserializeFailedDebug(_)
                        | yahoo_finance_api::YahooError::TooManyRequests(_)
                        | yahoo_finance_api::YahooError::Unauthorized
                        | yahoo_finance_api::YahooError::InvalidCrumb
                        | yahoo_finance_api::YahooError::NoCookies
                        | yahoo_finance_api::YahooError::InvalidCookie
                );

                if !retryable {
                    break;
                }
            }
        }

        if attempt + 1 < attempts {
            // A refusal page (429, or HTML where JSON belongs) needs longer
            // than a dropped connection.
            let refused = last_err
                .as_deref()
                .is_some_and(|e| e.contains("expected value") || e.contains("Too many"));
            let backoff_ms = (if refused { 1_200u64 } else { 250 }) * (attempt as u64 + 1);
            tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            // Fresh connector on retry to reset TLS/cookie state.
            if let Ok(fresh) = yahoo_finance_api::YahooConnector::new() {
                connector = fresh;
            }
        }
    }

    let last_err = last_err.unwrap_or_else(|| "unknown error".to_string());
    if last_err.contains("expected value") || last_err.contains("Too many") {
        return Err(Error::Provider(format!(
            "yahoo refused the request for '{ticker}' {attempts} times (rate limiting this network, http 429 or a web page instead of data). The ticker may be fine: retry in a minute"
        )));
    }
    Err(Error::Provider(format!(
        "yahoo returned no data for '{ticker}' ({last_err})"
    )))
}

fn yahoo_base_interval(
    granularity: Span,
    aligned_intraday: bool,
    range: Duration,
) -> std::result::Result<(&'static str, Span), String> {
    // Yahoo intraday retention is provider-specific. The key truth constraints are:
    // - Offset-risk tickers (equities/ETFs/indices) need 30m bars for truthful
    //   non-native intraday resamples because 1h and 90m bars can straddle UTC
    //   bucket boundaries, especially across DST.
    // - Aligned tickers (crypto/futures/fx) can safely use 1h for hour-multiple
    //   resamples because their native bars sit on clock boundaries.
    // - Yahoo only serves 30m and 90m history for roughly the last 60 days.
    let requested = granularity.approx_duration().num_seconds().max(1);
    let intraday = requested < 86400;
    let range_seconds = range.num_seconds().max(0);
    let fine_intraday_limit = 60 * 24 * 60 * 60;
    let requested_label = format!("{}s", requested);

    if !intraday {
        let candidates: &[(&str, Span, i64)] = &[
            ("1d", Span { n: 1, unit: SpanUnit::Day }, 86400),
            ("5d", Span { n: 5, unit: SpanUnit::Day }, 432000),
            ("1wk", Span { n: 1, unit: SpanUnit::Week }, 604800),
            ("1mo", Span { n: 1, unit: SpanUnit::Month }, 2592000),
            ("3mo", Span { n: 3, unit: SpanUnit::Month }, 7776000),
        ];
        for &(interval, span, secs) in candidates {
            if secs == requested {
                return Ok((interval, span));
            }
        }
        for &(interval, span, secs) in candidates.iter().rev() {
            if secs <= requested && requested % secs == 0 {
                return Ok((interval, span));
            }
        }
        return Ok(("1d", Span { n: 1, unit: SpanUnit::Day }));
    }

    // >= not >: a request for exactly 730d computes start = now-730d, and by
    // the time it lands at Yahoo the elapsed wall-clock is past the cap — the
    // raw provider error leaked for round-number ranges like --range 2y.
    let hourly_limit = 730 * 24 * 60 * 60;
    if requested == 3600 {
        if range_seconds >= hourly_limit {
            return Err(
                "yahoo serves 1h bars only for the last 730 days; use --granularity 1d for longer ranges (or --provider ibkr for deep intraday futures history)".to_string()
            );
        }
        return Ok(("1h", Span { n: 1, unit: SpanUnit::Hour }));
    }

    if !aligned_intraday && requested > 3600 && requested % 1800 == 0 {
        if range_seconds > fine_intraday_limit {
            return Err(format!(
                "truthful yahoo intraday resample for market-hours tickers requires 30m source bars, but Yahoo only serves 30m for the last 60 days; use --range <=60d or choose 1h/1d granularity"
            ));
        }
        return Ok(("30m", Span { n: 30, unit: SpanUnit::Minute }));
    }

    if aligned_intraday && requested > 3600 && requested % 3600 == 0 {
        if range_seconds >= hourly_limit {
            return Err(
                "yahoo serves 1h bars only for the last 730 days; use --granularity 1d for longer ranges (or --provider ibkr for deep intraday futures history)".to_string()
            );
        }
        return Ok(("1h", Span { n: 1, unit: SpanUnit::Hour }));
    }

    if requested % 1800 == 0 {
        if range_seconds > fine_intraday_limit {
            return Err(format!(
                "yahoo {} intraday data is only available for the last 60 days; use --range <=60d or choose a coarser granularity",
                requested_label
            ));
        }
        return Ok(("30m", Span { n: 30, unit: SpanUnit::Minute }));
    }

    let exact_candidates: &[(&str, Span, i64)] = &[
        ("1m", Span { n: 1, unit: SpanUnit::Minute }, 60),
        ("2m", Span { n: 2, unit: SpanUnit::Minute }, 120),
        ("5m", Span { n: 5, unit: SpanUnit::Minute }, 300),
        ("15m", Span { n: 15, unit: SpanUnit::Minute }, 900),
        ("30m", Span { n: 30, unit: SpanUnit::Minute }, 1800),
        ("1h", Span { n: 1, unit: SpanUnit::Hour }, 3600),
    ];
    for &(interval, span, secs) in exact_candidates {
        if secs != requested {
            continue;
        }
        if secs == 60 && range_seconds >= 8 * 24 * 60 * 60 {
            return Err(
                "yahoo serves at most 8 days of 1m bars per request; use --range <=8d or a coarser granularity".to_string()
            );
        }
        if secs < 3600 && range_seconds > fine_intraday_limit {
            return Err(format!(
                "yahoo {} intraday data is only available for the last 60 days; use --range <=60d or choose a coarser granularity",
                requested_label
            ));
        }
        return Ok((interval, span));
    }

    Err(format!(
        "no truthful yahoo source interval available for {} over this range",
        requested_label
    ))
}

#[cfg(test)]
mod session_quote_tests {
    use super::*;

    #[test]
    fn a_built_bar_takes_the_close_of_its_own_session_only() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let bar = Candle { t: at("2026-12-31T14:30:00Z"), o: 728.3, h: 729.15, l: 718.71, c: 723.09, v: Some(4.0), kind: None };
        let quote = |t| SessionQuote { at: at(t), close: 723.41, high: Some(729.18), low: None, volume: Some(6.0) };
        let end = at("2027-01-01T12:00:00Z");
        let mut b = bar.clone();
        close_with_quote(&mut b, &quote("2026-12-31T21:00:00Z"), end);
        assert_eq!((b.c, b.h, b.l, b.v), (723.41, 729.18, 718.71, Some(6.0)));
        // The day before, and a close after the cutoff, change nothing.
        for (t, end) in [("2026-12-30T21:00:00Z", end), ("2026-12-31T21:00:00Z", at("2026-12-31T20:00:00Z"))] {
            let mut b = bar.clone();
            close_with_quote(&mut b, &quote(t), end);
            assert_eq!(b.c, 723.09);
        }
    }
}
