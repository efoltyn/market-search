pub(crate) async fn fetch_nasdaq_earnings_for_date(
    client: &reqwest::Client,
    date: NaiveDate,
) -> Result<Vec<EarningsScheduleEvent>> {
    #[derive(Debug, Deserialize)]
    struct NasdaqCalendarResp {
        data: NasdaqCalendarData,
    }
    #[derive(Debug, Deserialize)]
    struct NasdaqCalendarData {
        #[serde(rename = "asOf")]
        #[allow(dead_code)]
        as_of: Option<String>,
        #[serde(default)]
        rows: Option<Vec<NasdaqEarningsRow>>,
    }
    #[derive(Debug, Deserialize)]
    struct NasdaqEarningsRow {
        time: Option<String>,
        symbol: Option<String>,
        name: Option<String>,
        #[serde(rename = "marketCap")]
        market_cap: Option<String>,
        #[serde(rename = "fiscalQuarterEnding")]
        fiscal_quarter_ending: Option<String>,
        #[serde(rename = "epsForecast")]
        eps_forecast: Option<String>,
        #[serde(rename = "noOfEsts")]
        no_of_estimates: Option<String>,
        #[serde(rename = "lastYearRptDt")]
        last_year_report_date: Option<String>,
        #[serde(rename = "lastYearEPS")]
        last_year_eps: Option<String>,
    }

    let url = "https://api.nasdaq.com/api/calendar/earnings";
    let date_s = date.format("%Y-%m-%d").to_string();
    let mut last_err: Option<String> = None;

    for attempt in 0..4 {
        let start_time = std::time::Instant::now();
        let resp = client
            .get(url)
            .query(&[("date", &date_s)])
            .header("Accept", "application/json, text/plain, */*")
            .header("Origin", "https://www.nasdaq.com")
            .header("Referer", "https://www.nasdaq.com/")
            .header(
                "User-Agent",
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            )
            .send()
            .await;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(format!("request error: {e}"));
                if attempt < 3 {
                    let backoff_ms = 350u64.saturating_mul(1u64 << attempt);
                    sleep(TokioDuration::from_millis(backoff_ms)).await;
                    continue;
                }
                break;
            }
        };

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| Error::Provider(format!("nasdaq earnings read failed: {e}")))?;
        info!(
            target: "eli.finance.schedule",
            provider = "nasdaq",
            endpoint = "calendar/earnings",
            date = %date_s,
            status = %status,
            bytes = body.len(),
            elapsed_ms = start_time.elapsed().as_millis(),
            "schedule fetch"
        );

        let looks_rate_limited = body.to_ascii_lowercase().contains("too many requests");
        let retryable_status = status.as_u16() == 429 || status.as_u16() >= 500;
        if looks_rate_limited || retryable_status {
            last_err = Some(format!("http {} (rate-limited/retryable)", status));
            if attempt < 3 {
                let backoff_ms = 450u64.saturating_mul(1u64 << attempt);
                sleep(TokioDuration::from_millis(backoff_ms)).await;
                continue;
            }
            break;
        }

        if !status.is_success() {
            return Err(Error::Provider(format!(
                "nasdaq earnings fetch failed: http {}",
                status
            )));
        }

        let parsed: NasdaqCalendarResp = serde_json::from_str(&body)
            .map_err(|e| Error::Provider(format!("nasdaq earnings parse failed: {e}")))?;

        let out = parsed
            .data
            .rows
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| {
                let symbol = row.symbol?.trim().to_string();
                if symbol.is_empty() {
                    return None;
                }
                let company_name = row.name.unwrap_or_default().trim().to_string();
                Some(EarningsScheduleEvent {
                    date: date_s.clone(),
                    symbol,
                    company_name,
                    time: parse_nasdaq_time(row.time.as_deref()),
                    market_cap: row.market_cap.as_deref().and_then(parse_money_u64),
                    fiscal_quarter_ending: row
                        .fiscal_quarter_ending
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    fiscal_period: None,
                    eps_forecast: row.eps_forecast.as_deref().and_then(parse_money_f64),
                    eps_actual: None,
                    no_of_estimates: row.no_of_estimates.as_deref().and_then(parse_u32_loose),
                    last_year_report_date: row
                        .last_year_report_date
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    last_year_eps: row.last_year_eps.as_deref().and_then(parse_money_f64),
                    source: "nasdaq".to_string(),
                })
            })
            .collect();
        return Ok(out);
    }

    Err(Error::Provider(format!(
        "nasdaq earnings fetch failed after retries: {}",
        last_err.unwrap_or_else(|| "unknown error".to_string())
    )))
}

const YAHOO_CALENDAR_URL: &str =
    "https://query2.finance.yahoo.com/v1/finance/visualization?lang=en-US&region=US";
const YAHOO_CALENDAR_PAGE: usize = 250;
/// Enough for the busiest two months of US reports.
const YAHOO_CALENDAR_MAX_ROWS: usize = 10_000;

fn yahoo_calendar_query(
    start: NaiveDate,
    end: NaiveDate,
    tickers: &BTreeSet<String>,
    offset: usize,
) -> serde_json::Value {
    let op = |operator: &str, field: &str, value: String| {
        serde_json::json!({ "operator": operator, "operands": [field, value] })
    };
    // Yahoo reads a bare date as midnight New York time; the end is exclusive.
    let day_after = end.succ_opt().unwrap_or(end);
    let mut operands = vec![
        op("gte", "startdatetime", start.to_string()),
        op("lt", "startdatetime", day_after.to_string()),
    ];
    if tickers.is_empty() {
        operands.push(op("eq", "region", "us".to_string()));
    } else {
        let any: Vec<_> = tickers.iter().map(|t| op("eq", "ticker", t.clone())).collect();
        operands.push(serde_json::json!({ "operator": "or", "operands": any }));
    }
    serde_json::json!({
        "offset": offset,
        "size": YAHOO_CALENDAR_PAGE,
        "sortField": "startdatetime",
        "sortType": "ASC",
        "entityIdType": "sp_earnings",
        "includeFields": [
            "ticker", "companyshortname", "startdatetime", "startdatetimetype",
            "epsestimate", "epsactual", "intradaymarketcap", "fiscalyear", "quarter",
        ],
        "query": { "operator": "and", "operands": operands },
    })
}

/// Rows of one calendar page, read by column name.
fn parse_yahoo_calendar(body: &serde_json::Value) -> Result<(usize, Vec<EarningsScheduleEvent>)> {
    let missing = || Error::Provider("yahoo earnings calendar: unexpected response".to_string());
    let result = body.pointer("/finance/result/0").ok_or_else(missing)?;
    let document = result.pointer("/documents/0").ok_or_else(missing)?;
    let columns: Vec<&str> = document["columns"]
        .as_array()
        .ok_or_else(missing)?
        .iter()
        .map(|c| c["id"].as_str().unwrap_or_default())
        .collect();
    let rows = document["rows"].as_array().ok_or_else(missing)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let cell = |name: &str| {
            columns
                .iter()
                .position(|c| *c == name)
                .and_then(|i| row.get(i))
        };
        let text = |name: &str| {
            cell(name)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let number = |name: &str| cell(name).and_then(|v| v.as_f64());
        let (Some(symbol), Some(at)) = (text("ticker"), text("startdatetime")) else {
            continue;
        };
        let Ok(at) = DateTime::parse_from_rfc3339(&at) else {
            continue;
        };
        let (date, minutes) = new_york_date_and_minutes(at.with_timezone(&Utc));
        // BMO and AMC are Yahoo's labels for a planned report. A past one
        // carries its real time instead. TNS means no time was supplied.
        let time = match text("startdatetimetype").as_deref() {
            Some("BMO") => Some("pre-market"),
            Some("AMC") => Some("after-hours"),
            Some("TAS") if minutes <= 9 * 60 + 30 => Some("pre-market"),
            Some("TAS") if minutes >= 16 * 60 => Some("after-hours"),
            Some("TAS") => Some("during-market"),
            _ => Some("not-supplied"),
        };
        let fiscal = match (text("quarter"), text("fiscalyear")) {
            (Some(q), Some(y)) => Some(format!("{q} FY{y}")),
            _ => None,
        };
        out.push(EarningsScheduleEvent {
            date: date.to_string(),
            company_name: text("companyshortname").unwrap_or_else(|| symbol.clone()),
            symbol,
            time: time.map(str::to_string),
            market_cap: number("intradaymarketcap").filter(|v| *v > 0.0).map(|v| v as u64),
            fiscal_quarter_ending: None,
            fiscal_period: fiscal,
            eps_forecast: number("epsestimate"),
            eps_actual: number("epsactual"),
            no_of_estimates: None,
            last_year_report_date: None,
            last_year_eps: None,
            source: "yahoo".to_string(),
        });
    }
    Ok((rows.len(), out))
}

/// Every report in the window, or only those of `tickers` (any exchange).
/// One request covers a month of a few names; a whole market takes one per
/// 250 rows.
async fn fetch_yahoo_earnings(
    start: NaiveDate,
    end: NaiveDate,
    tickers: &BTreeSet<String>,
) -> Result<(Vec<EarningsScheduleEvent>, Vec<String>)> {
    let mut out: Vec<EarningsScheduleEvent> = Vec::new();
    let mut warnings = Vec::new();
    let mut seen = BTreeSet::new();
    let mut offset = 0usize;
    loop {
        let body = crate::finance::yahoo_session::post_json(
            YAHOO_CALENDAR_URL,
            &yahoo_calendar_query(start, end, tickers, offset),
            "yahoo earnings calendar",
        )
        .await;
        let (count, rows) = match body.and_then(|b| parse_yahoo_calendar(&b)) {
            Ok(page) => page,
            Err(e) if out.is_empty() => return Err(e),
            Err(e) => {
                warnings.push(format!(
                    "INCOMPLETE earnings list: {} rows read, then {e}",
                    out.len()
                ));
                break;
            }
        };
        out.extend(
            rows.into_iter()
                .filter(|r| seen.insert((r.date.clone(), r.symbol.clone()))),
        );
        offset += count;
        if count < YAHOO_CALENDAR_PAGE {
            break;
        }
        if offset >= YAHOO_CALENDAR_MAX_ROWS {
            warnings.push(format!(
                "INCOMPLETE earnings list: stopped after {offset} rows; use a shorter window"
            ));
            break;
        }
    }
    Ok((out, warnings))
}

/// For names with no report in the window: when Yahoo says the next one is.
async fn next_earnings_note(ticker: &str) -> Option<String> {
    let url = format!(
        "https://query2.finance.yahoo.com/v10/finance/quoteSummary/{}",
        urlencoding::encode(ticker)
    );
    let body = crate::finance::yahoo_session::get_json(
        &url,
        &[("modules", "calendarEvents".to_string())],
        "yahoo calendar events",
    )
    .await;
    let Ok(body) = body else {
        return Some(format!("{ticker}: Yahoo does not know this ticker (a listing outside the US needs its exchange suffix, such as VNA.DE)"));
    };
    let earnings = body.pointer("/quoteSummary/result/0/calendarEvents/earnings")?;
    let date = earnings.pointer("/earningsDate/0/fmt").and_then(|v| v.as_str());
    Some(match date {
        Some(date) => format!(
            "{ticker}: no report listed in this window; the nearest date Yahoo has is {date}{}",
            if earnings["isEarningsDateEstimate"].as_bool() == Some(true) {
                " (an estimate)"
            } else {
                ""
            }
        ),
        None => format!("{ticker}: Yahoo lists no earnings date"),
    })
}

/// Yahoo first: one request answers a whole window. Nasdaq needs a request per
/// day and now drops connections from programs, so it is only the fallback,
/// and one day is tried before the rest.
async fn fetch_earnings_window(
    client: &reqwest::Client,
    start: NaiveDate,
    end: NaiveDate,
    tickers: &BTreeSet<String>,
) -> (Vec<EarningsScheduleEvent>, Vec<String>) {
    let yahoo_error = match fetch_yahoo_earnings(start, end, tickers).await {
        Ok(found) => return found,
        Err(e) => e,
    };
    let days: Vec<NaiveDate> = start
        .iter_days()
        .take_while(|d| *d <= end)
        .filter(|d| {
            use chrono::Datelike as _;
            d.weekday().num_days_from_monday() < 5
        })
        .collect();
    let one_day = |day: NaiveDate| {
        let client = client.clone();
        async move {
            timeout(
                TokioDuration::from_secs(SCHEDULE_PER_DAY_TIMEOUT_SECS),
                fetch_nasdaq_earnings_for_date(&client, day),
            )
            .await
            .unwrap_or_else(|_| Err(Error::Provider("timed out".to_string())))
        }
    };
    let unavailable = |nasdaq: String| {
        vec![format!(
            "EARNINGS UNAVAILABLE: no source answered, so an empty list here does not mean no reports. {yahoo_error}; nasdaq: {nasdaq}"
        )]
    };
    let Some((first, rest)) = days.split_first() else {
        return (Vec::new(), unavailable("no weekday in the window".to_string()));
    };
    let mut rows = match one_day(*first).await {
        Ok(rows) => rows,
        Err(e) => return (Vec::new(), unavailable(e.to_string())),
    };
    let mut failed = 0usize;
    for batch in rest.chunks(8) {
        for day in futures::future::join_all(batch.iter().map(|d| one_day(*d))).await {
            match day {
                Ok(mut more) => rows.append(&mut more),
                Err(_) => failed += 1,
            }
        }
    }
    if !tickers.is_empty() {
        rows.retain(|r| tickers.contains(&r.symbol));
    }
    let mut warnings = Vec::new();
    if failed > 0 {
        warnings.push(format!(
            "INCOMPLETE earnings list: {failed} of {} days could not be read",
            days.len()
        ));
    }
    (rows, warnings)
}

#[cfg(test)]
mod earnings_tests {
    use super::*;

    #[test]
    fn a_yahoo_calendar_page_becomes_rows() {
        let body = serde_json::json!({"finance": {"result": [{"total": 3, "documents": [{
            "columns": [{"id":"ticker"},{"id":"companyshortname"},{"id":"startdatetime"},
                {"id":"startdatetimetype"},{"id":"epsestimate"},{"id":"epsactual"},
                {"id":"intradaymarketcap"},{"id":"fiscalyear"},{"id":"quarter"}],
            "rows": [
                ["PFE","Pfizer Inc.","2027-02-02T13:30:00.000Z","BMO",0.67,null,150533136218.8,"2026","Q4"],
                ["STKE","Sol Strategies Inc.","2026-12-23T03:52:13.000Z","TAS",-0.02,0.52,22040735.6,"2026","Q4"],
                ["BMW.DE","BMW","2027-03-11T10:00:00.000Z","TNS",-2.51,null,34287547941.0,"2026","Q4"]
            ]}]}]}});
        let (count, rows) = parse_yahoo_calendar(&body).unwrap();
        assert_eq!(count, 3);
        assert_eq!((rows[0].date.as_str(), rows[0].time.as_deref()), ("2027-02-02", Some("pre-market")));
        assert_eq!(rows[0].fiscal_period.as_deref(), Some("Q4 FY2026"));
        // 03:52 UTC is the evening before in New York.
        assert_eq!((rows[1].date.as_str(), rows[1].time.as_deref()), ("2026-12-22", Some("after-hours")));
        assert_eq!(rows[1].eps_actual, Some(0.52));
        assert_eq!(rows[2].time.as_deref(), Some("not-supplied"));
        assert!(parse_yahoo_calendar(&serde_json::json!({"finance": {"error": "x"}})).is_err());
    }

    #[test]
    fn new_york_time_follows_daylight_saving() {
        let at = |s: &str| new_york_date_and_minutes(s.parse().unwrap()).1;
        assert_eq!(at("2027-03-14T06:59:00Z"), 60 + 59);
        assert_eq!(at("2027-03-14T07:00:00Z"), 3 * 60);
        assert_eq!(at("2027-11-07T05:59:00Z"), 60 + 59);
        assert_eq!(at("2027-11-07T06:00:00Z"), 60);
    }
}
