//! The import engine: raw files in `in_dir` → normalized staging CSV →
//! `hledger import` into the user's journal.
//!
//! Duplicate protection is our own seen-ids state file: exact, and handles
//! two identical coffees on the same day, which plain hledger dedup would
//! collapse. `hledger import`'s date-based `.latest` dedup is deliberately
//! disabled (see `clear_hledger_latest`); rows that look like entries
//! already in the journal are flagged by [`overlap`] instead.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::config::Config;
use crate::model::Transaction;
use crate::overlap;
use crate::profiles;
use crate::rules;

#[derive(Debug)]
pub struct ImportOutcome {
    pub account: String,
    /// Rows offered for import this run (before interactive skips).
    pub new_count: usize,
    pub already_seen: usize,
    /// Rows the user resolved as duplicates of existing journal entries
    /// during an interactive run. Zero otherwise.
    pub skipped_as_duplicates: usize,
    /// Journal-format preview of the transactions that would be added
    /// (reflecting interactive skips, if any).
    pub preview: Option<String>,
    /// Staged rows that look like transactions already in the journal —
    /// one entry per flagged row, candidates best-first (see `overlap`).
    pub warnings: Vec<overlap::RowMatches>,
    /// Categorization rules the user confirmed during an interactive run,
    /// appended to the account's rules file (on a dry run, only previewed).
    pub rules_added: Vec<rules::NewRule>,
    /// Rows of the batch that post to the catch-all account (after any
    /// rules added this run): the ones still waiting for a category.
    pub uncategorized: usize,
}

/// A decision callback for [`run_interactive`]: given a staged row with
/// above-threshold overlap matches, return `Ok(true)` to import it as-is,
/// `Ok(false)` to skip it as a duplicate of an existing entry. Returning
/// `Err` aborts the whole import before anything is written.
pub type DecisionFn<'a> = dyn FnMut(&overlap::RowMatches) -> Result<bool> + 'a;

/// A staged row the account's rules send to the catch-all account
/// ([`rules::CATCH_ALL_ACCOUNT`]), offered to a [`CategorizeFn`].
pub struct CategorizeRequest<'a> {
    pub row: &'a overlap::Tx,
    /// Uncategorized rows still to go in this account, this one included.
    pub remaining: usize,
    /// Accounts already used in the journal or chosen earlier in this run,
    /// sorted, for the user to pick from.
    pub known_accounts: &'a [String],
    /// Why the previous answer for this row was refused (hledger rejected
    /// the pattern, or it doesn't match the row), when it was.
    pub error: Option<String>,
}

/// A categorization callback for [`run_interactive`]: return a rule to
/// file the row (and every row its pattern matches) under another account,
/// or `Ok(None)` to leave it in the catch-all, which also skips the rest of
/// that payee's rows this run. Returning `Err` aborts the whole import
/// before anything is written.
pub type CategorizeFn<'a> = dyn FnMut(&CategorizeRequest) -> Result<Option<rules::NewRule>> + 'a;

pub fn hledger_cmd() -> Command {
    let bin = std::env::var("HLEDGER").unwrap_or_else(|_| "hledger".into());
    let mut cmd = Command::new(&bin);
    if supports_no_conf(&bin) {
        cmd.arg("--no-conf");
    }
    cmd
}

/// hledger 1.40+ reads a config file (`hledger.conf` in the working
/// directory or above, `~/.hledger.conf`, `~/.config/hledger/hledger.conf`)
/// and inserts its options ahead of ours, so an `-f` there becomes the
/// journal `import` writes to. bank2hledger's own config names the journal,
/// so hledger's is ignored. Older versions have no config files and reject
/// the flag. The answer is cached once hledger has been probed; a missing
/// hledger is probed again next time.
fn supports_no_conf(bin: &str) -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    if let Some(supported) = SUPPORTED.get() {
        return *supported;
    }
    let Ok(out) = Command::new(bin).arg("--version").output() else {
        return false;
    };
    let version = parse_hledger_version(&String::from_utf8_lossy(&out.stdout));
    let supported = out.status.success() && version.is_some_and(|v| v >= (1, 40));
    *SUPPORTED.get_or_init(|| supported)
}

/// `(major, minor)` from `hledger --version` output such as
/// `hledger 1.52.4, linux-x86_64` or `hledger 1.99-g913fd3599-linux-arm64`.
fn parse_hledger_version(version_output: &str) -> Option<(u32, u32)> {
    let version = version_output.split_whitespace().nth(1)?;
    let mut parts = version.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Import (or preview) new transactions for all configured accounts, or the
/// given subset. Non-interactive: overlap matches are reported, never acted on.
pub fn run(
    config: &Config,
    accounts: &[String],
    dry_run: bool,
    since: Option<NaiveDate>,
) -> Result<Vec<ImportOutcome>> {
    run_inner(config, accounts, dry_run, since, &mut Decider::None)
}

/// Like [`run`], but pauses on every flagged row and asks `decider` whether
/// to import it as-is (`true`) or skip it as a duplicate (`false`). Skipped
/// rows are recorded as resolved (never re-offered) and excluded from the
/// batch written to the journal.
///
/// Then every row the rules send to the catch-all account is offered to
/// `categorize`. Confirmed rules are appended to the account's rules file
/// just before the batch is imported with them; a dry run only previews
/// their effect and leaves the rules file untouched.
pub fn run_interactive(
    config: &Config,
    accounts: &[String],
    dry_run: bool,
    since: Option<NaiveDate>,
    decider: &mut DecisionFn,
    categorize: &mut CategorizeFn,
) -> Result<Vec<ImportOutcome>> {
    run_inner(
        config,
        accounts,
        dry_run,
        since,
        &mut Decider::Callback {
            duplicates: decider,
            categorize,
        },
    )
}

/// Like [`run`], but skips the staged rows whose dedup keys appear in
/// `skip_keys` — the GUI collects these decisions up front from the
/// preview's duplicate choices. Skipped rows are recorded as resolved
/// (never re-offered), counted in `skipped_as_duplicates`, and keys that
/// don't correspond to flagged rows are ignored.
pub fn run_with_decisions(
    config: &Config,
    accounts: &[String],
    dry_run: bool,
    since: Option<NaiveDate>,
    skip_keys: &HashSet<String>,
) -> Result<Vec<ImportOutcome>> {
    run_inner(
        config,
        accounts,
        dry_run,
        since,
        &mut Decider::SkipKeys(skip_keys),
    )
}

/// How interactive decisions reach the import: none (advisory only —
/// flagged rows are reported, never acted on), per-row callbacks for
/// duplicates and categorization (CLI `--interactive`), or a pre-collected
/// set of staged keys to skip (GUI: decisions made in the preview).
pub enum Decider<'a> {
    None,
    Callback {
        duplicates: &'a mut DecisionFn<'a>,
        categorize: &'a mut CategorizeFn<'a>,
    },
    SkipKeys(&'a HashSet<String>),
}

fn run_inner(
    config: &Config,
    accounts: &[String],
    dry_run: bool,
    since: Option<NaiveDate>,
    decider: &mut Decider<'_>,
) -> Result<Vec<ImportOutcome>> {
    let wanted: Vec<&str> = if accounts.is_empty() {
        config.accounts.iter().map(|a| a.name.as_str()).collect()
    } else {
        for name in accounts {
            config.account(name)?;
        }
        accounts.iter().map(|s| s.as_str()).collect()
    };

    let mut outcomes = Vec::new();
    for name in wanted {
        let account = config.account(name)?;
        let outcome = import_account(config, account, dry_run, since, &mut *decider)?;
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

/// Parsed, dedup-checked transactions for one account — without writing
/// staging CSVs or invoking hledger. The GUI uses this for its review
/// table; the CLI equivalent is [`run`] with `dry_run = true`.
#[derive(Debug)]
pub struct PreviewOutcome {
    pub account: String,
    pub new: Vec<Transaction>,
    pub already_seen: usize,
}

pub fn preview_account(
    config: &Config,
    account_name: &str,
    since: Option<NaiveDate>,
) -> Result<PreviewOutcome> {
    let account = config.account(account_name)?;
    let files = collect_files(&config.in_dir, account_name)?;
    let mut txs = Vec::new();
    for file in &files {
        txs.extend(profiles::parse_file(account, file)?);
    }
    if let Some(since) = since {
        txs.retain(|t| t.date >= since);
    }
    txs.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.payee.cmp(&b.payee)));

    let seen = load_seen(&config.staging_dir, account_name)?;
    let mut outcome = PreviewOutcome {
        account: account_name.to_string(),
        new: Vec::new(),
        already_seen: 0,
    };
    for tx in txs {
        if seen.contains(&tx.dedup_key()) {
            outcome.already_seen += 1;
        } else {
            outcome.new.push(tx);
        }
    }
    Ok(outcome)
}

/// Flagged rows for one account without importing: parses, dedups, writes
/// the staging CSV and asks hledger to render the staged rows through the
/// account's rules, so candidates carry the accounts the import would use.
/// Unlike [`preview_account`], this invokes hledger and writes the staging
/// CSV — the GUI calls it only when the user opts into duplicate resolution.
pub fn preview_duplicates(
    config: &Config,
    account_name: &str,
    since: Option<NaiveDate>,
) -> Result<Vec<overlap::RowMatches>> {
    let account = config.account(account_name)?;
    let files = collect_files(&config.in_dir, account_name)?;
    let mut txs = Vec::new();
    for file in &files {
        txs.extend(profiles::parse_file(account, file)?);
    }
    if let Some(since) = since {
        txs.retain(|t| t.date >= since);
    }
    txs.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.payee.cmp(&b.payee)));

    let seen = load_seen(&config.staging_dir, account_name)?;
    let new: Vec<&Transaction> = txs
        .iter()
        .filter(|t| !seen.contains(&t.dedup_key()))
        .collect();
    if new.is_empty() {
        return Ok(vec![]);
    }

    std::fs::create_dir_all(&config.staging_dir)?;
    let staging_csv = config.staging_dir.join(format!("{}.csv", account_name));
    write_staging_csv(&staging_csv, &new)?;
    let rules_file = rules::ensure_rules_file(&config.rules_dir, account)?;
    let keys: Vec<String> = new.iter().map(|t| t.dedup_key()).collect();
    overlap::find_overlaps(
        &config.journal,
        &staging_csv,
        &rules_file,
        &account.hledger_account,
        &keys,
        &overlap::Params::default(),
    )
}

fn import_account(
    config: &Config,
    account: &crate::config::AccountConfig,
    dry_run: bool,
    since: Option<NaiveDate>,
    decider: &mut Decider<'_>,
) -> Result<ImportOutcome> {
    let files = collect_files(&config.in_dir, &account.name)?;
    if files.is_empty() {
        return Ok(ImportOutcome {
            account: account.name.clone(),
            new_count: 0,
            already_seen: 0,
            skipped_as_duplicates: 0,
            preview: None,
            warnings: vec![],
            rules_added: vec![],
            uncategorized: 0,
        });
    }

    let mut txs = Vec::new();
    for file in &files {
        txs.extend(profiles::parse_file(account, file)?);
    }
    if let Some(since) = since {
        txs.retain(|t| t.date >= since);
    }
    txs.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.payee.cmp(&b.payee)));

    let mut seen = load_seen(&config.staging_dir, &account.name)?;
    let mut new_txs = Vec::new();
    let mut already_seen = 0usize;
    for tx in txs {
        let key = tx.dedup_key();
        if seen.contains(&key) {
            already_seen += 1;
        } else {
            seen.insert(key);
            new_txs.push(tx);
        }
    }
    let new_count = new_txs.len();

    if new_count == 0 {
        return Ok(ImportOutcome {
            account: account.name.clone(),
            new_count: 0,
            already_seen,
            skipped_as_duplicates: 0,
            preview: None,
            warnings: vec![],
            rules_added: vec![],
            uncategorized: 0,
        });
    }

    std::fs::create_dir_all(&config.staging_dir)?;
    let staging_csv = config.staging_dir.join(format!("{}.csv", account.name));
    let full_keys: Vec<String> = new_txs.iter().map(|t| t.dedup_key()).collect();
    let new_refs: Vec<&Transaction> = new_txs.iter().collect();
    write_staging_csv(&staging_csv, &new_refs)?;

    let rules_file = rules::ensure_rules_file(&config.rules_dir, account)?;

    // Overlap detection runs against the journal as it exists BEFORE this
    // batch (so a real import can't match against its own writes). It must
    // come after the staging write — hledger print reads the staged CSV —
    // and never blocks the import: a failure here is a warning gap, not a
    // data hazard.
    let staged_keys = full_keys;
    let flagged_rows = overlap::find_overlaps(
        &config.journal,
        &staging_csv,
        &rules_file,
        &account.hledger_account,
        &staged_keys,
        &overlap::Params::default(),
    )
    .unwrap_or_else(|e| {
        eprintln!("warning: overlap detection skipped: {e:#}");
        vec![]
    });

    // Interactive decisions: each flagged row is presented (in staging order,
    // i.e. chronological) to the decider, which picks "import as-is" or
    // "skip as duplicate". Skipped rows are recorded as resolved — the user
    // made a call, so they must not be re-offered next run.
    let mut skip_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    match decider {
        Decider::None => {}
        Decider::Callback { duplicates, .. } => {
            for row in &flagged_rows {
                if !duplicates(row)? {
                    skip_keys.insert(row.staged_key.clone());
                }
            }
        }
        Decider::SkipKeys(keys) => {
            for row in &flagged_rows {
                if keys.contains(&row.staged_key) {
                    skip_keys.insert(row.staged_key.clone());
                }
            }
        }
    }
    let skipped_as_duplicates = skip_keys.len();
    let accepted: Vec<&Transaction> = if skip_keys.is_empty() {
        new_txs.iter().collect()
    } else {
        new_txs
            .iter()
            .filter(|t| !skip_keys.contains(&t.dedup_key()))
            .collect()
    };
    // The batch handed to hledger contains only accepted rows.
    write_staging_csv(&staging_csv, &accepted)?;

    // Interactive categorization works on a copy of the rules file, so the
    // user's file changes only once every question is answered, and never
    // on a dry run (which imports with the copy to preview the result).
    let working_rules = config
        .staging_dir
        .join(format!("{}.working.rules", account.name));
    let rules_added = match decider {
        Decider::Callback { categorize, .. } if !accepted.is_empty() => categorize_rows(
            &config.journal,
            account,
            &staging_csv,
            &rules_file,
            &working_rules,
            &mut **categorize,
        )?,
        _ => vec![],
    };
    let import_rules = if rules_added.is_empty() {
        rules_file.clone()
    } else if dry_run {
        working_rules.clone()
    } else {
        rules::append_rules(&rules_file, &rules_added)?;
        rules_file.clone()
    };

    let output = if accepted.is_empty() {
        // Everything was resolved as a duplicate; nothing to hand to hledger.
        None
    } else {
        clear_hledger_latest(&staging_csv)?;
        let journal_len_before = std::fs::metadata(&config.journal)
            .map(|m| m.len())
            .unwrap_or(0);
        let mut cmd = hledger_cmd();
        cmd.arg("import")
            .arg("-f")
            .arg(&config.journal)
            .arg("--rules")
            .arg(&import_rules);
        if dry_run {
            cmd.arg("--dry-run");
        }
        cmd.arg(&staging_csv);
        let out = cmd
            .output()
            .context("running hledger — is it installed and on PATH? (or set $HLEDGER)")?;
        if !out.status.success() {
            bail!(
                "hledger import failed for account '{}':\n{}",
                account.name,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if !dry_run {
            // A zero exit status alone doesn't prove the batch landed: hledger
            // can skip rows, or write to another journal named by its own
            // config file. Verify before the seen-file records anything.
            let written = count_appended_transactions(&config.journal, journal_len_before)?;
            if written != accepted.len() {
                bail!(
                    "hledger import for account '{}' exited successfully but wrote {} of {} \
                     transaction(s) to {}; the seen-file was not updated, so the next run \
                     offers them again. hledger said:\n{}{}",
                    account.name,
                    written,
                    accepted.len(),
                    config.journal.display(),
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        Some(out)
    };
    let uncategorized = if accepted.is_empty() {
        0
    } else {
        // Best effort: a count that can't be rendered is just not reported.
        overlap::render_staged(&staging_csv, &import_rules, &account.hledger_account)
            .map(|rows| rows.iter().filter(|t| in_catch_all(t)).count())
            .unwrap_or(0)
    };
    let preview = output
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());

    if !dry_run {
        // Record ids once hledger accepted the batch — including rows the
        // user resolved as duplicates interactively (their decision stands).
        save_seen(&config.staging_dir, &account.name, &seen)?;
    }
    remove_if_present(&working_rules)?;

    let _ = &files;
    Ok(ImportOutcome {
        account: account.name.clone(),
        new_count,
        already_seen,
        skipped_as_duplicates,
        preview,
        warnings: flagged_rows,
        rules_added,
        uncategorized,
    })
}

fn in_catch_all(tx: &overlap::Tx) -> bool {
    tx.counter_accounts
        .iter()
        .any(|a| a == rules::CATCH_ALL_ACCOUNT)
}

/// Offer each staged row the rules send to the catch-all account to
/// `categorize`, one at a time in staging order, and return the rules it
/// confirmed. Each rule is tried on `working_rules` (a copy of
/// `rules_file` plus the rules confirmed so far) by rendering the batch
/// through hledger again: a pattern hledger rejects, or one that doesn't
/// match the row it was written for, is refused and the row offered again
/// with the reason. Rows a confirmed rule categorizes are not asked about.
fn categorize_rows(
    journal: &Path,
    account: &crate::config::AccountConfig,
    staging_csv: &Path,
    rules_file: &Path,
    working_rules: &Path,
    categorize: &mut CategorizeFn,
) -> Result<Vec<rules::NewRule>> {
    let original =
        std::fs::read(rules_file).with_context(|| format!("reading {}", rules_file.display()))?;
    let write_working = |added: &[rules::NewRule]| -> Result<()> {
        crate::fs_guard::write_refusing_symlinks(working_rules, &original)?;
        rules::append_rules(working_rules, added)
    };
    let bank = account.hledger_account.as_str();

    let mut added: Vec<rules::NewRule> = Vec::new();
    write_working(&added)?;
    let mut staged = overlap::render_staged(staging_csv, working_rules, bank)?;
    let mut known_accounts = journal_accounts(journal, &[bank, rules::CATCH_ALL_ACCOUNT]);
    let mut left_in_catch_all: HashSet<String> = HashSet::new();
    loop {
        let pending: Vec<usize> = (0..staged.len())
            .filter(|&i| in_catch_all(&staged[i]) && !left_in_catch_all.contains(&staged[i].payee))
            .collect();
        let Some(&index) = pending.first() else {
            break;
        };
        let row = staged[index].clone();
        let mut error = None;
        loop {
            let request = CategorizeRequest {
                row: &row,
                remaining: pending.len(),
                known_accounts: &known_accounts,
                error: error.take(),
            };
            let rule = match categorize(&request)? {
                Some(rule) if rule.account != rules::CATCH_ALL_ACCOUNT => rule,
                _ => {
                    left_in_catch_all.insert(row.payee.clone());
                    break;
                }
            };
            added.push(rule.clone());
            write_working(&added)?;
            match overlap::render_staged(staging_csv, working_rules, bank) {
                Err(e) => error = Some(format!("hledger rejected the rule: {e:#}")),
                Ok(rendered)
                    if rendered.len() != staged.len() || in_catch_all(&rendered[index]) =>
                {
                    error = Some(format!("the pattern doesn't match \"{}\"", row.payee));
                }
                Ok(rendered) => {
                    if !known_accounts.contains(&rule.account) {
                        known_accounts.push(rule.account);
                        known_accounts.sort();
                    }
                    staged = rendered;
                    break;
                }
            }
            added.pop();
            write_working(&added)?;
        }
    }
    Ok(added)
}

/// Accounts used in the journal, sorted, minus `exclude`. Best effort: a
/// journal hledger can't list yields none (the user can still type one).
fn journal_accounts(journal: &Path, exclude: &[&str]) -> Vec<String> {
    let Ok(out) = hledger_cmd()
        .arg("accounts")
        .arg("-f")
        .arg(journal)
        .output()
    else {
        return vec![];
    };
    if !out.status.success() {
        return vec![];
    }
    let mut accounts: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|a| !a.is_empty() && !exclude.contains(a))
        .map(String::from)
        .collect();
    accounts.sort();
    accounts
}

fn collect_files(in_dir: &Path, account_name: &str) -> Result<Vec<PathBuf>> {
    if !in_dir.exists() {
        return Ok(vec![]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(in_dir)
        .with_context(|| format!("reading {}", in_dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            profiles::matches_account(
                p.file_name().unwrap_or_default().to_string_lossy().as_ref(),
                account_name,
            )
        })
        .collect();
    files.sort();
    if files.is_empty() {
        eprintln!(
            "note: no files in {} match account '{}' (name files like '{}.csv' or '{}-*.csv')",
            in_dir.display(),
            account_name,
            account_name,
            account_name
        );
    }
    Ok(files)
}

/// `hledger import` keeps its own dedup state next to the CSV it reads, in
/// `.latest.<file name>`: rows dated before the newest date it has imported
/// from that file are skipped, and the import still exits successfully. The
/// staging CSV has a fixed name per account, so that state outlives every
/// batch and silently drops genuinely new rows — an older export dropped in
/// after a newer one, a transaction that settles after later ones — which
/// would then be recorded as seen and never offered again. The seen-file is
/// the authoritative dedup, so hledger's is cleared before every run.
fn clear_hledger_latest(staging_csv: &Path) -> Result<()> {
    let name = staging_csv
        .file_name()
        .context("staging CSV path has no file name")?;
    let latest = staging_csv.with_file_name(format!(".latest.{}", name.to_string_lossy()));
    remove_if_present(&latest)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Count the transactions appended to `journal` past its first
/// `previous_len` bytes. Entry headers start with their date; postings are
/// indented and comments start with `;`, so only headers are counted. A
/// journal that shrank counts as nothing appended.
fn count_appended_transactions(journal: &Path, previous_len: u64) -> Result<usize> {
    let bytes = std::fs::read(journal).with_context(|| format!("reading {}", journal.display()))?;
    let start = usize::try_from(previous_len).unwrap_or(usize::MAX);
    let Some(appended) = bytes.get(start..) else {
        return Ok(0);
    };
    let text = String::from_utf8_lossy(appended);
    let headers = text
        .lines()
        .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
        .count();
    Ok(headers)
}

fn write_staging_csv(path: &Path, txs: &[&Transaction]) -> Result<()> {
    let mut writer = csv::WriterBuilder::new().from_path(path)?;
    for tx in txs {
        writer.write_record(&[
            tx.date.format("%Y-%m-%d").to_string(),
            sanitize_field(&tx.payee),
            staging_amount(tx.amount, &tx.currency),
            sanitize_field(&tx.currency),
            sanitize_field(tx.external_id.as_deref().unwrap_or_default()),
        ])?;
    }
    writer.flush()?;
    Ok(())
}

/// The amount as written to the staging CSV: trailing zeros dropped, then
/// padded to the currency's minor units. hledger copies the CSV's precision
/// into the journal, so this posts £-10.20 rather than £-10.2, and ¥1000
/// rather than ¥1000.00. Never truncates: extra precision is kept.
fn staging_amount(amount: Decimal, currency: &str) -> String {
    let mut amount = amount.normalize();
    let minor_units = minor_units(currency);
    if amount.scale() < minor_units {
        amount.rescale(minor_units);
    }
    amount.to_string()
}

/// ISO 4217 minor units: 2 for most currencies, with the zero- and
/// three-decimal exceptions in current use. Unknown codes get 2.
fn minor_units(currency: &str) -> u32 {
    match currency.to_ascii_uppercase().as_str() {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX"
        | "UYI" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        _ => 2,
    }
}

/// Strip control characters (including newlines) from fields that hledger
/// rules interpolate into the journal (`description`, `comment %id`,
/// `currency %currency`). A crafted export with a newline inside a quoted
/// CSV cell could otherwise inject arbitrary journal content — fake
/// transactions or balance-affecting postings — beyond the intended entry.
/// Everything else (spaces, unicode, punctuation) passes through untouched.
pub fn sanitize_field(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn seen_path(staging_dir: &Path, account: &str) -> PathBuf {
    staging_dir.join(format!("{}.seen", account))
}

fn load_seen(staging_dir: &Path, account: &str) -> Result<HashSet<String>> {
    let path = seen_path(staging_dir, account);
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let raw = std::fs::read_to_string(&path)?;
    Ok(raw.lines().map(|l| l.trim().to_string()).collect())
}

fn save_seen(staging_dir: &Path, account: &str, seen: &HashSet<String>) -> Result<()> {
    std::fs::create_dir_all(staging_dir)?;
    let mut lines: Vec<&String> = seen.iter().collect();
    lines.sort();
    let mut out = lines
        .into_iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    out.push('\n');
    crate::fs_guard::write_refusing_symlinks(&seen_path(staging_dir, account), out.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_hledger_latest_removes_only_the_staging_files_state() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("acct.csv");
        let latest = dir.path().join(".latest.acct.csv");
        let other = dir.path().join(".latest.other.csv");
        std::fs::write(&latest, "2026-05-10\n").unwrap();
        std::fs::write(&other, "2026-05-10\n").unwrap();

        clear_hledger_latest(&csv).unwrap();
        assert!(!latest.exists());
        assert!(other.exists(), "other accounts' state is left alone");

        // Absent state is not an error.
        clear_hledger_latest(&csv).unwrap();
    }

    #[test]
    fn staging_amount_pads_to_the_currency_minor_units() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(staging_amount(d("-10.2"), "GBP"), "-10.20");
        assert_eq!(staging_amount(d("2000"), "GBP"), "2000.00");
        assert_eq!(staging_amount(d("-10.200"), "EUR"), "-10.20");
        assert_eq!(staging_amount(d("0.123"), "USD"), "0.123");
        assert_eq!(staging_amount(d("1000.00"), "JPY"), "1000");
        assert_eq!(staging_amount(d("1.5"), "kwd"), "1.500");
        assert_eq!(staging_amount(d("12"), "BTC"), "12.00");
    }

    #[test]
    fn parse_hledger_version_reads_major_and_minor() {
        assert_eq!(
            parse_hledger_version("hledger 1.52.4, linux-x86_64\n"),
            Some((1, 52))
        );
        assert_eq!(
            parse_hledger_version("hledger 2.0, mac-aarch64"),
            Some((2, 0))
        );
        assert_eq!(
            parse_hledger_version("hledger 1.99-g913fd3599-linux-arm64"),
            Some((1, 99))
        );
        assert_eq!(parse_hledger_version("hledger 1.32.3"), Some((1, 32)));
        assert_eq!(parse_hledger_version("hledger"), None);
        assert_eq!(parse_hledger_version(""), None);
    }

    #[test]
    fn count_appended_transactions_counts_only_new_entry_headers() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("j.journal");
        let existing = "2026-04-01 Old\n    assets:bank  GBP-1\n    expenses:other\n";
        std::fs::write(&journal, existing).unwrap();
        let before = existing.len() as u64;
        assert_eq!(count_appended_transactions(&journal, before).unwrap(), 0);

        let appended = "\n2026-05-01 A  ; bank2hledger-id:a\n    assets:bank  GBP-1\n    \
                        expenses:other\n\n2026-05-02 B\n    ; note\n    assets:bank  GBP-2\n    \
                        expenses:other\n";
        std::fs::write(&journal, format!("{existing}{appended}")).unwrap();
        assert_eq!(count_appended_transactions(&journal, before).unwrap(), 2);
        assert_eq!(count_appended_transactions(&journal, 0).unwrap(), 3);
    }

    #[test]
    fn count_appended_transactions_treats_a_shrunk_journal_as_nothing_written() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("j.journal");
        std::fs::write(&journal, "2026-05-01 A\n    a  1\n    b\n").unwrap();
        assert_eq!(count_appended_transactions(&journal, 10_000).unwrap(), 0);
    }
}
