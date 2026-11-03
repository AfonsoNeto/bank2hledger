//! Tauri commands: thin wrappers over the `bank2hledger` core library.
//! All business logic (parsing, dedup, rules, hledger invocation) lives in
//! the shared crate — nothing here decides account names or touches files
//! beyond remembering which workspace the GUI opened last.
//!
//! Anything that touches disk or spawns a process runs on the blocking
//! thread pool (`spawn_blocking`): synchronous commands would run on the
//! main thread and freeze the window for the duration.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bank2hledger::{config, engine, profiles, status};
use serde::Serialize;

#[derive(Default)]
pub struct AppState {
    workspace: Mutex<Option<Workspace>>,
}

struct Workspace {
    config_path: PathBuf,
    config: config::Config,
}

// --- DTOs sent to the frontend ---

#[derive(Serialize)]
pub struct AccountInfo {
    pub name: String,
    pub profile: String,
    pub hledger_account: String,
    pub rules_file: Option<String>,
}

#[derive(Serialize)]
pub struct WorkspaceInfo {
    pub config_path: String,
    pub journal: String,
    pub in_dir: String,
    pub staging_dir: String,
    pub rules_dir: String,
    pub accounts: Vec<AccountInfo>,
    pub hledger_version: Option<String>,
}

#[derive(Serialize)]
pub struct InboxFile {
    pub file_name: String,
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Serialize)]
pub struct AccountInbox {
    pub account: String,
    pub profile: String,
    pub files: Vec<InboxFile>,
}

#[derive(Serialize)]
pub struct PreviewTransaction {
    pub date: String,
    pub payee: String,
    pub amount: String,
    pub currency: String,
    pub external_id: Option<String>,
    pub notes: Option<String>,
}

#[derive(Serialize)]
pub struct PreviewDto {
    pub account: String,
    pub new: Vec<PreviewTransaction>,
    pub already_seen: usize,
    /// Populated only when the preview is requested with duplicate
    /// resolution: staged rows that look like transactions already in the
    /// journal, each with the candidate entries to choose from.
    pub duplicates: Vec<DuplicateRowDto>,
}

/// One above-threshold overlap match, as shown in a duplicate choice menu.
#[derive(Serialize)]
pub struct DuplicateCandidateDto {
    pub date: String,
    pub payee: String,
    pub amount: String,
    pub currency: String,
    pub score: f64,
}

/// A staged row that looks like a transaction already in the journal.
#[derive(Serialize)]
pub struct DuplicateRowDto {
    /// The staged row's dedup key — the GUI passes it back in
    /// `run_import.skip_keys` to skip the row as a duplicate.
    pub staged_key: String,
    pub date: String,
    pub payee: String,
    pub amount: String,
    pub currency: String,
    pub candidates: Vec<DuplicateCandidateDto>,
}

#[derive(Serialize)]
pub struct ImportResult {
    pub account: String,
    pub new_count: usize,
    pub already_seen: usize,
    /// Rows skipped as duplicates during this import (GUI duplicate
    /// resolution or CLI `--interactive`).
    pub skipped_as_duplicates: usize,
    /// hledger's journal-format rendering of what was (or would be) added.
    pub preview: Option<String>,
}

#[derive(Serialize)]
pub struct FileEntry {
    pub file_name: String,
    pub path: String,
}

// --- helpers ---

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

type WsLock<'a> = std::sync::MutexGuard<'a, Option<Workspace>>;

/// Lock that survives a panic in another command (poisoned mutex) instead of
/// cascading panics into every later command.
fn lock_state<'a>(state: &'a tauri::State<AppState>) -> WsLock<'a> {
    state.workspace.lock().unwrap_or_else(|p| p.into_inner())
}

/// Where the GUI remembers the last-opened workspace. GUI-local state only —
/// the core CLI never reads this.
fn remembered_path_file() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("bank2hledger-gui").join("workspace.txt"))
}

fn find_config(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(PathBuf::from(p));
    }
    if let Some(remembered) = remembered_path_file() {
        if let Ok(p) = std::fs::read_to_string(&remembered) {
            let p = PathBuf::from(p.trim());
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let local = PathBuf::from("bank2hledger.toml");
    if local.exists() {
        return Some(local);
    }
    if let Ok(env) = std::env::var("BANK2HLEDGER_CONFIG") {
        return Some(PathBuf::from(env));
    }
    let default = dirs::config_dir()
        .map(|d| d.join("bank2hledger").join("config.toml"))
        .filter(|p| p.is_file())?;
    Some(default)
}

fn hledger_version() -> Option<String> {
    let out = engine::hledger_cmd().arg("--version").output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn workspace_info(
    config: &config::Config,
    config_path: &Path,
    hledger_version: Option<String>,
) -> WorkspaceInfo {
    WorkspaceInfo {
        config_path: config_path.display().to_string(),
        journal: config.journal.display().to_string(),
        in_dir: config.in_dir.display().to_string(),
        staging_dir: config.staging_dir.display().to_string(),
        rules_dir: config.rules_dir.display().to_string(),
        accounts: config
            .accounts
            .iter()
            .map(|a| AccountInfo {
                name: a.name.clone(),
                profile: a.profile.clone(),
                hledger_account: a.hledger_account.clone(),
                rules_file: bank2hledger::rules::rules_path(&config.rules_dir, a)
                    .exists()
                    .then(|| {
                        bank2hledger::rules::rules_path(&config.rules_dir, a)
                            .display()
                            .to_string()
                    }),
            })
            .collect(),
        hledger_version,
    }
}

fn remember_workspace(config_path: &Path) {
    if let Some(file) = remembered_path_file() {
        if std::fs::create_dir_all(file.parent().unwrap_or(Path::new("."))).is_ok() {
            // Same guard as the core's user-data writes: don't follow a
            // symlink planted at the state file's path.
            let _ = bank2hledger::fs_guard::write_refusing_symlinks(
                &file,
                config_path.display().to_string().as_bytes(),
            );
        }
    }
}

/// Clone the loaded workspace out of the state so blocking work can run
/// without holding the lock.
fn current_workspace(state: &tauri::State<AppState>) -> Result<(PathBuf, config::Config), String> {
    let ws = lock_state(state);
    let ws = ws.as_ref().ok_or("No workspace loaded")?;
    Ok((ws.config_path.clone(), ws.config.clone()))
}

// --- commands ---

#[tauri::command]
pub async fn load_workspace(
    path: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<WorkspaceInfo, String> {
    let (config_path, config, version) = tauri::async_runtime::spawn_blocking(move || {
        let config_path = find_config(path.as_deref()).ok_or_else(|| {
            "No bank2hledger.toml found — create a new workspace or open an existing config file."
                .to_string()
        })?;
        let config = config::Config::load(&config_path).map_err(err)?;
        remember_workspace(&config_path);
        Ok::<_, String>((config_path, config, hledger_version()))
    })
    .await
    .map_err(|e| e.to_string())??;

    let info = {
        let mut ws = lock_state(&state);
        *ws = Some(Workspace {
            config_path: config_path.clone(),
            config,
        });
        workspace_info(&ws.as_ref().unwrap().config, &config_path, version)
    };
    Ok(info)
}

#[tauri::command]
pub async fn init_workspace(
    dir: String,
    force: bool,
    state: tauri::State<'_, AppState>,
) -> Result<WorkspaceInfo, String> {
    let config_path = Path::new(&dir).join("bank2hledger.toml");
    tauri::async_runtime::spawn_blocking({
        let config_path = config_path.clone();
        move || bank2hledger::init::run(Some(&config_path), force).map_err(err)
    })
    .await
    .map_err(|e| e.to_string())??;
    load_workspace(Some(config_path.display().to_string()), state).await
}

#[tauri::command]
pub fn inbox_files(state: tauri::State<AppState>) -> Result<Vec<AccountInbox>, String> {
    let (_, config) = current_workspace(&state)?;
    let entries = std::fs::read_dir(&config.in_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(config
        .accounts
        .iter()
        .map(|a| {
            let mut files = entries
                .iter()
                .filter(|p| {
                    profiles::matches_account(
                        p.file_name().unwrap_or_default().to_string_lossy().as_ref(),
                        &a.name,
                    )
                })
                .map(|p| InboxFile {
                    file_name: p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    path: p.display().to_string(),
                    size_bytes: std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                })
                .collect::<Vec<_>>();
            files.sort_by(|x, y| x.file_name.cmp(&y.file_name));
            AccountInbox {
                account: a.name.clone(),
                profile: a.profile.clone(),
                files,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn preview_import(
    account: String,
    resolve_duplicates: Option<bool>,
    state: tauri::State<'_, AppState>,
) -> Result<PreviewDto, String> {
    let resolve = resolve_duplicates.unwrap_or(false);
    let (_, config) = current_workspace(&state)?;
    let (out, duplicates) = tauri::async_runtime::spawn_blocking(move || {
        let out = engine::preview_account(&config, &account, None).map_err(err)?;
        // Only when opted in: this writes the staging CSV and invokes
        // hledger print (through the account's rules) so candidates carry
        // the accounts the import would post to.
        let duplicates = if resolve {
            engine::preview_duplicates(&config, &account, None).map_err(err)?
        } else {
            Vec::new()
        };
        Ok::<_, String>((out, duplicates))
    })
    .await
    .map_err(|e| e.to_string())??;

    Ok(PreviewDto {
        account: out.account,
        already_seen: out.already_seen,
        duplicates: duplicates
            .iter()
            .map(|row| DuplicateRowDto {
                staged_key: row.staged_key.clone(),
                date: row.staged.date.format("%Y-%m-%d").to_string(),
                payee: row.staged.payee.clone(),
                amount: row.staged.amount.normalize().to_string(),
                currency: row.staged.currency.clone(),
                candidates: row
                    .matches
                    .iter()
                    .map(|w| DuplicateCandidateDto {
                        date: w.existing.date.format("%Y-%m-%d").to_string(),
                        payee: w.existing.payee.clone(),
                        amount: w.existing.amount.normalize().to_string(),
                        currency: w.existing.currency.clone(),
                        score: w.score,
                    })
                    .collect(),
            })
            .collect(),
        new: out
            .new
            .iter()
            .map(|t| PreviewTransaction {
                date: t.date.format("%Y-%m-%d").to_string(),
                payee: t.payee.clone(),
                amount: t.amount.normalize().to_string(),
                currency: t.currency.clone(),
                external_id: t.external_id.clone(),
                notes: t.notes.clone(),
            })
            .collect(),
    })
}

#[tauri::command]
pub async fn run_import(
    account: String,
    dry_run: bool,
    skip_keys: Option<Vec<String>>,
    state: tauri::State<'_, AppState>,
) -> Result<ImportResult, String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        status::require_journal(&config.journal).map_err(err)?;
        // Keys the user marked as duplicates in the preview: those staged
        // rows are skipped and recorded as resolved. engine::run_with_
        // decisions returns exactly one outcome per requested account.
        let mut outcomes = match skip_keys.filter(|k| !k.is_empty()) {
            Some(keys) => {
                let set: std::collections::HashSet<String> = keys.into_iter().collect();
                engine::run_with_decisions(&config, &[account], dry_run, None, &set).map_err(err)?
            }
            None => engine::run(&config, &[account], dry_run, None).map_err(err)?,
        };
        let o = outcomes
            .pop()
            .ok_or_else(|| "engine returned no outcome".to_string())?;
        Ok(ImportResult {
            account: o.account,
            new_count: o.new_count,
            already_seen: o.already_seen,
            skipped_as_duplicates: o.skipped_as_duplicates,
            preview: o.preview,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_status(state: tauri::State<'_, AppState>) -> Result<String, String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || status::balances(&config, &[]).map_err(err))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn list_rules_files(state: tauri::State<AppState>) -> Result<Vec<FileEntry>, String> {
    let (_, config) = current_workspace(&state)?;
    let mut files = std::fs::read_dir(&config.rules_dir)
        .map_err(|e| err(e.into()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .map(|p| FileEntry {
            file_name: p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            path: p.display().to_string(),
        })
        .collect::<Vec<_>>();
    files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(files)
}

#[tauri::command]
pub fn open_path(path: String, state: tauri::State<AppState>) -> Result<(), String> {
    // Defense in depth against a compromised renderer: only open paths
    // inside the loaded workspace (config, journal, data dirs). open_path
    // launches files with their default application, so an unrestricted
    // path would be arbitrary program execution.
    let (config_path, config) = current_workspace(&state)?;
    let target = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
    let mut roots = vec![
        config_path.clone(),
        config.journal.clone(),
        config.in_dir.clone(),
        config.staging_dir.clone(),
        config.rules_dir.clone(),
    ];
    if let Some(parent) = config_path.parent() {
        roots.push(parent.to_path_buf());
    }
    let allowed = roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .map(|r| target == r || target.starts_with(&r))
            .unwrap_or(false)
    });
    if !allowed {
        return Err(format!("path is outside the loaded workspace: {path}"));
    }
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| e.to_string())
}

// --- fetcher commands ---

use bank2hledger::fetchers::{self, monzo as monzo_api, state::FetcherState, wise as wise_api};

#[derive(Serialize)]
pub struct FetcherStatus {
    /// "monzo" or "wise".
    pub kind: String,
    /// The bank2hledger account name this fetcher pulls for.
    pub account: String,
    /// Monzo only: the registered OAuth client id (not a secret).
    pub client_id: Option<String>,
    /// Wise only: the currencies pulled.
    pub currencies: Vec<String>,
    /// A client secret / API token is already stored for this fetcher.
    pub secret_stored: bool,
    /// The bound Monzo account id / Wise profile id, once connected.
    pub bound: Option<String>,
    /// RFC3339 timestamp of the last successful fetch.
    pub last_fetch: Option<String>,
}

#[derive(Serialize)]
pub struct MonzoAccountDto {
    pub id: String,
    pub description: String,
    pub currency: String,
}

#[derive(Serialize)]
pub struct WiseProfileDto {
    pub id: u64,
    pub typ: String,
    pub name: String,
}

fn monzo_fetcher(
    config: &config::Config,
    account: &str,
) -> Result<config::MonzoFetcherConfig, String> {
    for f in &config.fetchers {
        if let config::FetcherConfig::Monzo(c) = f {
            if c.account == account {
                return Ok(c.clone());
            }
        }
    }
    Err(format!(
        "no monzo fetcher configured for account '{account}'"
    ))
}

fn wise_fetcher(
    config: &config::Config,
    account: &str,
) -> Result<config::WiseFetcherConfig, String> {
    for f in &config.fetchers {
        if let config::FetcherConfig::Wise(c) = f {
            if c.account == account {
                return Ok(c.clone());
            }
        }
    }
    Err(format!(
        "no wise fetcher configured for account '{account}'"
    ))
}

fn stored(key: &str) -> bool {
    matches!(fetchers::keyring::load(key), Ok(Some(_)))
}

fn state_for(config: &config::Config, key: &str) -> Option<FetcherState> {
    FetcherState::load(&config.staging_dir.join("state"), key).ok()
}

#[tauri::command]
pub async fn fetcher_status(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<FetcherStatus>, String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        config
            .fetchers
            .iter()
            .map(|f| match f {
                config::FetcherConfig::Monzo(c) => {
                    let st = state_for(&config, &monzo_api::state_key(&c.account));
                    Ok(FetcherStatus {
                        kind: "monzo".into(),
                        account: c.account.clone(),
                        client_id: Some(c.client_id.clone()),
                        currencies: vec![],
                        secret_stored: stored(&monzo_api::secret_key(&c.account)),
                        bound: st.as_ref().and_then(|s| s.get_str("monzo_account_id")),
                        last_fetch: st
                            .as_ref()
                            .and_then(|s| s.last_fetch())
                            .map(|t| t.to_rfc3339()),
                    })
                }
                config::FetcherConfig::Wise(c) => {
                    let st = state_for(&config, &wise_api::state_key(&c.account));
                    Ok(FetcherStatus {
                        kind: "wise".into(),
                        account: c.account.clone(),
                        client_id: None,
                        currencies: c.currencies.clone(),
                        secret_stored: stored(&wise_api::token_key(&c.account)),
                        bound: st
                            .as_ref()
                            .and_then(|s| s.get_u64("profile_id"))
                            .map(|id| id.to_string()),
                        last_fetch: st
                            .as_ref()
                            .and_then(|s| s.last_fetch())
                            .map(|t| t.to_rfc3339()),
                    })
                }
            })
            .collect()
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Run the full Monzo OAuth flow: open the browser, wait (up to five
/// minutes) for the loopback callback, exchange the code, store the refresh
/// token, and return the open accounts to bind. Binding is a separate
/// command so the user can choose when several accounts are visible.
#[tauri::command]
pub async fn auth_monzo_start(
    account: String,
    client_secret: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<MonzoAccountDto>, String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let c = monzo_fetcher(&config, &account)?;
        let secret = monzo_api::ensure_client_secret(
            &c,
            client_secret.as_deref().filter(|s| !s.trim().is_empty()),
        )
        .map_err(err)?;
        let (listener, csrf, auth_url) = monzo_api::begin_auth(&c).map_err(err)?;
        let _ = open::that_detached(&auth_url);
        let code = monzo_api::wait_for_code(listener, &csrf).map_err(err)?;
        let redirect_uri = format!("http://localhost:{}", c.redirect_port);
        let tokens = monzo_api::exchange_code(&c, &secret, &redirect_uri, &code).map_err(err)?;
        let refresh = tokens.refresh_token.ok_or(
            "Monzo did not return a refresh token; only confidential clients do — \
             check the client type at developers.monzo.com",
        )?;
        monzo_api::store_refresh_token(&c.account, &refresh).map_err(err)?;
        Ok(
            monzo_api::list_monzo_accounts(&c.base_url, &tokens.access_token)
                .map_err(err)?
                .into_iter()
                .map(|a| MonzoAccountDto {
                    id: a.id,
                    description: a.description,
                    currency: a.currency,
                })
                .collect(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn auth_monzo_bind(
    account: String,
    monzo_account_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let c = monzo_fetcher(&config, &account)?;
        monzo_api::bind_monzo_account(&config, &c, &monzo_account_id).map_err(err)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Validate a Wise personal API token, store it for fetches, and return the
/// visible profiles to bind. (The token is stored here rather than at bind
/// time so a dialog crash can't lose it; an unbound token simply errors with
/// "no Wise profile bound" on the next fetch.)
#[tauri::command]
pub async fn auth_wise(
    account: String,
    token: String,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<WiseProfileDto>, String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let c = wise_fetcher(&config, &account)?;
        let token = token.trim();
        if token.is_empty() {
            return Err("empty token".to_string());
        }
        let profiles = wise_api::validate_token(&c.base_url, token).map_err(err)?;
        if profiles.is_empty() {
            return Err("no profiles visible to this token".to_string());
        }
        wise_api::store_token(&c.account, token).map_err(err)?;
        Ok(profiles
            .into_iter()
            .map(|p| WiseProfileDto {
                id: p.id,
                typ: p.typ,
                name: p.name,
            })
            .collect())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn auth_wise_bind(
    account: String,
    profile_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let c = wise_fetcher(&config, &account)?;
        wise_api::bind_wise_profile(&config, &c, profile_id).map_err(err)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Pull new transactions for one account into the inbox; the review happens
/// on the Import page, exactly like the CLI's fetch → import --dry-run loop.
#[tauri::command]
pub async fn fetch_now(account: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let (_, config) = current_workspace(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        fetchers::run(&config, Some(&account), None).map_err(err)
    })
    .await
    .map_err(|e| e.to_string())?
}
