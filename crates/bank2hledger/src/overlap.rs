//! Overlap detection: flag staged transactions that look like transactions
//! already in the journal.
//!
//! Hand-entered history is invisible to the tool's id-based dedup, and
//! hledger 1.52's import does not compare CSV records against journal
//! content either — so re-importing an already-logged period silently
//! duplicates it. This module is the safety net: for each staged row, find
//! the most similar existing journal transaction and warn.
//!
//! A single signal is not enough (amounts drift with FX/fees, payees are
//! spelled differently, dates slip by a few clearing days), so candidates
//! are scored compositely:
//!
//! - **date**: within `max_days` (hard gate), linear decay
//! - **amount**: same currency, relative difference ≤ `amount_tolerance`
//!   (hard gate), linear decay
//! - **payee**: token Jaccard similarity (catches wording differences)
//! - **category**: the account the rules would assign vs the account the
//!   existing entry posted to — exact match 1.0, shared two-level prefix 0.5
//!
//! Score = weighted sum; ≥ `threshold` is flagged. Advisory only: warnings
//! never drop transactions, the user decides (optionally with `--drop-flagged`).

use std::path::Path;

use anyhow::{Context, Result};
use chrono::{Datelike, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::engine::hledger_cmd;

/// Tunable knobs. Deliberately not user-configurable yet: defaults were
/// chosen against real recurring-transaction data, and the tests pin them.
#[derive(Debug, Clone, Copy)]
pub struct Params {
    /// Existing transactions further than this many days from a staged row
    /// can never match it (statement clearing lag).
    pub max_days: i64,
    /// Relative amount difference tolerated (0.05 = 5%: FX spreads, fees).
    pub amount_tolerance: f64,
    /// Payee similarity that counts as an identifying signal (one shared
    /// token of ≥3 characters ≈ 1/3).
    pub min_payee_signal: f64,
    /// Category agreement that counts as an identifying signal (top-level +
    /// leaf match = 0.5, exact = 1.0).
    pub min_category_signal: f64,
    /// When a pair is flagged *only* via the transfer signal (no payee or
    /// category agreement), require at least this composite score — the
    /// transfer interpretation is weaker, so near-exact amount and date are
    /// demanded (0.5 ≈ amount and date both ~exact).
    pub min_transfer_score: f64,
    pub weight_amount: f64,
    pub weight_date: f64,
    pub weight_payee: f64,
    pub weight_category: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            max_days: 4,
            amount_tolerance: 0.05,
            min_payee_signal: 1.0 / 3.0,
            min_category_signal: 0.5,
            min_transfer_score: 0.5,
            weight_amount: 0.35,
            weight_date: 0.25,
            weight_payee: 0.25,
            weight_category: 0.15,
        }
    }
}

/// A transaction in comparable form: the bank-side posting's amount plus the
/// counter-accounts the entry moved money to/from.
#[derive(Debug, Clone, Serialize)]
pub struct Tx {
    pub date: NaiveDate,
    pub payee: String,
    pub amount: Decimal,
    pub currency: String,
    pub counter_accounts: Vec<String>,
}

/// One above-threshold match between a staged row and an existing entry.
#[derive(Debug, Clone, Serialize)]
pub struct Warning {
    pub staged: Tx,
    pub staged_key: String,
    pub existing: Tx,
    pub score: f64,
    pub score_amount: f64,
    pub score_date: f64,
    pub score_payee: f64,
    pub score_category: f64,
}

impl Warning {
    pub fn summary(&self) -> String {
        format!(
            "{} {} {}{}  ←  {} {} {}{}  (score {:.2}: amount {:.2}, date {:.2}, payee {:.2}, category {:.2})",
            self.staged.date,
            self.staged.payee,
            self.staged.amount.normalize(),
            self.staged.currency,
            self.existing.date,
            self.existing.payee,
            self.existing.amount.normalize(),
            self.existing.currency,
            self.score,
            self.score_amount,
            self.score_date,
            self.score_payee,
            self.score_category,
        )
    }

    /// The existing side of the pair, as shown in an interactive choice menu.
    pub fn candidate_line(&self) -> String {
        format!(
            "{} {} {}{}  (score {:.2}: amount {:.2}, date {:.2}, payee {:.2}, category {:.2})",
            self.existing.date,
            self.existing.payee,
            self.existing.amount.normalize(),
            self.existing.currency,
            self.score,
            self.score_amount,
            self.score_date,
            self.score_payee,
            self.score_category,
        )
    }
}

/// Every above-threshold match for one staged row, best first. Staged rows
/// with no matches are omitted entirely.
#[derive(Debug, Clone, Serialize)]
pub struct RowMatches {
    pub staged: Tx,
    pub staged_key: String,
    pub matches: Vec<Warning>,
}

// --- hledger `print -O json` model (only the fields we need) ---

#[derive(Debug, Deserialize)]
struct JsonTx {
    #[serde(rename = "tdate")]
    date: NaiveDate,
    #[serde(rename = "tdescription")]
    description: String,
    #[serde(rename = "tpostings")]
    postings: Vec<JsonPosting>,
}

#[derive(Debug, Deserialize)]
struct JsonPosting {
    #[serde(rename = "paccount")]
    account: String,
    #[serde(rename = "pamount")]
    amount: Vec<JsonAmount>,
}

#[derive(Debug, Deserialize)]
struct JsonAmount {
    #[serde(rename = "acommodity")]
    commodity: String,
    #[serde(rename = "aquantity")]
    quantity: JsonQuantity,
}

#[derive(Debug, Deserialize)]
struct JsonQuantity {
    #[serde(rename = "decimalMantissa")]
    mantissa: i64,
    #[serde(rename = "decimalPlaces")]
    places: u32,
}

fn print_json(args: &[&str]) -> Result<Vec<JsonTx>> {
    let mut cmd = hledger_cmd();
    cmd.arg("print").arg("-O").arg("json");
    for a in args {
        cmd.arg(a);
    }
    let output = cmd
        .output()
        .context("running hledger print for overlap detection")?;
    if !output.status.success() {
        anyhow::bail!(
            "hledger print failed during overlap detection:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).context("parsing hledger print JSON output")
}

/// View a printed transaction from the perspective of `bank_account`: one
/// [`Tx`] per posting on that account, each supplying (amount, currency).
/// Empty when the entry doesn't touch the account (not comparable) or
/// carries no amount in a comparable commodity.
///
/// Hand-entered entries often hold several movements on the bank account,
/// each a separate row in the bank's export — a purchase and its savings
/// round-up, say. Each bank posting is compared on its own. Its
/// counter-accounts are the other postings that exactly balance it (the
/// purchase's expense, the round-up's savings account); when none does, or
/// the entry has a single bank posting, every other posting is a
/// counter-account.
fn perspective(tx: JsonTx, bank_account: &str) -> Vec<Tx> {
    let (bank, others): (Vec<JsonPosting>, Vec<JsonPosting>) = tx
        .postings
        .into_iter()
        .partition(|p| p.account == bank_account);
    // Multi-commodity postings are possible; the amount of interest is
    // whichever comes first (the dominant commodity).
    let first = |p: &JsonPosting| {
        p.amount.first().map(|a| {
            (
                Decimal::new(a.quantity.mantissa, a.quantity.places),
                a.commodity.clone(),
            )
        })
    };
    let all_counters: Vec<String> = others.iter().map(|p| p.account.clone()).collect();
    let single = bank.len() == 1;
    bank.iter()
        .filter_map(|p| {
            let (amount, currency) = first(p)?;
            let paired: Vec<String> = if single {
                vec![]
            } else {
                others
                    .iter()
                    .filter(|o| first(o) == Some((-amount, currency.clone())))
                    .map(|o| o.account.clone())
                    .collect()
            };
            Some(Tx {
                date: tx.date,
                payee: tx.description.clone(),
                amount,
                currency,
                counter_accounts: if paired.is_empty() {
                    all_counters.clone()
                } else {
                    paired
                },
            })
        })
        .collect()
}

/// Compare staged rows against the existing journal. Returns one
/// [`RowMatches`] per staged row that has at least one above-threshold
/// match, in staging order, candidates sorted best-first.
pub fn find_overlaps(
    journal: &Path,
    staging_csv: &Path,
    rules: &Path,
    bank_account: &str,
    staged_keys: &[String],
    params: &Params,
) -> Result<Vec<RowMatches>> {
    // The staging rows are date-sorted and their dedup keys collected in
    // that same order; hledger print preserves input order, so zipping the
    // printed transactions with the keys keeps them aligned. A length
    // mismatch would mean a parsing surprise — be conservative and skip
    // flagging entirely rather than mis-attribute warnings.
    let staged = render_staged(staging_csv, rules, bank_account)?;
    if staged.len() != staged_keys.len() {
        return Ok(vec![]);
    }

    let journal_json = print_json(&["-f", journal.to_str().context("journal path not UTF-8")?])?;
    let existing: Vec<Tx> = journal_json
        .into_iter()
        .flat_map(|t| perspective(t, bank_account))
        .collect();

    // Index the journal by day so each staged row only visits the entries
    // inside its ±max_days window instead of the whole journal: the pairwise
    // scan must stay linear-ish when a large export meets a large journal.
    let mut by_day: std::collections::HashMap<i64, Vec<&Tx>> =
        std::collections::HashMap::with_capacity(existing.len());
    for ex in &existing {
        by_day
            .entry(ex.date.num_days_from_ce() as i64)
            .or_default()
            .push(ex);
    }

    let mut rows = Vec::new();
    for (staged_tx, key) in staged.iter().zip(staged_keys.iter()) {
        let matches = candidates_for_row(staged_tx, key, &by_day, params);
        if matches.is_empty() {
            continue;
        }
        rows.push(RowMatches {
            staged: staged_tx.clone(),
            staged_key: key.clone(),
            matches,
        });
    }
    Ok(rows)
}

/// Hard cap on retained candidates per staged row: a journal pathologically
/// dense in same-window, same-amount, same-payee entries must not turn one
/// import into unbounded memory. The retained set is always the
/// highest-scoring ones.
const MAX_CANDIDATES_PER_ROW: usize = 50;

/// All above-threshold matches for one staged row, best-first, capped at
/// [`MAX_CANDIDATES_PER_ROW`]. Only journal entries whose date falls inside
/// the ±`max_days` window are visited.
fn candidates_for_row(
    staged: &Tx,
    staged_key: &str,
    by_day: &std::collections::HashMap<i64, Vec<&Tx>>,
    params: &Params,
) -> Vec<Warning> {
    let mut matches: Vec<Warning> = Vec::new();
    let sort_best_first = |m: &mut Vec<Warning>| {
        m.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    };
    let base = staged.date.num_days_from_ce() as i64;
    for day in (base - params.max_days)..=(base + params.max_days) {
        let Some(bucket) = by_day.get(&day) else {
            continue;
        };
        for ex in bucket {
            if let Some(w) = score_pair(staged, staged_key, ex, params) {
                matches.push(w);
                // Keep the running top-K invariant: everything seen so far's
                // best MAX_CANDIDATES_PER_ROW is retained, bounding memory.
                if matches.len() >= MAX_CANDIDATES_PER_ROW * 2 {
                    sort_best_first(&mut matches);
                    matches.truncate(MAX_CANDIDATES_PER_ROW);
                }
            }
        }
    }
    sort_best_first(&mut matches);
    matches.truncate(MAX_CANDIDATES_PER_ROW);
    matches
}

/// Predicted view of the staged rows, in staging order: runs the *user's*
/// rules via hledger itself, so counter-accounts are exactly what import
/// will post.
pub(crate) fn render_staged(
    staging_csv: &Path,
    rules: &Path,
    bank_account: &str,
) -> Result<Vec<Tx>> {
    let staged_json = print_json(&[
        "-f",
        staging_csv.to_str().context("staging path not UTF-8")?,
        "--rules",
        rules.to_str().context("rules path not UTF-8")?,
    ])?;
    Ok(staged_json
        .into_iter()
        .flat_map(|t| perspective(t, bank_account))
        .collect())
}

/// Score one pair; `Some` when both hard gates pass and the composite score
/// reaches the threshold.
/// Normalize commodity symbols so journal-side spellings (£, €) compare
/// equal to the ISO codes the CSV imports use (GBP, EUR).
fn normalize_commodity(c: &str) -> &str {
    match c {
        "£" => "GBP",
        "€" => "EUR",
        "$" | "US$" => "USD",
        "¥" => "JPY",
        other => other,
    }
}

fn score_pair(staged: &Tx, staged_key: &str, existing: &Tx, params: &Params) -> Option<Warning> {
    if normalize_commodity(&staged.currency) != normalize_commodity(&existing.currency) {
        return None;
    }
    let day_diff =
        ((staged.date.num_days_from_ce() - existing.date.num_days_from_ce()).abs()) as i64;
    if day_diff > params.max_days {
        return None;
    }
    let denom = staged.amount.abs().max(existing.amount.abs());
    if denom.is_zero() {
        return None;
    }
    let rel_diff = ((staged.amount - existing.amount).abs() / denom).to_f64()?;
    if rel_diff > params.amount_tolerance {
        return None;
    }

    let score_amount = 1.0 - rel_diff / params.amount_tolerance;
    let score_date = 1.0 - day_diff as f64 / (params.max_days as f64 + 1.0);
    let score_payee = payee_similarity(&staged.payee, &existing.payee);
    let score_category = category_similarity(&staged.counter_accounts, &existing.counter_accounts);

    // Beyond the amount+date gates, require at least one identifying
    // signal: similar wording OR agreeing category. Same amount on the same
    // day alone matches every same-priced coffee and must stay silent.
    //
    // Exception: when the existing entry is itself a transfer between money
    // accounts (assets/liabilities/equity counter-accounts), the staged row
    // is likely the OTHER side of the same transfer, imported from the
    // second account's export. Its payee and counter-account naturally
    // disagree (the staged side still sits in the catch-all), so the normal
    // signals would miss it and the transfer would be double-counted.
    let existing_is_transfer = existing
        .counter_accounts
        .iter()
        .any(|a| is_money_account(a));
    let has_identifying_signal =
        score_payee >= params.min_payee_signal || score_category >= params.min_category_signal;
    let score = params.weight_amount * score_amount
        + params.weight_date * score_date
        + params.weight_payee * score_payee
        + params.weight_category * score_category;

    if !has_identifying_signal {
        if !existing_is_transfer {
            return None;
        }
        // Transfer interpretation only: without any identifying signal the
        // match is weaker, so demand a near-exact amount and date.
        if score < params.min_transfer_score {
            return None;
        }
    }
    Some(Warning {
        staged: staged.clone(),
        staged_key: staged_key.to_string(),
        existing: existing.clone(),
        score,
        score_amount,
        score_date,
        score_payee,
        score_category,
    })
}

/// Balance-sheet accounts indicate a transfer between the user's own
/// accounts — the strongest duplicate signal for cross-side imports.
fn is_money_account(account: &str) -> bool {
    account.starts_with("assets:")
        || account.starts_with("liabilities:")
        || account.starts_with("equity")
}

/// Token Jaccard on lowercased alphanumeric runs of length ≥ 3. Handles the
/// common wording drift: "BIG LANDLORD LTD" vs "Big Landlord" share "landlord".
fn payee_similarity(a: &str, b: &str) -> f64 {
    let tokens = |s: &str| -> std::collections::HashSet<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| t.chars().count() >= 3)
            .map(String::from)
            .collect()
    };
    let (a, b) = (tokens(a), tokens(b));
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(&b).count() as f64;
    let union = (a.len() + b.len()) as f64 - inter;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// Counter-account agreement: exact match 1.0; 0.5 when top-level and leaf
/// components match (e.g. `expenses:rent` vs `expenses:home:rent`, or
/// `expenses:fuel` vs `expenses:car:fuel` — the taxonomy near-duplicates that
/// actually occur in hand-maintained journals); else 0. Splits take the best
/// counter-account.
fn category_similarity(staged: &[String], existing: &[String]) -> f64 {
    staged
        .iter()
        .map(|s| {
            existing
                .iter()
                .map(|e| {
                    if s == e {
                        1.0
                    } else {
                        let sp: Vec<&str> = s.split(':').collect();
                        let ep: Vec<&str> = e.split(':').collect();
                        if sp[0] == ep[0] && sp.last() == ep.last() {
                            0.5
                        } else {
                            0.0
                        }
                    }
                })
                .fold(0.0, f64::max)
        })
        .fold(0.0, f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    pub(super) fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    pub(super) fn tx(date: NaiveDate, payee: &str, amount: &str, counters: &[&str]) -> Tx {
        Tx {
            date,
            payee: payee.into(),
            amount: Decimal::from_str_exact(amount).unwrap(),
            currency: "GBP".into(),
            counter_accounts: counters.iter().map(|s| s.to_string()).collect(),
        }
    }

    pub(super) fn params() -> Params {
        Params::default()
    }

    #[test]
    fn exact_duplicate_scores_full() {
        let a = tx(
            d(2026, 9, 1),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let b = tx(
            d(2026, 9, 1),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let w = score_pair(&a, "k", &b, &params()).unwrap();
        assert!(w.score > 0.95, "{}", w.score);
    }

    #[test]
    fn different_description_same_category_still_flags() {
        // The user's scenario: wording drifts, amount drifts a little,
        // category agrees.
        let a = tx(
            d(2026, 9, 1),
            "BIG LANDLORD LTD",
            "-1347.50",
            &["expenses:home:rent"],
        );
        let b = tx(
            d(2026, 9, 3),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let w = score_pair(&a, "k", &b, &params()).unwrap();
        assert!(w.score >= 0.7, "{}", w.score);
        assert!(w.score_payee > 0.3 && w.score_payee < 1.0);
        assert_eq!(w.score_category, 1.0);
    }

    #[test]
    fn near_prefix_category_counts_partially() {
        assert_eq!(
            category_similarity(
                &["expenses:rent".to_string()],
                &["expenses:home:rent".to_string()]
            ),
            0.5
        );
        // Through the full scorer: with a ≥3-char payee the partial category
        // credit plus agreement on amount/date/payee crosses the threshold.
        let a = tx(d(2026, 9, 1), "Landlord", "-10.00", &["expenses:rent"]);
        let b = tx(d(2026, 9, 1), "Landlord", "-10.00", &["expenses:home:rent"]);
        let w = score_pair(&a, "k", &b, &params()).unwrap();
        assert_eq!(w.score_category, 0.5);
    }

    #[test]
    fn amount_beyond_tolerance_never_matches() {
        let a = tx(
            d(2026, 9, 1),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let b = tx(
            d(2026, 9, 1),
            "Big Landlord",
            "-1000.00",
            &["expenses:home:rent"],
        );
        assert!(score_pair(&a, "k", &b, &params()).is_none());
    }

    #[test]
    fn date_beyond_window_never_matches() {
        let a = tx(
            d(2026, 9, 1),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let b = tx(
            d(2026, 9, 20),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        assert!(score_pair(&a, "k", &b, &params()).is_none());
    }

    #[test]
    fn different_category_and_payee_stays_below_threshold() {
        // Same amount and day, but nothing else in common: a genuinely new
        // transaction that happens to cost the same.
        let a = tx(
            d(2026, 9, 1),
            "WEIRD UNKNOWN SHOP",
            "-1350.00",
            &["expenses:other"],
        );
        let b = tx(
            d(2026, 9, 1),
            "Coffee Bar 9",
            "-1350.00",
            &["expenses:foods:restaurants"],
        );
        assert!(score_pair(&a, "k", &b, &params()).is_none());
    }

    #[test]
    fn currency_mismatch_never_matches() {
        let a = tx(d(2026, 9, 1), "X", "-10.00", &["expenses:other"]);
        let mut b = tx(d(2026, 9, 1), "X", "-10.00", &["expenses:other"]);
        b.currency = "EUR".into();
        assert!(score_pair(&a, "k", &b, &params()).is_none());
    }

    #[test]
    fn commodity_symbols_match_iso_codes() {
        // Journals hand-entered with £ symbols must compare equal to the
        // GBP commodity the CSV imports carry.
        let a = tx(
            d(2026, 9, 1),
            "Octopus Energy",
            "-149.98",
            &["expenses:electricity_and_gas"],
        );
        let mut b = tx(
            d(2026, 9, 2),
            "Octopus Energy",
            "-149.98",
            &["expenses:electricity_and_gas"],
        );
        b.currency = "£".into();
        let w = score_pair(&a, "k", &b, &params()).unwrap();
        assert!(w.score > 0.9, "{}", w.score);
        // ...while genuinely different currencies still never match.
        b.currency = "€".into();
        assert!(score_pair(&a, "k", &b, &params()).is_none());
    }

    /// A printed journal entry, as `hledger print -O json` describes it.
    fn json_tx(date: NaiveDate, description: &str, postings: &[(&str, &str)]) -> JsonTx {
        JsonTx {
            date,
            description: description.into(),
            postings: postings
                .iter()
                .map(|(account, amount)| {
                    let amount = Decimal::from_str_exact(amount).unwrap();
                    JsonPosting {
                        account: account.to_string(),
                        amount: vec![JsonAmount {
                            commodity: "£".into(),
                            quantity: JsonQuantity {
                                mantissa: amount.mantissa() as i64,
                                places: amount.scale(),
                            },
                        }],
                    }
                })
                .collect(),
        }
    }

    const BANK: &str = "assets:banks:revolut:personal";

    #[test]
    fn perspective_views_each_bank_posting_with_its_balancing_counter() {
        // A purchase and its savings round-up, hand-entered as one entry.
        let views = perspective(
            json_tx(
                d(2026, 8, 30),
                "Youtube (sub Ancapsu)",
                &[
                    (BANK, "-0.99"),
                    ("expenses:subscriptions", "0.99"),
                    (BANK, "-0.01"),
                    ("assets:savings:revolut", "0.01"),
                ],
            ),
            BANK,
        );
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].amount, Decimal::from_str_exact("-0.99").unwrap());
        assert_eq!(views[0].counter_accounts, ["expenses:subscriptions"]);
        assert_eq!(views[1].amount, Decimal::from_str_exact("-0.01").unwrap());
        assert_eq!(views[1].counter_accounts, ["assets:savings:revolut"]);
    }

    #[test]
    fn perspective_keeps_every_counter_when_nothing_balances_a_posting() {
        let single = perspective(
            json_tx(
                d(2026, 9, 1),
                "Big Shop",
                &[
                    (BANK, "-30.00"),
                    ("expenses:groceries", "20.00"),
                    ("expenses:household", "10.00"),
                ],
            ),
            BANK,
        );
        assert_eq!(single.len(), 1);
        assert_eq!(
            single[0].counter_accounts,
            ["expenses:groceries", "expenses:household"]
        );

        let unbalanced = perspective(
            json_tx(
                d(2026, 9, 1),
                "Two payments",
                &[
                    (BANK, "-5.00"),
                    (BANK, "-7.00"),
                    ("expenses:shopping", "12.00"),
                ],
            ),
            BANK,
        );
        assert_eq!(unbalanced.len(), 2);
        assert!(unbalanced
            .iter()
            .all(|v| v.counter_accounts == ["expenses:shopping"]));

        assert!(perspective(
            json_tx(
                d(2026, 9, 1),
                "Elsewhere",
                &[
                    ("assets:banks:monzo:joint", "-1.00"),
                    ("expenses:x", "1.00")
                ],
            ),
            BANK,
        )
        .is_empty());
    }

    #[test]
    fn purchase_with_folded_round_up_matches_the_purchase_row() {
        // The bank exports the purchase and the round-up as separate rows;
        // each must find its own posting in the hand-entered entry.
        let existing = perspective(
            json_tx(
                d(2026, 8, 30),
                "Youtube (sub Ancapsu)",
                &[
                    (BANK, "-0.99"),
                    ("expenses:subscriptions", "0.99"),
                    (BANK, "-0.01"),
                    ("assets:savings:revolut", "0.01"),
                ],
            ),
            BANK,
        );
        let purchase = tx(
            d(2026, 8, 30),
            "YouTube",
            "-0.99",
            &["expenses:subscriptions"],
        );
        let round_up = tx(
            d(2026, 8, 30),
            "To GBP Savings",
            "-0.01",
            &["assets:savings:revolut"],
        );
        let best = |staged: &Tx| {
            existing
                .iter()
                .filter_map(|e| score_pair(staged, "k", e, &params()))
                .map(|w| (w.existing.amount, w.score))
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        };
        let (amount, score) = best(&purchase).expect("purchase not flagged");
        assert_eq!(amount, Decimal::from_str_exact("-0.99").unwrap());
        assert!(score > 0.8, "{score}");
        let (amount, _) = best(&round_up).expect("round-up not flagged");
        assert_eq!(amount, Decimal::from_str_exact("-0.01").unwrap());
    }

    #[test]
    fn payee_similarity_handles_wording_drift() {
        // {big, landlord, ltd} ∩ {big, landlord} / union(3) = 2/3
        assert!((payee_similarity("BIG LANDLORD LTD", "Big Landlord") - 2.0 / 3.0).abs() < 1e-9);
        // Jaccard penalizes extra tokens: {tesco, stores, 1234} vs {tesco}.
        assert!((payee_similarity("tesco stores 1234", "Tesco") - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(payee_similarity("abc", "xyz"), 0.0);
    }
}

#[cfg(test)]
mod bounded_scan_tests {
    use super::tests::{d, params, tx};
    use super::*;
    use std::collections::HashMap;

    /// A journal pathologically dense in identical entries (duplicated file,
    /// programmatically generated journal, or a hostile one) must not blow up
    /// the import: candidates per row are capped, best-first.
    #[test]
    fn dense_journal_candidates_are_capped_and_best_first() {
        let params = params();
        let staged = tx(
            d(2026, 9, 1),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let mut by_day: HashMap<i64, Vec<&Tx>> = HashMap::new();
        let keep: Vec<Tx> = (0..5_000)
            .map(|_| {
                tx(
                    d(2026, 9, 1),
                    "Big Landlord",
                    "-1350.00",
                    &["expenses:home:rent"],
                )
            })
            .collect();
        for e in &keep {
            by_day
                .entry(e.date.num_days_from_ce() as i64)
                .or_default()
                .push(e);
        }
        let matches = candidates_for_row(&staged, "k", &by_day, &params);
        assert_eq!(matches.len(), MAX_CANDIDATES_PER_ROW);
        // Best-first ordering.
        for w in matches.windows(2) {
            assert!(w[0].score >= w[1].score);
        }
        // The invariant that matters: the retained candidates are all
        // above-threshold matches (not padding).
        assert!(matches.iter().all(|w| w.score > 0.0));
    }

    /// The day-bucketed scan must behave exactly like the old full scan at
    /// the window edges: +4 and -4 days still match, +5 does not.
    #[test]
    fn bucketed_window_matches_edge_days_only() {
        let params = params();
        let staged = tx(
            d(2026, 9, 10),
            "Big Landlord",
            "-1350.00",
            &["expenses:home:rent"],
        );
        let entries = vec![
            tx(
                d(2026, 9, 6),
                "Big Landlord",
                "-1350.00",
                &["expenses:home:rent"],
            ), // -4: match
            tx(
                d(2026, 9, 14),
                "Big Landlord",
                "-1350.00",
                &["expenses:home:rent"],
            ), // +4: match
            tx(
                d(2026, 9, 5),
                "Big Landlord",
                "-1350.00",
                &["expenses:home:rent"],
            ), // -5: no
            tx(
                d(2026, 9, 15),
                "Big Landlord",
                "-1350.00",
                &["expenses:home:rent"],
            ), // +5: no
        ];
        let mut by_day: HashMap<i64, Vec<&Tx>> = HashMap::new();
        for e in &entries {
            by_day
                .entry(e.date.num_days_from_ce() as i64)
                .or_default()
                .push(e);
        }
        let matches = candidates_for_row(&staged, "k", &by_day, &params);
        assert_eq!(matches.len(), 2, "only ±4-day entries may match");
        assert!(matches
            .iter()
            .all(|w| (w.existing.date - d(2026, 9, 6)).num_days().abs() == 0
                || (w.existing.date - d(2026, 9, 14)).num_days().abs() == 0));
    }
}
