use super::super::*;

pub async fn fetch_search(req: SearchRequest) -> Result<SearchResponse> {
    if matches!(req.provider, ProviderKind::Ibkr) {
        return crate::finance::fetch_ibkr_search(&req).await;
    }
    let generated_at = chrono::Utc::now();
    let query = req.query.trim().to_string();
    if query.is_empty() {
        return Err(Error::InvalidInput("search query is required".to_string()));
    }

    let client = &*crate::finance::shared_client::GENERAL;

    // Yahoo search — instrument/ticker lookup.
    let mut yahoo_results = Vec::new();
    let mut yahoo_problem: Option<String> = None;
    for attempt in 0..3u64 {
        if attempt > 0 {
            sleep(TokioDuration::from_millis(700 * attempt)).await;
        }
        let resp = client
            .get(YAHOO_SEARCH_URL)
            .query(&[
                ("q", query.as_str()),
                ("quotesCount", "25"),
                ("newsCount", "0"),
            ])
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .await;
        let json = match resp {
            Ok(r) if r.status().is_success() => r
                .json::<serde_json::Value>()
                .await
                .map_err(|_| "a reply that was not JSON".to_string()),
            Ok(r) => Err(format!("http {}", r.status().as_u16())),
            Err(e) => Err(e.without_url().to_string()),
        };
        let json = match json {
            Ok(json) => json,
            Err(problem) => {
                yahoo_problem = Some(problem);
                continue;
            }
        };
        yahoo_problem = None;
        for q in json["quotes"].as_array().into_iter().flatten() {
            let symbol = q["symbol"].as_str().unwrap_or_default();
            if symbol.is_empty() {
                continue;
            }
            yahoo_results.push(SearchItem {
                symbol: symbol.to_string(),
                name: q["shortname"]
                    .as_str()
                    .or(q["longname"].as_str())
                    .map(|s| s.to_string()),
                exchange: Some(q["exchange"].as_str().unwrap_or_default().to_string()),
                asset_type: q["quoteType"].as_str().map(|s| s.to_string()),
                score: q["score"].as_f64(),
            });
        }
        break;
    }
    // Yahoo's search does not find most currency pairs by name, though it
    // serves their prices.
    if let Some(symbol) = currency_pair_in_query(&query) {
        if !yahoo_results.iter().any(|r| r.symbol == symbol) {
            yahoo_results.insert(
                0,
                SearchItem {
                    name: Some(format!("{}/{} exchange rate", &symbol[..3], &symbol[3..6])),
                    symbol,
                    exchange: Some("CCY".to_string()),
                    asset_type: Some("CURRENCY".to_string()),
                    score: None,
                },
            );
        }
    }

    // FRED search — macro series discovery.
    // Live API if key available (800K+ series), else hardcoded catalog.
    // Preserve FRED's native ordering. Don't stuff popularity into score.
    let mut fred_results = search_fred_live_or_catalog(&query).await;

    // Suppress weak FRED matches on common-noun ambiguous queries when Yahoo dominates.
    // FRED's search_rank misfires on words like "apple" → returns bananas/avocados/orange juice
    // commodity series while Yahoo correctly surfaces AAPL with a high score.
    const COMMON_NOUN_AMBIGUOUS: &[&str] = &[
        "apple", "orange", "peach", "cotton", "sugar", "butter", "lemon", "berry", "wheat", "corn",
        "rice", "salt",
        // Commodity nouns: Yahoo correctly surfaces the equity ETF (GLD, SLV,
        // CPER, BITO) while FRED returns commodity-pricing series with high
        // search_rank. Suppress FRED when Yahoo dominates.
        "gold", "silver", "copper", "bitcoin", "ether",
    ];
    let q_lower = query.to_ascii_lowercase();
    let is_ambiguous = COMMON_NOUN_AMBIGUOUS.contains(&q_lower.as_str());
    let yahoo_top_score = yahoo_results.first().and_then(|r| r.score).unwrap_or(0.0);
    let mut suppressed_fred_count = 0usize;
    if is_ambiguous && yahoo_top_score > 25_000.0 {
        suppressed_fred_count = fred_results.len();
        fred_results.clear();
    }

    // Route by intent.
    let preferred_provider = determine_preferred_provider(&query, &yahoo_results, &fred_results);

    // decision_trace carries only meaningful routing decisions (suppressions, overrides).
    // latency_ms used to be emitted on every response — it was debug noise, removed.
    let mut decision_trace: Vec<String> = Vec::new();
    if let Some(problem) = yahoo_problem {
        decision_trace.push(format!(
            "yahoo_search_failed after 3 attempts ({problem}): an empty yahoo_results does not mean the instrument does not exist"
        ));
    }
    if suppressed_fred_count > 0 {
        decision_trace.push(format!(
            "suppressed_fred_results={} reason=common_noun_ambiguous yahoo_top_score={:.0}",
            suppressed_fred_count, yahoo_top_score
        ));
    }

    Ok(SearchResponse {
        query,
        generated_at,
        schema_version: "finance.search.v3".to_string(),
        preferred_provider,
        yahoo_results,
        fred_results,
        decision_trace,
    })
}

/// The Yahoo symbol when a query names a currency pair: two codes ("USD VND
/// exchange rate"), or a currency by name ("vietnam dong"), quoted per dollar.
fn currency_pair_in_query(query: &str) -> Option<String> {
    use crate::finance::timeseries::{currency_pair_symbol, is_currency_code};
    const NAMES: &[(&str, &str)] = &[
        ("dong", "VND"), ("rupiah", "IDR"), ("rupee", "INR"), ("baht", "THB"),
        ("ringgit", "MYR"), ("won", "KRW"), ("yuan", "CNY"), ("renminbi", "CNY"),
        ("rand", "ZAR"), ("lira", "TRY"), ("zloty", "PLN"), ("forint", "HUF"),
        ("koruna", "CZK"), ("shekel", "ILS"), ("naira", "NGN"), ("hryvnia", "UAH"),
        ("yen", "JPY"), ("taka", "BDT"), ("tenge", "KZT"),
    ];
    let words: Vec<String> = query
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    if let Some(pair) = words.iter().find_map(|w| currency_pair_symbol(w)) {
        return Some(pair);
    }
    let codes: Vec<&String> = words.iter().filter(|w| is_currency_code(w)).collect();
    if let [base, quote, ..] = codes.as_slice() {
        return currency_pair_symbol(&format!("{base}{quote}"));
    }
    // A name alone can be a company too ("Rand Capital"), so it needs company.
    let about_currency = words.iter().any(|w| {
        matches!(
            w.as_str(),
            "USD" | "DOLLAR" | "CURRENCY" | "FX" | "FOREX" | "EXCHANGE" | "VIETNAM" | "VIETNAMESE"
                | "INDONESIAN" | "INDIAN" | "THAI" | "MALAYSIAN" | "KOREAN" | "CHINESE"
                | "AFRICAN" | "TURKISH" | "POLISH" | "HUNGARIAN" | "CZECH" | "ISRAELI"
                | "NIGERIAN" | "UKRAINIAN" | "JAPANESE"
        )
    });
    NAMES
        .iter()
        .find(|(name, _)| words.iter().any(|w| w.eq_ignore_ascii_case(name)))
        .filter(|_| about_currency)
        .map(|(_, code)| format!("USD{code}=X"))
}

#[cfg(test)]
mod currency_tests {
    use super::currency_pair_in_query;

    #[test]
    fn a_currency_question_finds_its_pair() {
        for q in ["USD VND exchange rate", "vietnam dong", "usd/vnd", "USDVND"] {
            assert_eq!(currency_pair_in_query(q).as_deref(), Some("USDVND=X"), "{q}");
        }
        for q in ["Rand Capital", "apple", "try again", "google stock"] {
            assert_eq!(currency_pair_in_query(q), None, "{q}");
        }
    }
}

/// Determine which provider is most relevant for this query.
fn determine_preferred_provider(query: &str, yahoo: &[SearchItem], fred: &[SearchItem]) -> String {
    let raw = query.trim();
    let q = raw.to_ascii_lowercase();

    if raw.is_empty() {
        return "yahoo".to_string();
    }

    // Explicit macro intent → fred
    const FRED_TERMS: &[&str] = &[
        "inflation",
        "cpi",
        "pce",
        "ppi",
        "gdp",
        "unemployment",
        "employment",
        "payroll",
        "jobs",
        "labor",
        "mortgage rate",
        "yield",
        "treasury",
        "fed fund",
        "federal funds",
        "recession",
        "sentiment",
        "consumer confidence",
        "housing starts",
        "claims",
        "delinquency",
        "money supply",
        "m2",
        "balance sheet",
        "debt to gdp",
    ];
    if FRED_TERMS.iter().any(|term| q.contains(term)) {
        return "fred".to_string();
    }

    // Explicit instrument intent → yahoo
    const YAHOO_TERMS: &[&str] = &[
        "stock", "stocks", "share", "shares", "etf", "etfs", "option", "options", "future",
        "futures", "earnings", "dividend", "ipo",
    ];
    if YAHOO_TERMS.iter().any(|term| q.contains(term)) {
        return "yahoo".to_string();
    }

    // Ticker-like input (short, uppercase, no spaces) → yahoo
    let symbol_charset = raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '^' | '-' | '=' | ':'));
    let all_caps_like = raw.chars().all(|c| !c.is_ascii_lowercase());
    let short_alpha = raw.len() <= 5 && raw.chars().all(|c| c.is_ascii_alphabetic());
    let ticker_like = !raw.contains(' ') && symbol_charset && (all_caps_like || short_alpha);
    if ticker_like {
        return "yahoo".to_string();
    }

    // Multi-word query with FRED results → fred
    if raw.contains(' ') && !fred.is_empty() {
        return "fred".to_string();
    }

    // Default: whichever has results
    if !yahoo.is_empty() && fred.is_empty() {
        "yahoo".to_string()
    } else if yahoo.is_empty() && !fred.is_empty() {
        "fred".to_string()
    } else {
        "both".to_string()
    }
}

/// Search FRED series. Tries the live API first (if FRED_API_KEY is available),
/// falls back to the hardcoded catalog. Live search covers 800K+ series vs 60 hardcoded.
async fn search_fred_live_or_catalog(query: &str) -> Vec<SearchItem> {
    if let Ok(api_key) = crate::finance::credentials::resolve_fred_api_key() {
        if let Ok(results) = search_fred_api(query, &api_key).await {
            if !results.is_empty() {
                return results;
            }
        }
    }
    search_fred_catalog(query)
}

/// Search FRED via fred/series/search API. Preserves FRED's search ordering.
async fn search_fred_api(query: &str, api_key: &str) -> Result<Vec<SearchItem>> {
    let client = &*crate::finance::shared_client::GENERAL;
    let url = format!(
        "https://api.stlouisfed.org/fred/series/search?search_text={}&api_key={}&file_type=json&limit=20&order_by=search_rank&sort_order=desc",
        urlencoding::encode(query),
        api_key,
    );

    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| Error::Provider(format!("fred search failed: {e}")))?;

    if !resp.status().is_success() {
        return Ok(Vec::new());
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| Error::Provider(format!("fred search parse failed: {e}")))?;

    let series = body
        .get("seriess")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut items = Vec::new();
    for s in &series {
        let id = s
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = s
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let freq = s
            .get("frequency_short")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let units = s.get("units_short").and_then(|v| v.as_str()).unwrap_or("");
        let sa = s
            .get("seasonal_adjustment_short")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if id.is_empty() {
            continue;
        }

        // Build descriptive name with metadata inline
        let name = if !freq.is_empty() || !units.is_empty() {
            format!("{} [{} {} {}]", title, freq, units, sa)
                .trim_end()
                .to_string()
        } else {
            title
        };

        items.push(SearchItem {
            symbol: id,
            name: Some(name),
            exchange: Some("FRED".to_string()),
            asset_type: Some("MACRO".to_string()),
            score: None, // preserve FRED's native search_rank ordering, don't fake a score
        });
    }

    Ok(items)
}

/// Hardcoded FRED catalog fallback — works without API key.
fn search_fred_catalog(query: &str) -> Vec<SearchItem> {
    static FRED_CATALOG: &[(&str, &str)] = &[
        ("UMCSENT", "University of Michigan Consumer Sentiment"),
        ("MICH", "University of Michigan Inflation Expectation"),
        ("UNRATE", "Unemployment Rate"),
        ("PAYEMS", "All Employees, Total Nonfarm"),
        ("CPIAUCSL", "Consumer Price Index for All Urban Consumers"),
        ("CPILFESL", "Core CPI (Less Food and Energy)"),
        ("PCEPILFE", "Core PCE (Fed's 2% target measure)"),
        ("GDP", "Gross Domestic Product"),
        ("GDPC1", "Real Gross Domestic Product"),
        ("FEDFUNDS", "Federal Funds Effective Rate"),
        ("DFF", "Federal Funds Effective Rate (Daily)"),
        ("T10Y2Y", "10-Year Minus 2-Year Spread"),
        ("T10Y3M", "10-Year Minus 3-Month Spread"),
        ("DGS2", "2-Year Treasury Rate"),
        ("DGS10", "10-Year Treasury Rate"),
        ("DGS30", "30-Year Treasury Rate"),
        ("WALCL", "Fed Total Assets (Balance Sheet)"),
        ("WTREGEN", "Treasury General Account (TGA)"),
        ("RRPONTSYD", "Overnight Reverse Repo (RRP)"),
        ("MORTGAGE30US", "30-Year Mortgage Rate"),
        ("DCOILWTICO", "WTI Crude Oil Price"),
        ("DCOILBRENTEU", "Brent Crude Oil Price"),
        ("GOLDAMGBD228NLBM", "Gold Price (London Fix)"),
        ("VIXCLS", "VIX"),
        ("SP500", "S&P 500"),
        ("DTWEXBGS", "Trade-Weighted Dollar Index"),
        ("CSUSHPINSA", "Case-Shiller Home Price Index"),
        ("HOUST", "Housing Starts"),
        ("RSAFS", "Advance Retail Sales"),
        ("INDPRO", "Industrial Production"),
        ("M2SL", "M2 Money Supply"),
        ("ICSA", "Initial Jobless Claims"),
        ("JTSJOL", "JOLTS Job Openings"),
        ("BAMLH0A0HYM2", "High Yield Credit Spread"),
        ("BAMLC0A0CM", "Investment Grade Credit Spread"),
        ("STLFSI4", "St. Louis Financial Stress Index"),
        ("SAHMREALTIME", "Sahm Rule Recession Indicator"),
        ("USREC", "NBER Recession Indicator"),
    ];

    let q = query.to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();

    FRED_CATALOG
        .iter()
        .filter(|(id, name)| {
            let id_lower = id.to_lowercase();
            let name_lower = name.to_lowercase();
            words
                .iter()
                .all(|w| id_lower.contains(w) || name_lower.contains(w))
        })
        .map(|(id, name)| SearchItem {
            symbol: id.to_string(),
            name: Some(name.to_string()),
            exchange: Some("FRED".to_string()),
            asset_type: Some("MACRO".to_string()),
            score: None,
        })
        .collect()
}
