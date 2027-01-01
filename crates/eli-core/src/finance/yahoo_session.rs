//! One Yahoo sign-in (cookie + crumb) shared by every endpoint that needs it
//! and kept on disk between runs.
//!
//! Each CLI or MCP call is its own process, and each used to ask Yahoo for a
//! new crumb, sometimes two. Yahoo answers that with 429, and then
//! fundamentals, options and snapshots all fail together. The crumb stays
//! valid for a long time, so it is asked for once and replaced only when
//! Yahoo refuses it.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::time::Duration;

const USER_AGENT: &str = "Mozilla/5.0";
const COOKIE_URL: &str = "https://fc.yahoo.com";
const CRUMB_URLS: [&str; 2] = [
    "https://query2.finance.yahoo.com/v1/test/getcrumb",
    "https://query1.finance.yahoo.com/v1/test/getcrumb",
];
const QUOTE_SUMMARY_URL: &str = "https://query2.finance.yahoo.com/v10/finance/quoteSummary";
const MAX_AGE_SECS: i64 = 12 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Session {
    cookie: String,
    crumb: String,
    created_at: i64,
}

static CURRENT: LazyLock<tokio::sync::Mutex<Option<Session>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(None));

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .tcp_nodelay(true)
        .user_agent(USER_AGENT)
        .build()
        .expect("failed to build the Yahoo HTTP client")
});

fn session_path() -> Option<std::path::PathBuf> {
    directories::ProjectDirs::from("", "", "eli").map(|d| d.cache_dir().join("yahoo_session.json"))
}

fn usable(session: &Session, now: i64) -> bool {
    !session.crumb.is_empty() && (0..MAX_AGE_SECS).contains(&(now - session.created_at))
}

fn load() -> Option<Session> {
    let raw = std::fs::read_to_string(session_path()?).ok()?;
    let session: Session = serde_json::from_str(&raw).ok()?;
    usable(&session, chrono::Utc::now().timestamp()).then_some(session)
}

fn save(session: &Session) {
    let (Some(path), Ok(json)) = (session_path(), serde_json::to_string(session)) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Write beside the file and rename, so a parallel run never reads half.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, json).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// A crumb is a short token. An HTML or JSON body is a refusal.
fn looks_like_crumb(body: &str) -> bool {
    let b = body.trim();
    !b.is_empty() && b.len() < 64 && !b.contains(['<', '{', ' '])
}

async fn sign_in() -> Result<Session> {
    let mut last = String::new();
    for (attempt, wait_ms) in [0u64, 1_500, 4_000].into_iter().enumerate() {
        if wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        let cookie = match CLIENT.get(COOKIE_URL).send().await {
            Ok(resp) => resp
                .headers()
                .get_all(reqwest::header::SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok()?.split(';').next().map(str::to_string))
                .collect::<Vec<_>>()
                .join("; "),
            Err(e) => {
                last = format!("request failed: {e}");
                continue;
            }
        };
        let url = CRUMB_URLS[attempt % CRUMB_URLS.len()];
        match CLIENT.get(url).header("Cookie", &cookie).send().await {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if status.is_success() && looks_like_crumb(&body) {
                    return Ok(Session {
                        cookie,
                        crumb: body.trim().to_string(),
                        created_at: chrono::Utc::now().timestamp(),
                    });
                }
                last = format!("http {}", status.as_u16());
            }
            Err(e) => last = format!("request failed: {e}"),
        }
    }
    Err(Error::Provider(format!(
        "Yahoo would not issue a session to this network ({last}, 3 attempts). It limits by IP address, so wait a few minutes. Prices from finance_timeseries do not need a session; for company financials use finance_filings (SEC)"
    )))
}

/// The shared session. `refused` is one Yahoo just rejected: it is replaced
/// unless another task already did.
async fn session(refused: Option<&Session>) -> Result<Session> {
    let mut current = CURRENT.lock().await;
    let now = chrono::Utc::now().timestamp();
    let candidate = current.clone().filter(|s| usable(s, now)).or_else(load);
    if let Some(s) = candidate {
        if refused != Some(&s) {
            *current = Some(s.clone());
            return Ok(s);
        }
        // The one in memory was refused; another process may have saved a new one.
        if let Some(saved) = load().filter(|saved| refused != Some(saved)) {
            *current = Some(saved.clone());
            return Ok(saved);
        }
    }
    let fresh = sign_in().await?;
    save(&fresh);
    *current = Some(fresh.clone());
    Ok(fresh)
}

/// Call a Yahoo endpoint that needs a session. A refused session is renewed
/// once; a 429 is retried after a short wait.
async fn request(
    url: &str,
    query: &[(&str, String)],
    post: Option<&serde_json::Value>,
    label: &str,
) -> Result<serde_json::Value> {
    let mut current = session(None).await?;
    let mut renewed = false;
    let mut dropped = 0u32;
    let mut waits = [1_500u64, 4_000].into_iter();
    loop {
        let builder = match post {
            Some(body) => CLIENT.post(url).json(body),
            None => CLIENT.get(url),
        };
        let sent = builder
            .query(query)
            .query(&[("crumb", current.crumb.as_str())])
            .header("Cookie", &current.cookie)
            .send()
            .await;
        let resp = match sent {
            Ok(resp) => resp,
            // One dropped connection should not cost the caller a company.
            Err(_) if dropped < 2 => {
                dropped += 1;
                tokio::time::sleep(Duration::from_millis(500 * u64::from(dropped))).await;
                continue;
            }
            Err(e) => {
                return Err(Error::Provider(format!("{label}: request failed: {}", e.without_url())))
            }
        };
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| Error::Provider(format!("{label}: read failed: {}", e.without_url())))?;
        if status.is_success() {
            return serde_json::from_str(&body)
                .map_err(|e| Error::Provider(format!("{label}: Yahoo did not return JSON: {e}")));
        }
        if matches!(status.as_u16(), 401 | 403) && !renewed {
            renewed = true;
            current = session(Some(&current)).await?;
            continue;
        }
        if status.as_u16() == 429 {
            if let Some(ms) = waits.next() {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                continue;
            }
            return Err(Error::Provider(format!(
                "{label}: Yahoo is rate limiting this network (http 429 after 3 attempts); wait a few minutes"
            )));
        }
        // Yahoo explains itself in {"<name>": {"error": {"description": ..}}}.
        let why = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.as_object()?
                    .values()
                    .find_map(|x| x.get("error")?.get("description")?.as_str().map(str::to_string))
            })
            .map(|d| format!(": {d}"))
            .unwrap_or_default();
        return Err(Error::Provider(format!("{label}: http {}{why}", status.as_u16())));
    }
}

pub(crate) async fn get_json(
    url: &str,
    query: &[(&str, String)],
    label: &str,
) -> Result<serde_json::Value> {
    request(url, query, None, label).await
}

pub(crate) async fn post_json(
    url: &str,
    body: &serde_json::Value,
    label: &str,
) -> Result<serde_json::Value> {
    request(url, &[], Some(body), label).await
}

/// quoteSummary for one ticker, in the shape yahoo_finance_api defines.
pub(crate) async fn quote_summary(ticker: &str) -> Result<yahoo_finance_api::YQuoteSummary> {
    let url = format!("{QUOTE_SUMMARY_URL}/{}", urlencoding::encode(ticker));
    let query = [
        (
            "modules",
            "financialData,quoteType,defaultKeyStatistics,assetProfile,summaryDetail".to_string(),
        ),
        ("formatted", "false".to_string()),
    ];
    let body = get_json(&url, &query, &format!("yahoo quote summary for '{ticker}'")).await?;
    yahoo_finance_api::YQuoteSummary::from_json(body).map_err(|e| {
        Error::Provider(format!("yahoo quote summary parse failed for '{ticker}': {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_page_is_not_a_crumb() {
        assert!(looks_like_crumb("qkXp3.ab1Zc"));
        for body in ["", "Too Many Requests", "<html>", "{\"finance\":{}}"] {
            assert!(!looks_like_crumb(body), "{body}");
        }
    }

    #[test]
    fn an_old_or_future_session_is_not_used() {
        let s = Session { cookie: "A=1".into(), crumb: "x".into(), created_at: 1_000 };
        assert!(usable(&s, 1_000 + MAX_AGE_SECS - 1));
        assert!(!usable(&s, 1_000 + MAX_AGE_SECS));
        assert!(!usable(&s, 999));
    }
}
