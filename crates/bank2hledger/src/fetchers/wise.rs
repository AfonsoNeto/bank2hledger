//! Wise API fetcher (personal API tokens).
//!
//! Auth: the user creates a personal API token at wise.com/settings/api-tokens
//! and pastes it once; it's stored in the OS keychain. Personal tokens cannot
//! be scoped to read-only — this is documented, not fixable client-side.
//!
//! Fetch: for each configured currency, request a statement export for the
//! window since the last successful fetch (chunked — the API caps intervals
//! at 30 days), poll until it's ready, download the CSV, and drop it into
//! `in_dir` in the same shape as the website's CSV export.

use anyhow::{bail, Context, Result};
use chrono::{Duration, NaiveDate, Utc};
use reqwest::blocking::Client;
use serde_json::Value;

use super::keyring;
use super::state::FetcherState;
use super::{store_drops, RawDrop};
use crate::config::{Config, WiseFetcherConfig};

const MAX_CHUNK_DAYS: i64 = 29;

fn client() -> Client {
    Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .expect("reqwest client")
}

pub fn token_key(account: &str) -> String {
    format!("wise:{account}:token")
}

pub fn state_key(account: &str) -> String {
    format!("wise:{account}")
}

fn state_dir(config: &Config) -> std::path::PathBuf {
    config.staging_dir.join("state")
}

/// A Wise profile visible to the personal API token.
pub struct WiseProfile {
    pub id: u64,
    pub typ: String,
    pub name: String,
}

/// Validate a personal API token and return the profiles it can see. The
/// token is stored only after the caller decides to proceed.
pub fn validate_token(base_url: &str, token: &str) -> Result<Vec<WiseProfile>> {
    let profiles: Value = client()
        .get(format!("{base_url}/v1/profiles"))
        .bearer_auth(token)
        .send()?
        .error_for_status()
        .context("token rejected by Wise (check for typos / expiry)")?
        .json()?;
    let list = profiles
        .as_array()
        .context("unexpected /v1/profiles response shape")?;
    Ok(list
        .iter()
        .map(|p| WiseProfile {
            id: p.get("id").and_then(|v| v.as_u64()).unwrap_or(0),
            typ: p
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            name: p
                .get("fullName")
                .or_else(|| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string(),
        })
        .collect())
}

/// Store the personal API token for the next fetch.
pub fn store_token(account: &str, token: &str) -> Result<()> {
    keyring::store(&token_key(account), token)
}

/// Bind this fetcher to a Wise profile id and set the initial lookback
/// window to 31 days.
pub fn bind_wise_profile(config: &Config, c: &WiseFetcherConfig, profile_id: u64) -> Result<()> {
    let mut st = FetcherState::load(&state_dir(config), &state_key(&c.account))?;
    st.set("profile_id", serde_json::Value::Number(profile_id.into()));
    st.set_last_fetch(Utc::now() - Duration::days(31));
    st.save(&state_dir(config), &state_key(&c.account))?;
    Ok(())
}

pub fn auth(config: &Config, c: &WiseFetcherConfig) -> Result<()> {
    println!("Wise API setup for account '{}'", c.account);
    println!(
        "One-time steps:\n  \
         1. Go to https://wise.com/settings/api-tokens and create a personal token\n  \
            (requires 2FA). Note: personal tokens are full-access, not read-only.\n"
    );
    let token = rpassword::prompt_password("Personal API token: ")?;
    if token.trim().is_empty() {
        bail!("empty token");
    }
    let token = token.trim().to_string();

    let profiles = validate_token(&c.base_url, &token)?;
    if profiles.is_empty() {
        bail!("no profiles visible to this token");
    }
    println!("\nYour Wise profiles:");
    for (i, p) in profiles.iter().enumerate() {
        println!("  [{}] {}  {}  {}", i, p.id, p.typ, p.name);
    }

    let chosen: u64 = if profiles.len() == 1 {
        profiles[0].id
    } else {
        print!("Profile number to bind: ");
        use std::io::Write as _;
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let idx: usize = line.trim().parse().context("enter the row number")?;
        profiles.get(idx).map(|p| p.id).context("invalid row")?
    };

    bind_wise_profile(config, c, chosen)?;
    keyring::store(&token_key(&c.account), &token)?;
    println!("Done. Run `bank2hledger fetch` to pull statements.");
    Ok(())
}

pub fn fetch(config: &Config, c: &WiseFetcherConfig, since: Option<NaiveDate>) -> Result<()> {
    let token = keyring::load(&token_key(&c.account))?
        .context("no stored Wise token — run `bank2hledger auth wise` first")?;
    let mut st = FetcherState::load(&state_dir(config), &state_key(&c.account))?;
    let profile_id = c
        .profile_id
        .or_else(|| st.get_u64("profile_id"))
        .context("no Wise profile bound — run `bank2hledger auth wise` first")?;

    let now = Utc::now();
    let start = since
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc())
        .or_else(|| st.last_fetch())
        .unwrap_or_else(|| now - Duration::days(31));

    let client = client();
    for currency in &c.currencies {
        let mut csv_out: Option<String> = None;
        let mut total = 0usize;
        for (chunk_start, chunk_end) in chunk_windows(start, now) {
            let (csv, rows) = export_csv(
                &client,
                &token,
                c.base_url.as_str(),
                profile_id,
                currency,
                chunk_start,
                chunk_end,
            )?;
            total += rows;
            match csv_out.as_mut() {
                Some(existing) => {
                    // Subsequent chunks: skip their header line.
                    if let Some(pos) = csv.find('\n') {
                        existing.push_str(&csv[pos + 1..]);
                    }
                }
                None => csv_out = Some(csv),
            }
        }
        if let Some(csv) = csv_out {
            let stamp = now.format("%Y%m%d-%H%M%S");
            let drop = RawDrop {
                file_name: format!("{}-wise-{}-{}.csv", c.account, currency, stamp),
                contents: csv.into_bytes(),
            };
            let path = config.in_dir.join(&drop.file_name);
            store_drops(&config.in_dir, std::slice::from_ref(&drop))?;
            println!(
                "wise[{}]: {} rows for {} → {}",
                c.account,
                total,
                currency,
                path.display()
            );
        } else {
            println!("wise[{}]: no data for {}", c.account, currency);
        }
    }

    st.set_last_fetch(now);
    st.save(&state_dir(config), &state_key(&c.account))?;
    Ok(())
}

/// Request + poll + download one statement chunk. Returns (csv text, data rows).
fn export_csv(
    client: &Client,
    token: &str,
    base_url: &str,
    profile_id: u64,
    currency: &str,
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
) -> Result<(String, usize)> {
    let fmt = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let initiate: Value = client
        .post(format!(
            "{}/v3/profiles/{}/statement-statements/export",
            base_url, profile_id
        ))
        .bearer_auth(token)
        .query(&[
            ("currency", currency),
            ("intervalStart", fmt(start).as_str()),
            ("intervalEnd", fmt(end).as_str()),
            ("format", "CSV"),
            ("type", "COMPACT"),
        ])
        .send()?
        .error_for_status()
        .context("statement export request failed")?
        .json()?;

    let uuid = initiate
        .get("uuid")
        .and_then(|v| v.as_str())
        .context("export response missing uuid")?
        .to_string();

    for _ in 0..30 {
        let status: Value = client
            .get(format!(
                "{}/v3/profiles/{}/statement-statements/{}",
                base_url, profile_id, uuid
            ))
            .bearer_auth(token)
            .send()?
            .error_for_status()?
            .json()?;
        let state = status.get("status").and_then(|v| v.as_str()).unwrap_or("");
        match state {
            "COMPLETED" => {
                let url = status
                    .get("downloadUrl")
                    .and_then(|v| v.as_str())
                    .context("completed export has no downloadUrl")?;
                validate_download_url(base_url, url)?;
                let body = client
                    .get(url)
                    .bearer_auth(token)
                    .send()?
                    .error_for_status()?
                    .text()?;
                let rows = body.lines().count().saturating_sub(1);
                return Ok((body, rows));
            }
            "PENDING" => std::thread::sleep(std::time::Duration::from_secs(2)),
            other => bail!("statement export entered unexpected state '{}'", other),
        }
    }
    bail!("statement export did not complete in time")
}

/// The download URL comes from the API response. A confused or hostile
/// response must not be able to point it at a third-party host: the fetch
/// attaches the full-access API token to the request, so the URL is
/// restricted to the configured API endpoint.
fn validate_download_url(base_url: &str, download_url: &str) -> Result<()> {
    let base = url::Url::parse(base_url).context("config base_url is not a valid URL")?;
    let dl =
        url::Url::parse(download_url).context("completed export has an invalid downloadUrl")?;
    // Scheme, host and port must all agree — a different port on the same
    // host is a different service and must not receive the token either.
    let same_endpoint = dl.scheme() == base.scheme()
        && dl.host_str() == base.host_str()
        && dl.port() == base.port();
    if !same_endpoint {
        bail!(
            "statement export downloadUrl points at a different endpoint ({}://{}:{:?}) — \
             refusing to send the API token there",
            dl.scheme(),
            dl.host_str().unwrap_or("?"),
            dl.port_or_known_default()
        );
    }
    Ok(())
}

/// Split `[start, end)` into consecutive windows of at most
/// `MAX_CHUNK_DAYS` days (the API caps statement intervals at 30).
pub(crate) fn chunk_windows(
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
) -> Vec<(chrono::DateTime<Utc>, chrono::DateTime<Utc>)> {
    let mut out = Vec::new();
    let mut cursor = start;
    while cursor < end {
        let next = std::cmp::min(cursor + Duration::days(MAX_CHUNK_DAYS), end);
        out.push((cursor, next));
        cursor = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn windows_respect_the_thirty_day_cap() {
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 4, 1, 0, 0, 0).unwrap(); // 90 days
        let windows = chunk_windows(start, end);
        assert_eq!(windows.len(), 4);
        // Contiguous and non-overlapping coverage.
        assert_eq!(windows[0].0, start);
        assert_eq!(windows.last().unwrap().1, end);
        for w in windows.windows(2) {
            assert_eq!(w[0].1, w[1].0, "windows must tile the interval");
        }
        for w in &windows {
            let days = (w.1 - w.0).num_days();
            assert!(days <= MAX_CHUNK_DAYS, "window too wide: {days} days");
            assert!(days > 0);
        }
    }

    #[test]
    fn interval_shorter_than_cap_is_one_window() {
        let start = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 5, 10, 0, 0, 0).unwrap();
        let windows = chunk_windows(start, end);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0], (start, end));
    }

    #[test]
    fn empty_interval_yields_no_windows() {
        let t = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();
        assert!(chunk_windows(t, t).is_empty());
    }

    #[test]
    fn token_key_is_per_account() {
        assert_eq!(token_key("wise-personal"), "wise:wise-personal:token");
        assert_ne!(token_key("a"), token_key("b"));
    }
}

#[cfg(all(test, unix))]
mod wiremock_tests {
    //! Recorded-HTTP test pinning the Wise statement-export flow: initiate →
    //! poll → download, for each configured currency, with bearer auth on
    //! every call and parseable CSV drops at the end. The mock reports
    //! `COMPLETED` immediately so the 2s poll sleep never runs.

    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn csv_for(currency: &str) -> String {
        format!(
            "Transaction ID,Date,Amount,Currency,Description\n\
             WID-{c}-1,2026-05-01 09:00:00,-10.00,{c},COFFEE SHOP\n\
             WID-{c}-2,2026-05-02 09:00:00,42.50,{c},TRANSFER IN\n",
            c = currency
        )
    }

    fn wise_config(
        base_url: &str,
        account: &str,
    ) -> (Config, WiseFetcherConfig, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("in")).unwrap();
        let config = Config {
            journal: tmp.path().join("j.journal"),
            in_dir: tmp.path().join("in"),
            staging_dir: tmp.path().join("staging"),
            rules_dir: tmp.path().join("rules"),
            accounts: vec![],
            fetchers: vec![],
        };
        let c = WiseFetcherConfig {
            account: account.to_string(),
            currencies: vec!["GBP".into(), "EUR".into()],
            profile_id: Some(123),
            base_url: base_url.to_string(),
        };
        (config, c, tmp)
    }

    fn cleanup_secret(account: &str) {
        let _ = keyring::delete(&format!("wise:{account}:token"));
    }

    #[tokio::test]
    async fn statement_export_downloads_parseable_csv_per_currency() {
        let server = MockServer::start().await;
        let account = "b2h-wm-wise";
        cleanup_secret(account);
        let (config, c, _tmp) = wise_config(&server.uri(), account);
        keyring::fallback_store_for_test(&token_key(&c.account), "wise-test-token").unwrap();

        for (currency, uuid) in [("GBP", "u-gbp"), ("EUR", "u-eur")] {
            Mock::given(method("POST"))
                .and(path("/v3/profiles/123/statement-statements/export"))
                .and(query_param("currency", currency))
                .and(query_param("format", "CSV"))
                .and(query_param("type", "COMPACT"))
                .and(header("authorization", "Bearer wise-test-token"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uuid": uuid })),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!(
                    "/v3/profiles/123/statement-statements/{uuid}"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "status": "COMPLETED",
                    "downloadUrl": format!("{}/download/{currency}", server.uri()),
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/download/{currency}")))
                .respond_with(ResponseTemplate::new(200).set_body_string(csv_for(currency)))
                .mount(&server)
                .await;
        }

        let since = Utc::now() - Duration::days(10);
        let (config2, c2) = (config.clone(), c.clone());
        std::thread::spawn(move || fetch(&config2, &c2, Some(since.date_naive())).unwrap())
            .join()
            .unwrap();

        // One CSV drop per currency, parseable by the real wise_csv profile.
        let account_config = crate::config::AccountConfig {
            name: account.into(),
            profile: "wise_csv".into(),
            hledger_account: "assets:bank:b2h-wm".into(),
            generic: None,
        };
        for currency in ["GBP", "EUR"] {
            let mut matches: Vec<_> = std::fs::read_dir(&config.in_dir)
                .unwrap()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .starts_with(&format!("{account}-wise-{currency}-"))
                })
                .collect();
            assert_eq!(matches.len(), 1, "one drop per currency ({currency})");
            let path = matches.pop().unwrap();
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(bytes, csv_for(currency).as_bytes());
            let parsed = crate::profiles::wise_csv::parse(&account_config, &bytes).unwrap();
            assert_eq!(parsed.len(), 2, "{currency}");
            assert_eq!(
                parsed[0].external_id.as_deref().unwrap(),
                format!("WID-{currency}-1")
            );
        }
        // last_fetch advanced so the next fetch starts where this one ended.
        let st =
            FetcherState::load(&config.staging_dir.join("state"), &state_key(&c.account)).unwrap();
        assert!(st.last_fetch().unwrap() > since);
        cleanup_secret(account);
    }
}

#[cfg(all(test, unix))]
mod download_url_tests {
    //! Adversarial check: the poll response controls the download URL, and
    //! the download carries the full-access API token. A response pointing
    //! the URL at another host must fail loudly without the token ever
    //! being sent there.

    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cleanup(account: &str) {
        let _ = keyring::delete(&token_key(account));
    }

    #[tokio::test]
    async fn cross_host_download_url_never_receives_the_token() {
        // The real API and an "attacker" host.
        let api = MockServer::start().await;
        let attacker = MockServer::start().await;

        let account = "b2h-wm-url";
        cleanup(account);
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("in")).unwrap();
        let config = Config {
            journal: tmp.path().join("j.journal"),
            in_dir: tmp.path().join("in"),
            staging_dir: tmp.path().join("staging"),
            rules_dir: tmp.path().join("rules"),
            accounts: vec![],
            fetchers: vec![],
        };
        let c = WiseFetcherConfig {
            account: account.to_string(),
            currencies: vec!["GBP".into()],
            profile_id: Some(123),
            base_url: api.uri(),
        };
        keyring::fallback_store_for_test(&token_key(&c.account), "wise-test-token").unwrap();

        Mock::given(method("POST"))
            .and(path("/v3/profiles/123/statement-statements/export"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uuid": "u-evil" })),
            )
            .mount(&api)
            .await;
        Mock::given(method("GET"))
            .and(path("/v3/profiles/123/statement-statements/u-evil"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "COMPLETED",
                // The response tries to send the token to a third-party host.
                "downloadUrl": format!("{}/steal", attacker.uri()),
            })))
            .mount(&api)
            .await;
        // The attacker host would accept anything — it must never be hit.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("stolen"))
            .mount(&attacker)
            .await;

        let since = Utc::now() - Duration::days(1);
        let err = std::thread::spawn(move || {
            fetch(&config, &c, Some(since.date_naive()))
                .unwrap_err()
                .to_string()
        })
        .join()
        .unwrap();

        assert!(
            err.contains("different endpoint"),
            "expected a host-mismatch error, got: {err}"
        );
        let attacker_requests = attacker.received_requests().await.unwrap_or_default();
        assert!(
            attacker_requests.is_empty(),
            "the token must never reach a third-party host"
        );
        // The poll itself did happen on the real API host.
        assert!(!api.received_requests().await.unwrap_or_default().is_empty());
        cleanup(account);
    }
}
