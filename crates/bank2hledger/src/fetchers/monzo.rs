//! Monzo API fetcher.
//!
//! Auth: OAuth2 confidential client (user registers one at
//! developers.monzo.com with redirect URL `http://localhost:<port>`).
//! `bank2hledger auth monzo` runs the browser flow, stores the client secret
//! and refresh token in the OS keychain, and lets the user pick which Monzo
//! account (personal/joint) this fetcher pulls.
//!
//! Fetch: refresh the access token (access tokens are never persisted), pull
//! `/transactions` with a `since` cursor, and write them out as a CSV in
//! exactly the Monzo app-export format so the `monzo_csv` profile can parse
//! it — the fetcher is a drop-in for a manual export.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use reqwest::blocking::Client;
use serde_json::Value;

use super::keyring;
use super::state::FetcherState;
use super::{store_drops, RawDrop};
use crate::config::{Config, MonzoFetcherConfig};

const REDIRECT_HOST: &str = "127.0.0.1";

fn client() -> Client {
    Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("reqwest client")
}

pub fn secret_key(account: &str) -> String {
    format!("monzo:{account}:client_secret")
}
pub fn refresh_key(account: &str) -> String {
    format!("monzo:{account}:refresh_token")
}
pub fn state_key(account: &str) -> String {
    format!("monzo:{account}")
}

/// How long `wait_for_code` waits for the browser callback before giving up.
const CALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// OAuth tokens from the authorization-code exchange. `refresh_token` is
/// present only for confidential clients.
pub struct MonzoTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

/// An open Monzo account visible to the token (closed accounts filtered out).
pub struct MonzoAccount {
    pub id: String,
    pub description: String,
    pub currency: String,
}

/// Resolve the OAuth client secret: store and use a newly provided one, or
/// fall back to the stored value. The CLI prompts for it; the GUI collects
/// it in a dialog and passes it here — either way storage is identical.
pub fn ensure_client_secret(c: &MonzoFetcherConfig, provided: Option<&str>) -> Result<String> {
    match provided.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) => {
            keyring::store(&secret_key(&c.account), secret)?;
            Ok(secret.to_string())
        }
        None => keyring::load(&secret_key(&c.account))?
            .context("no stored client secret — paste it once to store it"),
    }
}

/// Bind the loopback listener and build the authorization URL. The returned
/// state is the CSRF guard that `wait_for_code` validates.
pub fn begin_auth(c: &MonzoFetcherConfig) -> Result<(TcpListener, String, String)> {
    // The state parameter is the CSRF guard for the callback: it must be
    // unpredictable or a local attacker can complete the flow with their own
    // code. Fail closed if the OS randomness source is unavailable.
    let state = random_state()?;
    let listener = TcpListener::bind((REDIRECT_HOST, c.redirect_port)).with_context(|| {
        format!(
            "binding 127.0.0.1:{} — is another process using it?",
            c.redirect_port
        )
    })?;
    let redirect_uri = format!("http://localhost:{}", c.redirect_port);
    let auth_url = format!(
        "{}/?client_id={}&redirect_uri={}&response_type=code&state={}",
        c.auth_url,
        urlencode(&c.client_id),
        urlencode(&redirect_uri),
        urlencode(&state)
    );
    Ok((listener, state, auth_url))
}

/// Accept exactly one callback, validate the CSRF state, answer the browser,
/// and return the authorization code. Times out after five minutes instead
/// of waiting forever.
pub fn wait_for_code(listener: TcpListener, state: &str) -> Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + CALLBACK_TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    bail!(
                        "no OAuth callback within 5 minutes — restart the flow \
                         and approve the request in the browser"
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e.into()),
        }
    };
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let request = String::from_utf8_lossy(&buf[..n]).to_string();
    let code = extract_param(&request, "code")
        .context("callback did not contain ?code= — did you approve the request?")?;
    let returned_state = extract_param(&request, "state").unwrap_or_default();
    if returned_state != state {
        bail!("OAuth state mismatch — aborting (possible CSRF)");
    }
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
          <html><body><p>bank2hledger: authorized. You can close this window.</p></body></html>",
    );
    Ok(code)
}

/// Exchange the authorization code for access + refresh tokens.
pub fn exchange_code(
    c: &MonzoFetcherConfig,
    secret: &str,
    redirect_uri: &str,
    code: &str,
) -> Result<MonzoTokens> {
    let resp = client()
        .post(format!("{}/oauth2/token", c.base_url))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", c.client_id.as_str()),
            ("client_secret", secret),
            ("redirect_uri", redirect_uri),
            ("code", code),
        ])
        .send()?
        .error_for_status()
        .context("token exchange failed (check client_id/secret and redirect URL)")?;
    let tokens: Value = resp.json()?;
    Ok(MonzoTokens {
        access_token: tokens
            .get("access_token")
            .and_then(|v| v.as_str())
            .context("token response missing access_token")?
            .to_string(),
        refresh_token: tokens
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(String::from),
    })
}

/// Open accounts visible to the access token, in listing order.
pub fn list_monzo_accounts(base_url: &str, access: &str) -> Result<Vec<MonzoAccount>> {
    let accounts: Value = client()
        .get(format!("{base_url}/accounts"))
        .bearer_auth(access)
        .send()?
        .error_for_status()?
        .json()?;
    Ok(accounts
        .get("accounts")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter(|a| !a.get("closed").and_then(|v| v.as_bool()).unwrap_or(false))
                .filter_map(|a| {
                    Some(MonzoAccount {
                        id: a.get("id").and_then(|v| v.as_str())?.to_string(),
                        description: a
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string(),
                        currency: a
                            .get("currency")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Persist the refresh token for the next run (access tokens are never
/// stored).
pub fn store_refresh_token(account: &str, token: &str) -> Result<()> {
    keyring::store(&refresh_key(account), token)
}

/// Bind this fetcher to a Monzo account id and set the initial lookback
/// window to 31 days.
pub fn bind_monzo_account(config: &Config, c: &MonzoFetcherConfig, account_id: &str) -> Result<()> {
    let mut st = FetcherState::load(&state_dir(config), &state_key(&c.account))?;
    st.set(
        "monzo_account_id",
        serde_json::Value::String(account_id.to_string()),
    );
    st.set_last_fetch(Utc::now() - Duration::days(31));
    st.save(&state_dir(config), &state_key(&c.account))?;
    Ok(())
}

pub fn auth(config: &Config, c: &MonzoFetcherConfig) -> Result<()> {
    println!("Monzo OAuth setup for account '{}'", c.account);
    println!(
        "One-time steps (see docs/fetchers.md):\n  \
         1. Go to https://developers.monzo.com and create an OAuth client.\n  \
         2. Set its redirect URL to http://localhost:{}\n  \
         3. Paste the client id into [[fetchers]] client_id in your config.\n",
        c.redirect_port
    );

    let secret = rpassword::prompt_password("Client secret (empty = reuse stored): ")?;
    let secret = ensure_client_secret(
        c,
        Some(&secret)
            .filter(|s| !s.trim().is_empty())
            .map(String::as_str),
    )?;

    let (listener, state, auth_url) = begin_auth(c)?;
    let redirect_uri = format!("http://localhost:{}", c.redirect_port);
    println!("Opening browser for Monzo login…\n{}", auth_url);
    let _ = open::that_detached(&auth_url);

    let code = wait_for_code(listener, &state)?;
    let tokens = exchange_code(c, &secret, &redirect_uri, &code)?;
    let refresh = tokens.refresh_token.context(
        "Monzo did not return a refresh token; only confidential clients do — \
         double-check the client type at developers.monzo.com",
    )?;
    store_refresh_token(&c.account, &refresh)?;

    let accounts = list_monzo_accounts(&c.base_url, &tokens.access_token)?;
    println!("\nYour Monzo accounts:");
    for a in &accounts {
        println!("  {}  {}  ({})", a.id, a.description, a.currency);
    }
    let chosen = if accounts.len() == 1 {
        println!("Binding to the only account: {}", accounts[0].id);
        accounts[0].id.clone()
    } else if accounts.is_empty() {
        bail!("no open Monzo accounts found on this token");
    } else {
        print!("Account id to bind to this fetcher: ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let line = line.trim().to_string();
        if !accounts.iter().any(|a| a.id == line) {
            bail!("'{}' is not one of the listed account ids", line);
        }
        line
    };

    bind_monzo_account(config, c, &chosen)?;
    println!("Done. Run `bank2hledger fetch` to pull transactions.");
    Ok(())
}

fn state_dir(config: &Config) -> std::path::PathBuf {
    config.staging_dir.join("state")
}

pub fn fetch(config: &Config, c: &MonzoFetcherConfig, since: Option<NaiveDate>) -> Result<()> {
    let secret = keyring::load(&secret_key(&c.account))?
        .context("no stored client secret — run `bank2hledger auth monzo` first")?;
    let refresh = keyring::load(&refresh_key(&c.account))?
        .context("no stored refresh token — run `bank2hledger auth monzo` first")?;
    let mut st = FetcherState::load(&state_dir(config), &state_key(&c.account))?;
    let account_id = st
        .get_str("monzo_account_id")
        .context("no Monzo account bound — run `bank2hledger auth monzo` first")?;

    // Access tokens are never persisted; mint a fresh one every fetch.
    let resp = client()
        .post(format!("{}/oauth2/token", c.base_url))
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", c.client_id.as_str()),
            ("client_secret", secret.as_str()),
            ("refresh_token", refresh.as_str()),
        ])
        .send()?
        .error_for_status()
        .map_err(|e| {
            anyhow::anyhow!(
                "token refresh failed ({}). Monzo may have revoked the session — run `bank2hledger auth monzo` again.",
                redact_status(e.status())
            )
        })?;
    let tokens: Value = resp.json()?;
    let access = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .context("refresh response missing access_token")?;
    if let Some(new_refresh) = tokens.get("refresh_token").and_then(|v| v.as_str()) {
        keyring::store(&refresh_key(&c.account), new_refresh)?;
    }

    let start = since
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap())
        .or_else(|| st.last_fetch().map(|t| t.naive_utc()))
        .unwrap_or_else(|| (Utc::now() - Duration::days(31)).naive_utc());
    let since_iso = start.format("%Y-%m-%dT%H:%M:%SZ").to_string();

    let mut txs: Vec<Value> = Vec::new();
    let mut cursor = since_iso.clone();
    loop {
        let page: Value = client()
            .get(format!("{}/transactions", c.base_url))
            .bearer_auth(access)
            .query(&[
                ("account_id", account_id.as_str()),
                ("since", cursor.as_str()),
                ("limit", "100"),
            ])
            .send()?
            .error_for_status()?
            .json()?;
        let batch = page
            .get("transactions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let got = batch.len();
        txs.extend(batch);
        if got < 100 {
            break;
        }
        // Page is full: advance the cursor past the newest transaction we've
        // seen and pull again (ids dedup downstream, so overlap is safe).
        cursor = advance_cursor(&cursor, &txs, got)?;
        if cursor == since_iso {
            break;
        }
    }

    let csv = render_monzo_csv(&txs)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let drops = vec![RawDrop {
        file_name: format!("{}-monzo-{}.csv", c.account, stamp),
        contents: csv.into_bytes(),
    }];
    let n = store_drops(&config.in_dir, &drops)?;
    st.set_last_fetch(Utc::now());
    st.save(&state_dir(config), &state_key(&c.account))?;
    println!(
        "monzo[{}]: fetched {} transactions → {}",
        c.account,
        txs.len(),
        config.in_dir.join(&drops[0].file_name).display()
    );
    let _ = n;
    Ok(())
}

/// Render transactions into the same column layout as the app's CSV export,
/// so `monzo_csv` parses fetcher output and manual exports identically.
pub(crate) fn render_monzo_csv(txs: &[Value]) -> Result<String> {
    let mut out = String::from(
        "Transaction ID,Date,Time,Type,Name,Emoji,Category,Amount,Currency,Local amount,Local currency,Notes and #tags,Address,Receipt,Description,Category split,Money Out,Money In\n",
    );
    for t in txs {
        let id = t.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let created = t
            .get("created")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok());
        let (date, time) = match created {
            Some(dt) => (
                dt.with_timezone(&Utc).format("%d/%m/%Y").to_string(),
                dt.with_timezone(&Utc).format("%H:%M:%S").to_string(),
            ),
            None => (String::new(), String::new()),
        };
        let category = t.get("category").and_then(|v| v.as_str()).unwrap_or("");
        let amount = t.get("amount").and_then(|v| v.as_str()).unwrap_or("0");
        let currency = t.get("currency").and_then(|v| v.as_str()).unwrap_or("");
        let local_amount = t.get("local_amount").and_then(|v| v.as_str()).unwrap_or("");
        let local_currency = t
            .get("local_currency")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let notes = t.get("notes").and_then(|v| v.as_str()).unwrap_or("");
        let description = t.get("description").and_then(|v| v.as_str()).unwrap_or("");
        let merchant_name = t
            .get("merchant")
            .filter(|m| m.is_object())
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let amount_f: f64 = amount.parse().unwrap_or(0.0);
        let money_out = if amount_f < 0.0 {
            amount.to_string()
        } else {
            String::new()
        };
        let money_in = if amount_f >= 0.0 {
            amount.to_string()
        } else {
            String::new()
        };

        let name = if merchant_name.is_empty() {
            description
        } else {
            merchant_name
        };
        let typ = if t.get("is_load").and_then(|v| v.as_bool()).unwrap_or(false) {
            "Top up"
        } else {
            t.get("scheme").and_then(|v| v.as_str()).unwrap_or("")
        };
        let line = write_csv_line(&[
            id,
            &date,
            &time,
            typ,
            name,
            "",
            category,
            amount,
            currency,
            local_amount,
            local_currency,
            notes,
            "",
            "",
            description,
            "",
            &money_out,
            &money_in,
        ]);
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

/// Compute the next `since` cursor after a full page. Errors when the page
/// cannot advance the cursor (all timestamps equal to the current cursor):
/// continuing would re-fetch the same rows forever.
pub(crate) fn advance_cursor(cursor: &str, txs: &[Value], page_size: usize) -> Result<String> {
    let newest = txs
        .iter()
        .filter_map(|t| t.get("created").and_then(|v| v.as_str()))
        .max()
        .with_context(|| {
            format!("page of {page_size} transactions carries no created timestamps")
        })?;
    if newest == cursor {
        bail!(
            "pagination stalled at cursor {cursor}: page of {page_size} transactions \
             shares one timestamp. Re-run with --since to narrow the window."
        );
    }
    Ok(newest.to_string())
}

pub(crate) fn write_csv_line(fields: &[&str]) -> String {
    fields
        .iter()
        .map(|f| {
            if f.contains(',') || f.contains('"') || f.contains('\n') {
                format!("\"{}\"", f.replace('"', "\"\""))
            } else {
                f.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn extract_param(request: &str, name: &str) -> Option<String> {
    let line = request.lines().next()?;
    let query = line.split_whitespace().nth(1)?; // "GET /path?query HTTP/1.1"
    let query = query.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        let k = kv.next()?;
        if k == name {
            return kv.next().map(|v| v.to_string());
        }
    }
    None
}

pub(crate) fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn redact_status(status: Option<reqwest::StatusCode>) -> String {
    status
        .map(|s| s.to_string())
        .unwrap_or_else(|| "network error".into())
}

/// Cryptographically random OAuth `state` value (128-bit, URL-safe hex).
/// Fails closed: without OS randomness the auth flow must not proceed.
fn random_state() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| {
        anyhow::anyhow!(
            "cannot read OS randomness ({e}) — refusing to start OAuth flow \
             (CSRF state must be unpredictable)"
        )
    })?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_output_round_trips_through_monzo_csv_profile() {
        let txs = vec![
            serde_json::json!({
                "id": "tx_1",
                "created": "2026-05-01T09:00:00Z",
                "category": "transfers",
                "amount": "-8.75",
                "currency": "GBP",
                "local_amount": "-8.75",
                "local_currency": "GBP",
                "notes": "note text",
                "description": "Some Merchant",
                "merchant": {"name": "Some Merchant Ltd"},
                "scheme": "faster_payment",
            }),
            serde_json::json!({
                "id": "tx_2",
                "created": "2026-05-02T23:30:00Z",
                "category": "bills",
                "amount": "25.00",
                "currency": "GBP",
                "is_load": true,
                "description": "Top-up from bank",
            }),
        ];
        let csv = render_monzo_csv(&txs).unwrap();

        // The rendered CSV must parse with the file profile — the fetcher is
        // a drop-in for a manual export.
        let account = crate::config::AccountConfig {
            name: "m".into(),
            profile: "monzo_csv".into(),
            hledger_account: "assets:bank:m".into(),
            generic: None,
        };
        let parsed = crate::profiles::monzo_csv::parse(&account, csv.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].external_id.as_deref(), Some("tx_1"));
        assert_eq!(
            parsed[0].payee, "Some Merchant Ltd",
            "expanded merchant name wins"
        );
        assert_eq!(parsed[0].amount.to_string(), "-8.75");
        assert_eq!(parsed[0].date.to_string(), "2026-05-01");
        // is_load becomes a Top up row; money in is positive.
        assert_eq!(parsed[1].payee, "Top-up from bank");
        assert_eq!(parsed[1].amount.to_string(), "25.00");
        assert_eq!(parsed[1].notes.as_deref(), Some("time:23:30:00"));
    }

    #[test]
    fn render_quotes_fields_containing_commas() {
        let txs = vec![serde_json::json!({
            "id": "tx_1",
            "created": "2026-05-01T09:00:00Z",
            "amount": "-1.00",
            "currency": "GBP",
            "description": "Shop, Ltd",
        })];
        let csv = render_monzo_csv(&txs).unwrap();
        assert!(csv.contains("\"Shop, Ltd\""), "{csv}");
    }

    #[test]
    fn extract_param_finds_code_and_state() {
        let req = "GET /?code=abc123&state=xyz789 HTTP/1.1\r\nHost: localhost\r\n\r\n";
        assert_eq!(extract_param(req, "code").as_deref(), Some("abc123"));
        assert_eq!(extract_param(req, "state").as_deref(), Some("xyz789"));
        assert_eq!(extract_param(req, "missing"), None);
        assert_eq!(extract_param("", "code"), None);
    }

    #[test]
    fn urlencode_escapes_reserved_characters() {
        assert_eq!(
            urlencode("http://localhost:8765"),
            "http%3A%2F%2Flocalhost%3A8765"
        );
        assert_eq!(urlencode("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn write_csv_line_quotes_and_doubles_quotes() {
        assert_eq!(write_csv_line(&["plain"]), "plain");
        assert_eq!(write_csv_line(&["a,b"]), "\"a,b\"");
        assert_eq!(write_csv_line(&["say \"hi\""]), "\"say \"\"hi\"\"\"");
    }
}

#[cfg(test)]
mod state_entropy_tests {
    use super::*;

    #[test]
    fn state_is_hex_and_full_length() {
        let s = random_state().unwrap();
        assert_eq!(s.len(), 32);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()), "{s}");
    }

    #[test]
    fn state_is_unpredictable_across_calls() {
        // Two draws must differ; with the old single-byte-modulo scheme a
        // failed /dev/urandom open produced a constant "aaaa…" token.
        assert_ne!(random_state().unwrap(), random_state().unwrap());
    }
}

#[cfg(test)]
mod pagination_tests {
    use super::*;

    fn tx(created: &str) -> Value {
        serde_json::json!({ "created": created })
    }

    #[test]
    fn cursor_advances_to_newest_timestamp() {
        let txs = vec![tx("2026-05-01T00:00:00Z"), tx("2026-05-02T00:00:00Z")];
        let next = advance_cursor("2026-05-01T00:00:00Z", &txs, 2).unwrap();
        assert_eq!(next, "2026-05-02T00:00:00Z");
    }

    #[test]
    fn stalled_page_is_an_error_not_an_infinite_loop() {
        // 100 transactions all sharing the cursor's timestamp: advancing
        // would refetch the same page forever.
        let txs: Vec<Value> = (0..100).map(|_| tx("2026-05-01T00:00:00Z")).collect();
        let err = advance_cursor("2026-05-01T00:00:00Z", &txs, 100)
            .unwrap_err()
            .to_string();
        assert!(err.contains("pagination stalled"), "{err}");
    }

    #[test]
    fn missing_timestamps_are_a_clear_error() {
        let txs = vec![serde_json::json!({})];
        let err = advance_cursor("2026-05-01T00:00:00Z", &txs, 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no created timestamps"), "{err}");
    }
}

#[cfg(all(test, unix))]
mod wiremock_tests {
    //! Recorded-HTTP tests against a local wiremock server: they pin the
    //! Monzo request shapes (refresh grant, transaction pagination) and the
    //! downstream artifacts (refresh-token rotation, parseable CSV drops) so
    //! silent API drift or a parsing regression cannot ship unnoticed.
    //!
    //! Unix-gated: the secret-seeding helper writes the 0600 fallback file,
    //! which is a Unix-permissions concept. Blocking reqwest must also stay
    //! off the tokio runtime thread, hence the plain-thread bridge.

    use super::*;
    use chrono::TimeZone;
    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct TempWs(tempfile::TempDir);

    fn env(base_url: &str, account: &str) -> (Config, MonzoFetcherConfig, TempWs) {
        let tmp = TempWs(tempfile::tempdir().unwrap());
        std::fs::create_dir_all(tmp.0.path().join("in")).unwrap();
        let config = Config {
            journal: tmp.0.path().join("j.journal"),
            in_dir: tmp.0.path().join("in"),
            staging_dir: tmp.0.path().join("staging"),
            rules_dir: tmp.0.path().join("rules"),
            accounts: vec![],
            fetchers: vec![],
        };
        let c = MonzoFetcherConfig {
            account: account.to_string(),
            redirect_port: 0,
            client_id: "test-client".to_string(),
            base_url: base_url.to_string(),
            auth_url: base_url.to_string(),
        };
        (config, c, tmp)
    }

    fn tx(id: &str, created: &str, amount: &str, description: &str) -> Value {
        serde_json::json!({
            "id": id,
            "created": created,
            "category": "groceries",
            "amount": amount,
            "currency": "GBP",
            "local_amount": amount,
            "local_currency": "GBP",
            "description": description,
        })
    }

    fn fixed_time() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap()
    }

    fn bind_state(config: &Config, c: &MonzoFetcherConfig) {
        let mut st = FetcherState::load(&state_dir(config), &state_key(&c.account)).unwrap();
        st.set(
            "monzo_account_id",
            serde_json::Value::String("acc_1".into()),
        );
        st.set_last_fetch(fixed_time());
        st.save(&state_dir(config), &state_key(&c.account)).unwrap();
    }

    fn drop_csv(config: &Config, account: &str) -> String {
        let mut entries: Vec<_> = std::fs::read_dir(&config.in_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .starts_with(&format!("{account}-monzo-"))
            })
            .collect();
        assert_eq!(entries.len(), 1, "exactly one drop file expected");
        std::fs::read_to_string(entries.pop().unwrap()).unwrap()
    }

    fn cleanup_secrets(account: &str) {
        let _ = keyring::delete(&format!("monzo:{account}:client_secret"));
        let _ = keyring::delete(&format!("monzo:{account}:refresh_token"));
    }

    #[tokio::test]
    async fn refresh_exchanges_token_rotates_secret_and_drops_parseable_csv() {
        let server = MockServer::start().await;
        let account = "b2h-wm-refresh";
        cleanup_secrets(account);
        let (config, c, _tmp) = env(&server.uri(), account);
        keyring::fallback_store_for_test(&secret_key(&c.account), "test-client-secret").unwrap();
        keyring::fallback_store_for_test(&refresh_key(&c.account), "old-refresh").unwrap();
        bind_state(&config, &c);

        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("client_secret=test-client-secret"))
            .and(body_string_contains("refresh_token=old-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-1",
                "refresh_token": "rotated-refresh"
            })))
            .mount(&server)
            .await;
        // The `since` cursor must come from the state file's last fetch.
        Mock::given(method("GET"))
            .and(path("/transactions"))
            .and(query_param("since", "2026-05-01T00:00:00Z"))
            .and(query_param("account_id", "acc_1"))
            .and(query_param("limit", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [
                    tx("tx_1", "2026-05-02T09:00:00Z", "-8.75", "COFFEE CO"),
                    tx("tx_2", "2026-05-03T09:00:00Z", "25.00", "TOP UP"),
                ]
            })))
            .mount(&server)
            .await;

        let (config2, c2) = (config.clone(), c.clone());
        std::thread::spawn(move || fetch(&config2, &c2, None).unwrap())
            .join()
            .unwrap();

        // Rotation is persisted for the next run.
        assert_eq!(
            keyring::load(&refresh_key(&c.account)).unwrap().as_deref(),
            Some("rotated-refresh")
        );
        // The CSV drop is a drop-in for a manual export: the real profile parses it.
        let csv = drop_csv(&config, account);
        let parsed =
            crate::profiles::monzo_csv::parse(&test_account_config(), csv.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].external_id.as_deref(), Some("tx_1"));
        assert_eq!(parsed[0].amount.to_string(), "-8.75");
        // last_fetch advanced past the seeded value.
        let st = FetcherState::load(&state_dir(&config), &state_key(&c.account)).unwrap();
        assert!(st.last_fetch().unwrap() > fixed_time());
        cleanup_secrets(account);
    }

    fn test_account_config() -> crate::config::AccountConfig {
        crate::config::AccountConfig {
            name: "b2h-wm".into(),
            profile: "monzo_csv".into(),
            hledger_account: "assets:bank:b2h-wm".into(),
            generic: None,
        }
    }

    #[tokio::test]
    async fn full_page_pulls_a_second_page_before_finishing() {
        let server = MockServer::start().await;
        let account = "b2h-wm-paginate";
        cleanup_secrets(account);
        let (config, c, _tmp) = env(&server.uri(), account);
        keyring::fallback_store_for_test(&secret_key(&c.account), "test-client-secret").unwrap();
        keyring::fallback_store_for_test(&refresh_key(&c.account), "old-refresh").unwrap();
        bind_state(&config, &c);

        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-1"
            })))
            .mount(&server)
            .await;

        // Page 1 is exactly the 100-txn page size: the cursor must advance to
        // the newest `created` timestamp and fetch again.
        let page1: Vec<Value> = (0..100)
            .map(|i| {
                tx(
                    &format!("p1-{i}"),
                    &format!("2026-05-02T{:02}:{:02}:00Z", i / 60, i % 60),
                    "-1.00",
                    "ROW",
                )
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/transactions"))
            .and(query_param("since", "2026-05-01T00:00:00Z"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "transactions": page1 })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/transactions"))
            .and(query_param("since", "2026-05-02T01:39:00Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transactions": [tx("p2-0", "2026-05-03T00:00:00Z", "-2.00", "ROW")]
            })))
            .mount(&server)
            .await;

        let (config2, c2) = (config.clone(), c.clone());
        std::thread::spawn(move || fetch(&config2, &c2, None).unwrap())
            .join()
            .unwrap();

        let csv = drop_csv(&config, account);
        assert_eq!(csv.lines().count() - 1, 101, "101 transactions expected");
        let parsed =
            crate::profiles::monzo_csv::parse(&test_account_config(), csv.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 101);
        assert!(parsed
            .iter()
            .any(|t| t.external_id.as_deref() == Some("p2-0")));
        cleanup_secrets(account);
    }
}
