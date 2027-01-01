use super::super::*;

/// Yahoo's v7 quote endpoint exposes `priceEpsCurrentYear` (current fiscal year
/// forward P/E) which Yahoo's web UI displays as "Forward P/E". The v10
/// quoteSummary endpoint's `forwardPE` instead uses next-fiscal-year EPS, which
/// can read meaningfully lower (e.g. NVDA: v10 17.66 vs v7 23.80 on 2026-05-05).
/// We prefer the v7 number since it matches what readers see on Yahoo Finance.
#[derive(Default)]
struct V7Quote {
    forward_pe_current_year: Option<f64>,
}

async fn fetch_v7_quote(ticker: &str) -> V7Quote {
    let Ok(body) = crate::finance::yahoo_session::get_json(
        "https://query2.finance.yahoo.com/v7/finance/quote",
        &[("symbols", ticker.to_string())],
        "yahoo quote",
    )
    .await
    else {
        return V7Quote::default();
    };

    let row = body
        .get("quoteResponse")
        .and_then(|q| q.get("result"))
        .and_then(|r| r.as_array())
        .and_then(|arr| arr.first());

    V7Quote {
        forward_pe_current_year: row
            .and_then(|r| r.get("priceEpsCurrentYear"))
            .and_then(|v| v.as_f64()),
    }
}

/// Fetch the freshest last-trade price and its timestamp from Yahoo's v8 chart
/// `meta` block. This needs no crumb/cookie and is the same endpoint the timeseries
/// path uses, so it is the authoritative "last price + as-of" for a ticker. The v10
/// quoteSummary price (`financialData.currentPrice`) can lag the live tape intraday;
/// v8 `regularMarketPrice`/`regularMarketTime` does not. Returns the price, its
/// epoch seconds, and the currency it is quoted in.
pub(crate) async fn fetch_live_price(ticker: &str) -> Option<(f64, i64, Option<String>)> {
    let client = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .user_agent("Mozilla/5.0")
        .build()
        .ok()?;
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{}?range=1d&interval=1d",
        urlencoding::encode(ticker),
    );
    let body: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
    let meta = body
        .get("chart")?
        .get("result")?
        .get(0)?
        .get("meta")?;
    let price = meta.get("regularMarketPrice").and_then(|p| p.as_f64())?;
    let ts = meta
        .get("regularMarketTime")
        .and_then(|t| t.as_i64())
        .unwrap_or(0);
    if price.is_finite() && price > 0.0 {
        let currency = meta
            .get("currency")
            .and_then(|c| c.as_str())
            .map(str::to_string);
        Some((price, ts, currency))
    } else {
        None
    }
}

const QUARTERLY_ITEMS: &[&str] = &[
    "TotalRevenue",
    "OperatingRevenue",
    "CostOfRevenue",
    "GrossProfit",
    "OperatingIncome",
    "NetIncome",
    "EBITDA",
    "EBIT",
    "ReconciledDepreciation",
    "TotalAssets",
    "TotalLiabilitiesNetMinorityInterest",
    "StockholdersEquity",
    "CashAndCashEquivalents",
    "TotalDebt",
    "OperatingCashFlow",
    "InvestingCashFlow",
    "FinancingCashFlow",
    "CapitalExpenditure",
    "FreeCashFlow",
];

/// The last five or so fiscal quarters, newest first. This endpoint needs no
/// session, so it answers when Yahoo is refusing those.
async fn fetch_quarterly_statements(ticker: &str) -> Result<Vec<FinancialStatement>> {
    let client = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(15))
        .user_agent("Mozilla/5.0")
        .build()
        .map_err(|e| Error::Provider(format!("yahoo quarterly statements: {e}")))?;
    let types: Vec<String> = QUARTERLY_ITEMS.iter().map(|i| format!("quarterly{i}")).collect();
    let now = Utc::now().timestamp();
    let query = [
        ("type", types.join(",")),
        ("period1", (now - 2 * 365 * 86_400).to_string()),
        ("period2", now.to_string()),
    ];
    let mut last = String::new();
    for (host, wait_ms) in [("query2", 0u64), ("query1", 700), ("query2", 2_000)] {
        tokio::time::sleep(StdDuration::from_millis(wait_ms)).await;
        let url = format!(
            "https://{host}.finance.yahoo.com/ws/fundamentals-timeseries/v1/finance/timeseries/{}",
            urlencoding::encode(ticker),
        );
        match client.get(&url).query(&query).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
                Ok(body) => return Ok(quarterly_statements(&body)),
                Err(e) => last = e.without_url().to_string(),
            },
            Ok(resp) => last = format!("http {}", resp.status().as_u16()),
            Err(e) => last = e.without_url().to_string(),
        }
    }
    Err(Error::Provider(format!("yahoo quarterly statements: {last}")))
}

/// Yahoo sends one list per line item; turn them into one row per quarter.
fn quarterly_statements(body: &serde_json::Value) -> Vec<FinancialStatement> {
    let mut quarters: std::collections::BTreeMap<String, std::collections::HashMap<&str, i64>> =
        Default::default();
    let lists = body["timeseries"]["result"].as_array();
    for list in lists.into_iter().flatten() {
        for item in QUARTERLY_ITEMS {
            let points = list.get(format!("quarterly{item}")).and_then(|v| v.as_array());
            for point in points.into_iter().flatten() {
                // A company that reports twice a year has 6M periods here.
                if point["periodType"].as_str() != Some("3M") {
                    continue;
                }
                let (Some(date), Some(value)) =
                    (point["asOfDate"].as_str(), point["reportedValue"]["raw"].as_f64())
                else {
                    continue;
                };
                quarters.entry(date.to_string()).or_default().insert(*item, value as i64);
            }
        }
    }
    quarters
        .into_iter()
        .rev()
        .map(|(date, v)| {
            let get = |k: &str| v.get(k).copied();
            let sum = |a: &str, b: &str| Some(get(a)? + get(b)?);
            FinancialStatement {
                date,
                period: "quarterly".to_string(),
                // Yahoo often leaves these two out and sends their parts.
                total_revenue: get("TotalRevenue")
                    .or_else(|| sum("GrossProfit", "CostOfRevenue"))
                    .or_else(|| get("OperatingRevenue")),
                cost_of_revenue: get("CostOfRevenue"),
                gross_profit: get("GrossProfit"),
                operating_income: get("OperatingIncome"),
                net_income: get("NetIncome"),
                ebitda: get("EBITDA").or_else(|| sum("EBIT", "ReconciledDepreciation")),
                total_assets: get("TotalAssets"),
                total_liabilities: get("TotalLiabilitiesNetMinorityInterest"),
                total_equity: get("StockholdersEquity"),
                cash_and_equivalents: get("CashAndCashEquivalents"),
                total_debt: get("TotalDebt"),
                operating_cash_flow: get("OperatingCashFlow"),
                investing_cash_flow: get("InvestingCashFlow"),
                financing_cash_flow: get("FinancingCashFlow"),
                capital_expenditure: get("CapitalExpenditure"),
                free_cash_flow: get("FreeCashFlow"),
            }
        })
        .collect()
}

pub async fn fetch_fundamentals(req: FundamentalsRequest) -> Result<FundamentalsResponse> {
    let ticker = req.ticker.trim().to_ascii_uppercase();
    if ticker.is_empty() {
        return Err(Error::InvalidInput("ticker is required".to_string()));
    }

    // Fan out the v10 quoteSummary and the v7 quote
    // call in parallel — v7 is the only path that exposes `priceEpsCurrentYear`,
    // which is what Yahoo's UI shows as "Forward P/E".
    let info_fut = crate::finance::yahoo_session::quote_summary(&ticker);
    let v7_fut = fetch_v7_quote(&ticker);
    let live_fut = fetch_live_price(&ticker);
    let quarterly_fut = fetch_quarterly_statements(&ticker);
    let (info_res, v7, live_price, quarterly) =
        tokio::join!(info_fut, v7_fut, live_fut, quarterly_fut);
    let info = info_res?;

    let qs = info
        .quote_summary
        .ok_or_else(|| Error::Provider(format!("yahoo quote summary missing for '{ticker}'")))?;
    let result = qs.result.ok_or_else(|| {
        Error::Provider(format!("yahoo quote summary result missing for '{ticker}'"))
    })?;
    let first = result.get(0).ok_or_else(|| {
        Error::Provider(format!("yahoo quote summary result empty for '{ticker}'"))
    })?;

    let quote_type = first.quote_type.as_ref();
    let profile = first.asset_profile.as_ref();
    let summary = first.summary_detail.as_ref();
    let stats = first.default_key_statistics.as_ref();
    let fin = first.financial_data.as_ref();

    let company_name =
        quote_type.and_then(|q| q.long_name.clone().or_else(|| q.short_name.clone()));
    let currency = fin.and_then(|f| f.financial_currency.clone());

    // Detect ETFs/funds — they don't have financial statements
    let qt_str = quote_type
        .and_then(|q| q.quote_type.as_deref())
        .unwrap_or("");
    let is_etf = qt_str.eq_ignore_ascii_case("ETF")
        || qt_str.eq_ignore_ascii_case("MUTUALFUND")
        || qt_str.eq_ignore_ascii_case("INDEX");
    let mut note = if is_etf {
        Some(format!(
            "{ticker} is an {qt} — financial statements are not available. Use `eli finance timeseries` for price data instead.",
            qt = qt_str
        ))
    } else if fin.is_none() {
        Some(format!(
            "no financial data available for {ticker} — this ticker may be an ETF, index, or non-reporting security"
        ))
    } else {
        None
    };

    let statement = FinancialStatement {
        // Yahoo's financialData figures are trailing-twelve-month, not a single fiscal
        // period. Stamping today's date misled consumers into reading this as a fresh
        // period report; label it TTM instead.
        date: "ttm".to_string(),
        period: "ttm".to_string(),
        total_revenue: fin.and_then(|f| f.total_revenue).map(|v| v as i64),
        cost_of_revenue: None,
        gross_profit: fin.and_then(|f| f.gross_profits).map(|v| v as i64),
        operating_income: None, // Yahoo financialData doesn't expose operatingIncome directly
        net_income: stats.and_then(|s| s.net_income_to_common).or_else(|| {
            // Derive from revenue * profit margin if direct net income unavailable
            let rev = fin.and_then(|f| f.total_revenue)? as f64;
            let margin = fin.and_then(|f| f.profit_margins)?;
            Some((rev * margin) as i64)
        }),
        ebitda: fin.and_then(|f| f.ebitda).map(|v| v as i64),
        total_assets: None,
        total_liabilities: None,
        total_equity: None,
        cash_and_equivalents: fin.and_then(|f| f.total_cash).map(|v| v as i64),
        total_debt: fin.and_then(|f| f.total_debt).map(|v| v as i64),
        operating_cash_flow: fin.and_then(|f| f.operating_cashflow),
        investing_cash_flow: None,
        financing_cash_flow: None,
        capital_expenditure: None,
        free_cash_flow: fin.and_then(|f| f.free_cashflow),
    };

    let mut metrics = eli_finance_types::FundamentalsMetrics {
        current_price: fin.and_then(|f| f.current_price),
        market_cap: summary.and_then(|s| s.market_cap),
        enterprise_value: stats.and_then(|s| s.enterprise_value),
        trailing_pe: summary.and_then(|s| s.trailing_pe),
        // Prefer v7 `priceEpsCurrentYear` (current-fiscal-year forward P/E,
        // matches Yahoo Finance's UI). Fall back to v10's `forwardPE` (computed
        // from next-fiscal-year EPS estimate, often reads materially lower).
        forward_pe: v7
            .forward_pe_current_year
            .or_else(|| summary.and_then(|s| s.forward_pe))
            .or_else(|| stats.and_then(|s| s.forward_pe)),
        trailing_eps: stats.and_then(|s| s.trailing_eps),
        forward_eps: stats.and_then(|s| s.forward_eps),
        price_to_book: stats.and_then(|s| s.price_to_book),
        book_value_per_share: stats.and_then(|s| s.book_value),
        enterprise_to_revenue: stats.and_then(|s| s.enterprise_to_revenue),
        enterprise_to_ebitda: stats.and_then(|s| s.enterprise_to_ebitda),
        profit_margin: fin
            .and_then(|f| f.profit_margins)
            .or_else(|| stats.and_then(|s| s.profit_margins)),
        gross_margin: fin.and_then(|f| f.gross_margins),
        operating_margin: fin.and_then(|f| f.operating_margins),
        ebitda_margin: fin.and_then(|f| f.ebitda_margins),
        return_on_assets: fin.and_then(|f| f.return_on_assets),
        return_on_equity: fin.and_then(|f| f.return_on_equity),
        debt_to_equity: fin.and_then(|f| f.debt_to_equity),
        current_ratio: fin.and_then(|f| f.current_ratio),
        quick_ratio: fin.and_then(|f| f.quick_ratio),
        revenue_growth: fin.and_then(|f| f.revenue_growth),
        earnings_growth: fin
            .and_then(|f| f.earnings_growth)
            .or_else(|| stats.and_then(|s| s.earnings_quarterly_growth)),
        revenue_per_share: fin.and_then(|f| f.revenue_per_share),
        total_cash_per_share: fin.and_then(|f| f.total_cash_per_share),
        shares_outstanding: stats.and_then(|s| s.shares_outstanding),
        float_shares: stats.and_then(|s| s.float_shares),
        short_ratio: stats.and_then(|s| s.short_ratio),
        short_percent_of_float: stats.and_then(|s| s.short_percent_of_float),
        analyst_target_mean_price: fin.and_then(|f| f.target_mean_price),
        recommendation_mean: fin.and_then(|f| f.recommendation_mean),
        recommendation_key: fin.and_then(|f| f.recommendation_key.clone()),
        analyst_count: fin.and_then(|f| f.number_of_analyst_opinions),
        dividend_yield: summary.and_then(|s| s.dividend_yield),
        price_as_of: None,
        price_provider: None,
        quote_currency: None,
    };

    // ── Freshness + price-derived recompute ──────────────────────────────────
    // The v10 quoteSummary delivers most metrics, but its price-derived multiples
    // can be stale: `enterprise_value` (and EV/rev, EV/ebitda) come from a semi-daily
    // batch field that lags the live market cap by up to ~10% on fast movers, and
    // nothing in the response stamps how fresh the price is. We pull the freshest
    // last-trade from Yahoo v8, recompute the price-derived multiples from it for
    // USD reporters (so they are internally consistent with that one price), and
    // always expose `price_as_of` so a consumer can see the data's age.
    let round2 = |x: f64| (x * 100.0).round() / 100.0;
    // The price and the statements can be in different currencies: HSBC trades
    // in HKD in Hong Kong and reports in USD. Ratios that divide one by the
    // other mean something only when the two match.
    let quote_currency = live_price
        .as_ref()
        .and_then(|(_, _, c)| c.clone())
        .or_else(|| summary.and_then(|s| s.currency.clone()));
    let same_currency = same_currency(quote_currency.as_deref(), currency.as_deref());
    let (live_px, price_as_of, price_provider) = match live_price {
        Some((px, ts, _)) if ts > 0 => (
            Some(px),
            chrono::DateTime::from_timestamp(ts, 0).map(|d: DateTime<Utc>| d.to_rfc3339()),
            Some("yahoo".to_string()),
        ),
        Some((px, _, _)) => (Some(px), None, Some("yahoo".to_string())),
        None => (metrics.current_price, None, Some("yahoo".to_string())),
    };
    if let Some(px) = live_px {
        // As quoted. Rounding to cents loses real digits on currencies and funds.
        metrics.current_price = Some(px);
        if same_currency && !is_etf {
            // Recompute every price-derived multiple from this one fresh price so the
            // snapshot is internally consistent (market_cap = price×shares, etc.).
            if let Some(sh) = metrics.shares_outstanding {
                metrics.market_cap = Some((px * sh as f64).round() as u64);
            }
            metrics.trailing_pe = metrics
                .trailing_eps
                .filter(|&eps| eps > 0.0)
                .map(|eps| round2(px / eps));
            metrics.price_to_book = metrics
                .book_value_per_share
                .filter(|&bv| bv != 0.0)
                .map(|bv| round2(px / bv))
                // A P/B that rounds below 0.01 is never a real "0x book" — it signals a
                // share-class / units mismatch (e.g. Yahoo reports BRK-B's book on the
                // A-share basis, ~1500x the B price). Null rather than print "0.0".
                .filter(|&pb| pb >= 0.01);
            // EV = market_cap + total_debt − cash, recomputed from the fresh market cap
            // (Yahoo's batch EV is the stale field we are replacing).
            if let (Some(mc), Some(debt), Some(cash)) = (
                metrics.market_cap,
                statement.total_debt,
                statement.cash_and_equivalents,
            ) {
                let ev = mc as i64 + debt - cash;
                metrics.enterprise_value = Some(ev);
                metrics.enterprise_to_revenue = statement
                    .total_revenue
                    .filter(|&r| r != 0)
                    .map(|r| round2(ev as f64 / r as f64));
                // Only a positive EBITDA yields a meaningful EV/EBITDA. A negative one
                // produces a negative multiple (RIVN, SNAP) that reads as a confident
                // number but is meaningless — null it, same as the negative-forward_pe guard.
                metrics.enterprise_to_ebitda = statement
                    .ebitda
                    .filter(|&e| e > 0)
                    .map(|e| round2(ev as f64 / e as f64));
            }
        }
    }
    metrics.price_as_of = price_as_of;
    metrics.price_provider = price_provider;

    metrics.quote_currency = quote_currency.clone();

    // Yahoo divides the quoted price by per-share figures in the reporting
    // currency. When the two differ the result is a wrong number, so leave
    // those ratios out and say why.
    if !same_currency {
        // The v7 figure divides an HKD price by USD earnings; the summary's does not.
        metrics.forward_pe = summary.and_then(|s| s.forward_pe);
        metrics.price_to_book = None;
        metrics.enterprise_value = None;
        metrics.enterprise_to_revenue = None;
        metrics.enterprise_to_ebitda = None;
        let quoted = quote_currency.as_deref().unwrap_or("an unknown currency");
        let reported = currency.as_deref().unwrap_or("an unknown currency");
        let msg = format!(
            "price and market_cap are in {quoted}; the statements are in {reported}. price_to_book and the enterprise-value ratios are left out because they would divide one currency by the other."
        );
        note = Some(match note {
            Some(n) => format!("{n} | {msg}"),
            None => msg,
        });
    }

    // Drop a negative forward P/E for loss-makers: when both trailing and forward EPS
    // are negative the ratio is algebraically real but semantically useless and reads
    // as a confident number to an agent. Null it.
    if matches!(metrics.trailing_eps, Some(e) if e < 0.0)
        && matches!(metrics.forward_eps, Some(e) if e < 0.0)
    {
        metrics.forward_pe = None;
    }

    let profile = eli_finance_types::FundamentalsProfile {
        sector: profile.and_then(|p| p.sector.clone()),
        industry: profile.and_then(|p| p.industry.clone()),
        website: profile.and_then(|p| p.website.clone()),
        full_time_employees: profile.and_then(|p| p.full_time_employees),
    };
    let metrics = if serde_json::to_value(&metrics)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .is_some_and(|fields| fields.values().any(|value| !value.is_null()))
    {
        Some(metrics)
    } else {
        None
    };
    let profile = if serde_json::to_value(&profile)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .is_some_and(|fields| fields.values().any(|value| !value.is_null()))
    {
        Some(profile)
    } else {
        None
    };

    let statements = if is_etf {
        vec![]
    } else {
        let mut all = vec![statement];
        let missing = match quarterly {
            Ok(rows) if rows.is_empty() => {
                Some("Yahoo has no quarterly statements for this company; statements holds the trailing twelve months only".to_string())
            }
            Ok(rows) => {
                all.extend(rows);
                None
            }
            Err(e) => Some(format!("the quarterly statements could not be read ({e}); statements holds the trailing twelve months only")),
        };
        if let Some(msg) = missing {
            note = Some(match note {
                Some(n) => format!("{n} | {msg}"),
                None => msg,
            });
        }
        all
    };

    Ok(FundamentalsResponse {
        ticker,
        company_name,
        currency,
        generated_at: Utc::now(),
        statements,
        metrics,
        profile,
        note,
    })
}

/// True when the quote and the statements share a currency, or Yahoo left one
/// out. Case matters: GBp is pence and GBP is pounds.
fn same_currency(quote: Option<&str>, reported: Option<&str>) -> bool {
    match (quote, reported) {
        (Some(q), Some(r)) => q == r,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{quarterly_statements, same_currency};

    #[test]
    fn line_items_become_one_row_per_quarter_newest_first() {
        let point = |date: &str, kind: &str, raw: f64| {
            serde_json::json!({"asOfDate": date, "periodType": kind, "reportedValue": {"raw": raw}})
        };
        let body = serde_json::json!({"timeseries": {"result": [
            {"quarterlyTotalRevenue": [point("2026-04-30", "3M", 5.0e10), point("2026-07-31", "3M", 6.0e10), null]},
            {"quarterlyTotalAssets": [point("2026-07-31", "3M", 2.0e11), point("2026-06-30", "6M", 1.0)]},
            {"meta": {"type": ["quarterlyEBITDA"]}},
            {"quarterlyEBIT": [point("2026-07-31", "3M", 7.0)]},
            {"quarterlyReconciledDepreciation": [point("2026-07-31", "3M", 2.0)]},
        ]}});
        let rows = quarterly_statements(&body);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].date.as_str(), rows[0].period.as_str()), ("2026-07-31", "quarterly"));
        assert_eq!((rows[0].total_revenue, rows[0].total_assets), (Some(60_000_000_000), Some(200_000_000_000)));
        assert_eq!((rows[1].total_revenue, rows[1].total_assets), (Some(50_000_000_000), None));
        assert_eq!((rows[0].ebitda, rows[1].ebitda), (Some(9), None));
        let parts = serde_json::json!({"timeseries": {"result": [
            {"quarterlyGrossProfit": [point("2026-07-31", "3M", 72.0)]},
            {"quarterlyCostOfRevenue": [point("2026-07-31", "3M", 24.0)]},
        ]}});
        assert_eq!(quarterly_statements(&parts)[0].total_revenue, Some(96));
        assert!(quarterly_statements(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn a_hong_kong_price_is_not_divided_by_dollar_statements() {
        assert!(!same_currency(Some("HKD"), Some("USD")));
        assert!(!same_currency(Some("GBp"), Some("GBP")));
        assert!(same_currency(Some("USD"), Some("USD")));
        assert!(same_currency(Some("USD"), None));
    }
}
