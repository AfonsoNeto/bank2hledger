//! Engine-level integration tests with the real hledger binary:
//! dedup semantics, since filters, multi-account state, file binding,
//! staging/rules generation, and failure isolation. Each test self-skips
//! when hledger is absent (CI installs it).

use std::path::{Path, PathBuf};

use bank2hledger::config::{AccountConfig, Config};
use bank2hledger::engine;
use bank2hledger::rules::{exact_description_pattern, NewRule};
use chrono::NaiveDate;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn hledger_available() -> bool {
    std::process::Command::new(std::env::var("HLEDGER").unwrap_or_else(|_| "hledger".into()))
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn skip_or_panic() -> bool {
    if hledger_available() {
        true
    } else {
        eprintln!("skipping: hledger not on PATH");
        false
    }
}

struct Rig {
    #[allow(dead_code)]
    dir: tempfile::TempDir,
    config: Config,
    in_dir: PathBuf,
    staging: PathBuf,
    rules_dir: PathBuf,
}

fn rig(accounts: Vec<AccountConfig>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let in_dir = dir.path().join("in");
    let staging = dir.path().join("staging");
    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&in_dir).unwrap();
    let config = Config {
        journal: dir.path().join("j.journal"),
        in_dir: in_dir.clone(),
        staging_dir: staging.clone(),
        rules_dir: rules_dir.clone(),
        accounts,
        fetchers: vec![],
    };
    std::fs::write(&config.journal, "").unwrap();
    Rig {
        dir,
        config,
        in_dir,
        staging,
        rules_dir,
    }
}

fn acct(name: &str, profile: &str, hledger_account: &str) -> AccountConfig {
    AccountConfig {
        name: name.to_string(),
        profile: profile.to_string(),
        hledger_account: hledger_account.to_string(),
        generic: None,
    }
}

fn journal_text(rig: &Rig) -> String {
    std::fs::read_to_string(&rig.config.journal).unwrap()
}

fn monzo_row(id: &str, date: &str, name: &str, amount: &str) -> String {
    format!(
        "{id},{date},10:00:00,CARD_PAYMENT,{name},,Shopping,{amount},GBP,{amount},GBP,,,,{name},,,{amount},\n",
    )
}

/// A categorizer that leaves every uncategorized row in the catch-all.
fn leave(_: &engine::CategorizeRequest) -> anyhow::Result<Option<NewRule>> {
    Ok(None)
}

const MONZO_HEADER: &str = "Transaction ID,Date,Time,Type,Name,Emoji,Category,Amount,Currency,Local amount,Local currency,Notes and #tags,Address,Receipt,Description,Category split,Money Out,Money In\n";

/// Dry-run leaves journal AND seen-state untouched; a real run after it
/// still imports everything.
#[test]
fn dry_run_writes_nothing_anywhere() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::copy(
        fixture("monzo-sample.csv"),
        rig.in_dir.join("test-acct.csv"),
    )
    .unwrap();

    for _ in 0..2 {
        let outcomes = engine::run(&rig.config, &[], true, None).unwrap();
        assert_eq!(outcomes[0].new_count, 30);
        assert!(outcomes[0]
            .preview
            .as_ref()
            .unwrap()
            .contains("assets:bank:test"));
    }
    assert_eq!(journal_text(&rig), "");
    assert!(
        !rig.staging.join("test-acct.seen").exists(),
        "dry run must not record seen ids"
    );

    engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(
        journal_text(&rig)
            .lines()
            .filter(|l| l.starts_with("20"))
            .count(),
        30
    );
}

/// The headline dedup guarantee: two identical purchases on the same day
/// (differing only by bank id) both survive, which plain hledger dedup
/// would collapse.
#[test]
fn identical_same_day_transactions_both_import() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_a", "01/05/2026", "City Coffee", "-3.80"),
            monzo_row("tx_b", "01/05/2026", "City Coffee", "-3.80"),
        ),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();
    let text = journal_text(&rig);
    assert_eq!(
        text.lines().filter(|l| l.starts_with("2026-05-01")).count(),
        2
    );
    assert!(text.contains("bank2hledger-id:tx_a"));
    assert!(text.contains("bank2hledger-id:tx_b"));
}

/// Exports without ids (Revolut) fall back to date+payee+amount keys; a
/// re-dropped file must still be a no-op.
#[test]
fn synthetic_dedup_for_id_less_exports() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "revolut_xls", "assets:bank:test")]);
    std::fs::copy(
        fixture("revolut-sample.xls"),
        rig.in_dir.join("test-acct.xls"),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();
    let before = journal_text(&rig);
    assert_eq!(before.lines().filter(|l| l.starts_with("20")).count(), 11);

    // Re-drop the same file under a new name (as users do).
    std::fs::copy(
        fixture("revolut-sample.xls"),
        rig.in_dir.join("test-acct-copy.xls"),
    )
    .unwrap();
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 0);
    assert_eq!(journal_text(&rig), before);
}

/// Without bank ids, two genuine identical rows on the same day (two £1.00
/// savings round-ups) must both import, while an overlapping export that
/// repeats them adds nothing.
#[test]
fn identical_same_day_rows_without_ids_both_import() {
    if !skip_or_panic() {
        return;
    }
    const HEADER: &str =
        "Type,Product,Started Date,Completed Date,Description,Amount,Fee,Currency,State,Balance\n";
    const PAIR: &str = "\
        Transfer,Current,2026-12-06 13:49:05,2026-12-06 13:49:06,To GBP Savings,-1,0,GBP,COMPLETED,50.53\n\
        Transfer,Current,2026-12-06 13:56:34,2026-12-06 13:56:35,To GBP Savings,-1,0,GBP,COMPLETED,49.53\n";
    let rig = rig(vec![acct("test-acct", "revolut_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct-1.csv"),
        format!("{HEADER}{PAIR}"),
    )
    .unwrap();
    // A later export overlapping the first: the same pair plus a new row.
    std::fs::write(
        rig.in_dir.join("test-acct-2.csv"),
        format!(
            "{HEADER}{PAIR}\
             Card Payment,Current,2026-12-07 09:00:00,2026-12-07 09:00:01,Asda,-12.39,0,GBP,COMPLETED,37.14\n"
        ),
    )
    .unwrap();

    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 3);
    assert_eq!(outcomes[0].already_seen, 2);
    let text = journal_text(&rig);
    assert_eq!(
        text.lines()
            .filter(|l| l.starts_with("2026-12-06 To GBP Savings"))
            .count(),
        2
    );

    // Re-running over the same files is a no-op.
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 0);
    assert_eq!(journal_text(&rig), text);
}

/// A second file overlapping an earlier import only contributes its new rows.
#[test]
fn overlapping_files_only_add_new_rows() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "Shop A", "-1.00")
        ),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();

    // Later export re-contains tx_a and adds tx_b.
    std::fs::write(
        rig.in_dir.join("test-acct-later.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_a", "01/05/2026", "Shop A", "-1.00"),
            monzo_row("tx_b", "02/05/2026", "Shop B", "-2.00"),
        ),
    )
    .unwrap();
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 1);
    // tx_a appears in both files, so it is counted seen twice.
    assert_eq!(outcomes[0].already_seen, 2);
    let text = journal_text(&rig);
    assert!(text.contains("bank2hledger-id:tx_b"));
    assert_eq!(text.lines().filter(|l| l.starts_with("20")).count(), 2);
}

/// A batch dated before an earlier import's newest row (an older export
/// dropped in after a newer one) still imports in full. hledger's own
/// `.latest` dedup would skip every row and still exit successfully.
#[test]
fn older_rows_after_a_newer_import_still_import() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct-may.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_may", "10/05/2026", "Shop May", "-3.00")
        ),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();

    std::fs::write(
        rig.in_dir.join("test-acct-april.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_a", "01/04/2026", "Shop A", "-1.00"),
            monzo_row("tx_b", "02/04/2026", "Shop B", "-2.00"),
        ),
    )
    .unwrap();
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 2);
    let text = journal_text(&rig);
    assert!(text.contains("bank2hledger-id:tx_a") && text.contains("bank2hledger-id:tx_b"));
    assert_eq!(text.lines().filter(|l| l.starts_with("20")).count(), 3);
}

#[test]
fn since_filter_excludes_older_transactions() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}{}",
            monzo_row("tx_a", "10/05/2026", "Old", "-1.00"),
            monzo_row("tx_b", "15/05/2026", "Edge", "-2.00"),
            monzo_row("tx_c", "20/05/2026", "New", "-3.00"),
        ),
    )
    .unwrap();
    let since = NaiveDate::from_ymd_opt(2026, 5, 15).unwrap();
    let outcomes = engine::run(&rig.config, &[], false, Some(since)).unwrap();
    assert_eq!(outcomes[0].new_count, 2);
    let text = journal_text(&rig);
    assert!(text.contains("bank2hledger-id:tx_b") && text.contains("bank2hledger-id:tx_c"));
    assert!(!text.contains("bank2hledger-id:tx_a"));

    // A later run without --since must NOT import tx_a: the since-limited
    // run recorded what it imported, and tx_a was filtered out entirely.
    // (Documented semantics: --since is a preview-scope tool; gaps are the
    // user's choice. The seen-file only records what was offered.)
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 1, "only tx_a remains unseen");
}

#[test]
fn multi_account_state_is_independent() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![
        acct("acct-a", "monzo_csv", "assets:bank:a"),
        acct("acct-b", "monzo_csv", "assets:bank:b"),
    ]);
    std::fs::write(
        rig.in_dir.join("acct-a.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "Shop A", "-1.00")
        ),
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("acct-b.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "Shop A", "-1.00")
        ),
    )
    .unwrap();

    // Same bank id in both accounts: both import (different hledger accounts).
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 1);
    assert_eq!(outcomes[1].new_count, 1);
    let text = journal_text(&rig);
    assert!(text.contains("assets:bank:a"));
    assert!(text.contains("assets:bank:b"));

    // Account filtering: importing only acct-b is a no-op and leaves a alone.
    let outcomes = engine::run(&rig.config, &["acct-b".to_string()], false, None).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].account, "acct-b");
    assert_eq!(outcomes[0].new_count, 0);
}

#[test]
fn files_bind_to_accounts_by_name_prefix() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "A", "-1.00")
        ),
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct-2026-05.xls.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_b", "02/05/2026", "B", "-2.00")
        ),
    )
    .unwrap();
    // Not bound to any account: must be ignored entirely.
    std::fs::write(
        rig.in_dir.join("unrelated-bank.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_x", "03/05/2026", "X", "-3.00")
        ),
    )
    .unwrap();

    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 2);
    let text = journal_text(&rig);
    assert!(text.contains("bank2hledger-id:tx_a") && text.contains("bank2hledger-id:tx_b"));
    assert!(!text.contains("tx_x"), "unbound files must not be imported");
}

#[test]
fn staging_csv_and_rules_files_are_generated() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::copy(
        fixture("monzo-sample.csv"),
        rig.in_dir.join("test-acct.csv"),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();

    let staging = std::fs::read_to_string(rig.staging.join("test-acct.csv")).unwrap();
    assert_eq!(staging.lines().count(), 30, "normalized rows, no header");
    let first = staging.lines().next().unwrap();
    let fields: Vec<&str> = first.split(',').collect();
    assert_eq!(fields.len(), 5, "date,description,amount,currency,id");
    assert_eq!(fields[0], "2026-05-01");

    assert!(rig.rules_dir.join("test-acct.rules").exists());
    // The seen-file records exactly the imported ids.
    let seen = std::fs::read_to_string(rig.staging.join("test-acct.seen")).unwrap();
    assert_eq!(
        seen.lines().filter(|l| l.starts_with("id:tx_anon")).count(),
        30
    );
}

/// Deleting the seen-file re-offers everything. hledger's own `.latest`
/// dedup is disabled (it silently drops genuinely new rows), so overlap
/// detection is what catches the re-offered rows: each one is flagged
/// against the journal entry it duplicates.
#[test]
fn deleting_seen_state_re_offers_and_overlap_flags_duplicates() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_a", "01/05/2026", "Shop A", "-1.00"),
            monzo_row("tx_b", "03/05/2026", "Shop B", "-2.00"),
        ),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();

    std::fs::remove_file(rig.staging.join("test-acct.seen")).unwrap();
    let outcomes = engine::run(&rig.config, &[], true, None).unwrap();
    assert_eq!(outcomes[0].new_count, 2);
    assert_eq!(
        outcomes[0].warnings.len(),
        2,
        "every re-offered row must be flagged as a possible duplicate"
    );
}

#[test]
fn multi_currency_postings_keep_their_commodity() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "revolut_xls", "assets:bank:test")]);
    std::fs::copy(
        fixture("revolut-sample.xls"),
        rig.in_dir.join("test-acct.xls"),
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();
    let text = journal_text(&rig);
    assert!(
        text.contains("EUR"),
        "EUR postings must carry the EUR commodity:\n{text}"
    );
    assert!(text.contains("GBP"));
}

#[test]
fn unparseable_files_fail_with_context_and_record_nothing() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        b"not,a,real,monzo,export\n1,2,3,4,5\n",
    )
    .unwrap();
    let err = engine::run(&rig.config, &[], false, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("parsing"), "{err}");
    assert!(
        !rig.staging.join("test-acct.seen").exists(),
        "failed runs record nothing"
    );
    assert_eq!(journal_text(&rig), "");
}

/// If hledger rejects the batch (e.g. broken user-edited rules), the seen
/// state must not advance, so fixing the rules and re-running recovers.
#[test]
fn hledger_rejection_does_not_advance_state() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "A", "-1.00")
        ),
    )
    .unwrap();
    std::fs::create_dir_all(&rig.rules_dir).unwrap();
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\nif\n(((\n  account2 x\n",
    )
    .unwrap();
    assert!(
        engine::run(&rig.config, &[], false, None).is_err(),
        "invalid regex must fail"
    );
    assert!(
        !rig.staging.join("test-acct.seen").exists(),
        "state must not advance on failure"
    );

    // User fixes the rules; the same data imports cleanly.
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\naccount1 assets:bank:test\n\
         account2 expenses:other\ncomment bank2hledger-id:%id\n",
    )
    .unwrap();
    engine::run(&rig.config, &[], false, None).unwrap();
    assert!(journal_text(&rig).contains("bank2hledger-id:tx_a"));
}

/// Empty in-dir and unknown account names are handled gracefully.
#[test]
fn empty_input_and_unknown_accounts() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 0);
    assert_eq!(journal_text(&rig), "");

    assert!(engine::run(&rig.config, &["ghost".to_string()], false, None).is_err());
}

/// A malicious export with control characters (e.g. newlines) inside quoted
/// CSV cells must not be able to inject journal content beyond the intended
/// transaction: one row in, one transaction out, no embedded newlines.
#[test]
fn control_characters_in_fields_cannot_inject_journal_content() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    // The transaction id tries to break out of the comment line and
    // fabricate a second, balance-modifying transaction. It rides in a
    // properly quoted multiline CSV cell — exactly how such an export
    // would look on disk.
    let evil_id = "tx_evil\n2026-05-02 Evil\n    assets:bank:test  -9999\n    expenses:other  9999";
    let evil_id_csv = format!("\"{}\"", evil_id.replace('"', "\"\""));
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{},01/05/2026,10:00:00,CARD_PAYMENT,Shop,,Shopping,-1.00,GBP,-1.00,GBP,,,,Shop,,,-1.00,\n",
            evil_id_csv,
        ),
    )
    .unwrap();

    engine::run(&rig.config, &[], false, None).unwrap();
    let text = journal_text(&rig);
    assert_eq!(
        text.lines().filter(|l| l.starts_with("20")).count(),
        1,
        "exactly one transaction may be created:\n{text}"
    );
    // The hostile content survives only flattened onto the inert comment
    // line; no posting line may reference the injected amount.
    assert_eq!(
        text.lines()
            .filter(|l| l.starts_with(' ') && l.contains("-9999"))
            .count(),
        0,
        "injected posting must not exist:\n{text}"
    );
    // The staging CSV carries the sanitized field.
    let staging = std::fs::read_to_string(rig.staging.join("test-acct.csv")).unwrap();
    assert!(!staging
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r'));
}

#[test]
fn sanitize_field_replaces_control_chars_keeps_everything_else() {
    use bank2hledger::engine::sanitize_field;
    assert_eq!(sanitize_field("Café Ltd — ok"), "Café Ltd — ok");
    assert_eq!(sanitize_field("line1\nline2"), "line1 line2");
    assert_eq!(sanitize_field("tab\there"), "tab here");
    assert_eq!(sanitize_field("nul\u{0}byte"), "nul byte");
    assert_eq!(sanitize_field("delete\u{7f}char"), "delete char");
}

/// End-to-end: a hand-logged recurring transaction and a bank export
/// containing its next occurrence (different wording, amount a little off,
/// date shifted by clearing lag) must be flagged as a probable duplicate,
/// while a coincidentally-same-priced new transaction must not.
#[test]
fn overlap_detection_flags_near_duplicates_not_new_transactions() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct(
        "test-acct",
        "monzo_csv",
        "assets:banks:monzo:personal",
    )]);
    // Previously HAND-logged rent for the same period (the tool has never
    // seen it) — the classic case: the user typed the pending £1350 on the
    // 1st, the statement settles it on the 3rd at £1347.50.
    std::fs::write(
        &rig.config.journal,
        "2026-09-01 Big Landlord\n    assets:banks:monzo:personal      GBP-1350.00\n    expenses:home:rent                GBP1350.00\n",
    )
    .unwrap();
    // Rules the user would have: landlord → rent.
    std::fs::create_dir_all(&rig.rules_dir).unwrap();
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\n\
         date-format %Y-%m-%d\n\
         currency %currency\n\
         account1 assets:banks:monzo:personal\n\
         comment bank2hledger-id:%id\n\
         account2 expenses:other\n\
         if\nBIG LANDLORD\n  account2 expenses:home:rent\n",
    )
    .unwrap();
    // Export: September's rent (bank spelling, £2.50 off, dated +2 days by
    // clearing lag) plus a coincidentally-same-priced new payee.
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_sep", "03/09/2026", "BIG LANDLORD LTD", "-1347.50"),
            monzo_row("tx_new", "03/09/2026", "LAPTOP WAREHOUSE", "-1350.00"),
        ),
    )
    .unwrap();

    let outcomes = engine::run(&rig.config, &[], true, None).unwrap();
    assert_eq!(outcomes[0].warnings.len(), 1, "{:#?}", outcomes[0].warnings);
    let w = &outcomes[0].warnings[0];
    assert!(!w.matches.is_empty());
    let best = w.matches[0].summary();
    assert!(best.contains("BIG LANDLORD LTD"), "{}", best);
    assert!(best.contains("Big Landlord"), "{}", best);
    // The same-priced new payee is not flagged: different category and no
    // token overlap with anything in the journal.
    assert!(!w.staged.payee.contains("LAPTOP"));
}

/// Hand-entered entries often fold a savings round-up into the purchase as
/// a second posting on the bank account. The export lists the purchase and
/// the round-up as separate rows, and both must be flagged against the
/// single entry.
#[test]
fn overlap_detection_sees_every_bank_posting_of_an_entry() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct(
        "test-acct",
        "revolut_csv",
        "assets:banks:revolut:personal",
    )]);
    std::fs::write(
        &rig.config.journal,
        "2026-08-30 Youtube (sub Ancapsu)\n    \
         assets:banks:revolut:personal          £-0.99\n    \
         expenses:subscriptions                  £0.99\n    \
         assets:banks:revolut:personal          £-0.01\n    \
         assets:savings:revolut                  £0.01\n",
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        "Type,Product,Started Date,Completed Date,Description,Amount,Fee,Currency,State,Balance\n\
         Card Payment,Current,2026-08-30 18:59:49,2026-09-01 1:28:28,YouTube,-0.99,0,GBP,COMPLETED,2015.94\n\
         Transfer,Current,2026-08-30 18:59:50,2026-08-30 18:59:50,To GBP Savings,-0.01,0,GBP,COMPLETED,2015.93\n",
    )
    .unwrap();

    let outcomes = engine::run(&rig.config, &[], true, None).unwrap();
    let flagged: Vec<String> = outcomes[0]
        .warnings
        .iter()
        .map(|row| format!("{} {}", row.staged.payee, row.matches[0].existing.amount))
        .collect();
    assert_eq!(flagged, ["To GBP Savings -0.01", "YouTube -0.99"]);
}

/// Interactive mode: the decider is consulted per flagged row; a "skip"
/// decision excludes the row from the batch (and records it as resolved),
/// while unflagged rows import untouched.
#[test]
fn interactive_decisions_skip_and_record() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct(
        "test-acct",
        "monzo_csv",
        "assets:banks:monzo:personal",
    )]);
    // Two hand-logged entries the export will collide with.
    std::fs::write(
        &rig.config.journal,
        "2026-09-01 Big Landlord\n    assets:banks:monzo:personal      GBP-1350.00\n    expenses:home:rent                GBP1350.00\n2026-09-02 Stream Service\n    assets:banks:monzo:personal      GBP-9.99\n    expenses:subscriptions:entertainment  GBP9.99\n",
    )
    .unwrap();
    std::fs::create_dir_all(&rig.rules_dir).unwrap();
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\n\
         date-format %Y-%m-%d\n\
         currency %currency\n\
         account1 assets:banks:monzo:personal\n\
         comment bank2hledger-id:%id\n\
         account2 expenses:other\n",
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}{}",
            monzo_row("tx_rent", "03/09/2026", "BIG LANDLORD LTD", "-1347.50"),
            monzo_row("tx_stream", "03/09/2026", "STREAM SERVICE LTD", "-9.99"),
            monzo_row("tx_new", "03/09/2026", "LAPTOP WAREHOUSE", "-1350.00"),
        ),
    )
    .unwrap();

    let mut prompted: Vec<String> = Vec::new();
    let mut calls = 0;
    {
        let mut decider = |row: &bank2hledger::overlap::RowMatches| -> anyhow::Result<bool> {
            calls += 1;
            prompted.push(row.staged.payee.clone());
            // Skip the first flagged row as a duplicate, keep the rest.
            Ok(calls > 1)
        };
        let outcomes =
            engine::run_interactive(&rig.config, &[], false, None, &mut decider, &mut leave)
                .unwrap();
        assert_eq!(outcomes[0].skipped_as_duplicates, 1);
    }

    // Two rows were flagged and prompted, in chronological order.
    assert_eq!(calls, 2);
    assert_eq!(prompted[0], "BIG LANDLORD LTD");
    assert_eq!(prompted[1], "STREAM SERVICE LTD");

    // The skipped row is not in the journal; the other two are.
    let text = std::fs::read_to_string(&rig.config.journal).unwrap();
    assert!(!text.contains("bank2hledger-id:tx_rent"), "{text}");
    assert!(text.contains("bank2hledger-id:tx_stream"));
    assert!(text.contains("bank2hledger-id:tx_new"));
    assert_eq!(
        text.lines().filter(|l| l.starts_with("20")).count(),
        4,
        "2 hand-logged + 2 imported"
    );

    // The skipped row is recorded as resolved: re-running offers nothing new.
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 0);
    assert_eq!(outcomes[0].already_seen, 3);
}

/// An "import as-is" decision imports the flagged row like any other.
#[test]
fn interactive_decision_to_keep_imports_the_row() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct(
        "test-acct",
        "monzo_csv",
        "assets:banks:monzo:personal",
    )]);
    std::fs::write(
        &rig.config.journal,
        "2026-09-01 Big Landlord\n    assets:banks:monzo:personal      GBP-1350.00\n    expenses:home:rent                GBP1350.00\n",
    )
    .unwrap();
    std::fs::create_dir_all(&rig.rules_dir).unwrap();
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\n\
         date-format %Y-%m-%d\n\
         currency %currency\n\
         account1 assets:banks:monzo:personal\n\
         comment bank2hledger-id:%id\n\
         account2 expenses:other\n",
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_rent", "03/09/2026", "BIG LANDLORD LTD", "-1347.50"),
        ),
    )
    .unwrap();

    let mut calls = 0;
    {
        let mut decider = |_: &bank2hledger::overlap::RowMatches| -> anyhow::Result<bool> {
            calls += 1;
            Ok(true) // "None — import as it is"
        };
        let outcomes =
            engine::run_interactive(&rig.config, &[], false, None, &mut decider, &mut leave)
                .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(outcomes[0].skipped_as_duplicates, 0);
    }
    let text = std::fs::read_to_string(&rig.config.journal).unwrap();
    assert!(text.contains("bank2hledger-id:tx_rent"));
}

/// Interactive dry-run: decisions shape the preview, nothing is written and
/// the seen-state is untouched.
#[test]
fn interactive_dry_run_decides_without_writing() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct(
        "test-acct",
        "monzo_csv",
        "assets:banks:monzo:personal",
    )]);
    std::fs::write(
        &rig.config.journal,
        "2026-09-01 Big Landlord\n    assets:banks:monzo:personal      GBP-1350.00\n    expenses:home:rent                GBP1350.00\n",
    )
    .unwrap();
    std::fs::create_dir_all(&rig.rules_dir).unwrap();
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\n\
         date-format %Y-%m-%d\n\
         currency %currency\n\
         account1 assets:banks:monzo:personal\n\
         comment bank2hledger-id:%id\n\
         account2 expenses:other\n",
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_rent", "03/09/2026", "BIG LANDLORD LTD", "-1347.50"),
        ),
    )
    .unwrap();

    let mut decider = |_: &bank2hledger::overlap::RowMatches| -> anyhow::Result<bool> {
        Ok(false) // skip as duplicate
    };
    let outcomes =
        engine::run_interactive(&rig.config, &[], true, None, &mut decider, &mut leave).unwrap();
    assert_eq!(outcomes[0].skipped_as_duplicates, 1);
    assert_eq!(
        std::fs::read_to_string(&rig.config.journal)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("20"))
            .count(),
        1
    );
    assert!(
        !rig.staging.join("test-acct.seen").exists(),
        "dry run records nothing"
    );
}

/// Interactive categorization: rows the rules send to the catch-all are
/// offered one at a time. A confirmed rule is appended to the rules file and
/// files every row it matches (no second prompt for the same payee); rows
/// left in the catch-all stay there; rows the rules already categorize are
/// never offered.
#[test]
fn categorizing_appends_a_rule_and_imports_under_the_chosen_account() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    // Earlier history (far from the new rows, so nothing is flagged as a
    // duplicate) supplies the accounts offered for picking.
    std::fs::write(
        &rig.config.journal,
        "2025-01-01 Old\n    assets:bank:test  GBP-1\n    expenses:food\n\n\
         2025-01-02 Older\n    assets:bank:test  GBP-1\n    expenses:other\n",
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}{}{}",
            monzo_row("tx_a", "01/05/2026", "CORNER SHOP 12", "-1.00"),
            monzo_row("tx_b", "02/05/2026", "CORNER SHOP 12", "-2.00"),
            monzo_row("tx_c", "03/05/2026", "Local Gym", "-30.00"),
            monzo_row("tx_d", "04/05/2026", "Tesco", "-5.00"),
        ),
    )
    .unwrap();

    let mut asked: Vec<(String, usize, Vec<String>)> = Vec::new();
    let outcomes = {
        let mut categorize = |req: &engine::CategorizeRequest| -> anyhow::Result<Option<NewRule>> {
            asked.push((
                req.row.payee.clone(),
                req.remaining,
                req.known_accounts.to_vec(),
            ));
            if req.row.payee == "CORNER SHOP 12" {
                let pattern = exact_description_pattern(&req.row.payee);
                Ok(Some(NewRule::new(&pattern, "expenses:groceries:corner")?))
            } else {
                Ok(None)
            }
        };
        engine::run_interactive(
            &rig.config,
            &[],
            false,
            None,
            &mut |_| Ok(true),
            &mut categorize,
        )
        .unwrap()
    };

    assert_eq!(
        asked,
        vec![
            (
                "CORNER SHOP 12".to_string(),
                3,
                vec!["expenses:food".to_string()]
            ),
            (
                "Local Gym".to_string(),
                1,
                vec![
                    "expenses:food".to_string(),
                    "expenses:groceries:corner".to_string()
                ]
            ),
        ]
    );
    assert_eq!(
        outcomes[0].rules_added,
        vec![NewRule::new("^CORNER SHOP 12$", "expenses:groceries:corner").unwrap()]
    );
    // Only the gym row, left in the catch-all, is still uncategorized.
    assert_eq!(outcomes[0].uncategorized, 1);
    let rules = std::fs::read_to_string(rig.rules_dir.join("test-acct.rules")).unwrap();
    assert!(
        rules.ends_with("if %description ^CORNER SHOP 12$\n  account2 expenses:groceries:corner\n"),
        "{rules}"
    );
    assert!(!rig.staging.join("test-acct.working.rules").exists());

    let journal = journal_text(&rig);
    let posted_to = |id: &str| -> String {
        let entry = journal
            .split("\n\n")
            .find(|e| e.contains(&format!("bank2hledger-id:{id}")))
            .unwrap_or_else(|| panic!("{id} not imported:\n{journal}"));
        entry
            .lines()
            .filter(|l| l.starts_with(' ') && !l.contains("assets:bank:test"))
            .map(|l| l.split_whitespace().next().unwrap().to_string())
            .collect()
    };
    assert_eq!(posted_to("tx_a"), "expenses:groceries:corner");
    assert_eq!(posted_to("tx_b"), "expenses:groceries:corner");
    assert_eq!(posted_to("tx_c"), "expenses:other");
    assert_eq!(posted_to("tx_d"), "expenses:groceries");
}

/// A dry run previews the effect of confirmed rules but leaves the rules
/// file, the journal and the seen-state untouched.
#[test]
fn categorizing_on_a_dry_run_previews_without_touching_the_rules_file() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "CORNER SHOP 12", "-1.00")
        ),
    )
    .unwrap();
    engine::run(&rig.config, &[], true, None).unwrap(); // generates the rules file
    let rules_before = std::fs::read_to_string(rig.rules_dir.join("test-acct.rules")).unwrap();

    let outcomes =
        engine::run_interactive(&rig.config, &[], true, None, &mut |_| Ok(true), &mut |_| {
            Ok(Some(NewRule::new("corner", "expenses:groceries")?))
        })
        .unwrap();
    assert_eq!(outcomes[0].rules_added.len(), 1);
    let preview = outcomes[0].preview.as_deref().unwrap();
    assert!(preview.contains("expenses:groceries"), "{preview}");
    assert!(!preview.contains("expenses:other"), "{preview}");

    assert_eq!(
        std::fs::read_to_string(rig.rules_dir.join("test-acct.rules")).unwrap(),
        rules_before
    );
    assert_eq!(journal_text(&rig), "");
    assert!(!rig.staging.join("test-acct.seen").exists());
    assert!(!rig.staging.join("test-acct.working.rules").exists());
}

/// A pattern hledger rejects, or one that doesn't match the row it was
/// written for, is refused: the same row is offered again with the reason,
/// and only the accepted rule reaches the rules file.
#[test]
fn categorizing_refuses_broken_or_non_matching_patterns() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}",
            monzo_row("tx_a", "01/05/2026", "CORNER SHOP 12", "-1.00")
        ),
    )
    .unwrap();

    let mut errors: Vec<Option<String>> = Vec::new();
    {
        let mut categorize = |req: &engine::CategorizeRequest| -> anyhow::Result<Option<NewRule>> {
            errors.push(req.error.clone());
            let pattern = ["(((", "no such shop", "corner"][errors.len() - 1];
            Ok(Some(NewRule::new(pattern, "expenses:groceries")?))
        };
        engine::run_interactive(
            &rig.config,
            &[],
            false,
            None,
            &mut |_| Ok(true),
            &mut categorize,
        )
        .unwrap();
    }

    assert_eq!(errors.len(), 3);
    assert!(errors[0].is_none());
    assert!(
        errors[1].as_deref().unwrap().contains("hledger rejected"),
        "{errors:?}"
    );
    assert!(
        errors[2].as_deref().unwrap().contains("doesn't match"),
        "{errors:?}"
    );
    let rules = std::fs::read_to_string(rig.rules_dir.join("test-acct.rules")).unwrap();
    assert_eq!(rules.matches("import -i").count(), 1, "{rules}");
    assert!(rules.ends_with("if %description corner\n  account2 expenses:groceries\n"));
    assert!(journal_text(&rig).contains("expenses:groceries"));
}

/// Aborting while categorizing (Ctrl-C) leaves everything as it was.
#[test]
fn aborting_while_categorizing_writes_nothing() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct("test-acct", "monzo_csv", "assets:bank:test")]);
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_a", "01/05/2026", "CORNER SHOP 12", "-1.00"),
            monzo_row("tx_b", "02/05/2026", "Local Gym", "-30.00"),
        ),
    )
    .unwrap();
    engine::run(&rig.config, &[], true, None).unwrap(); // generates the rules file
    let rules_before = std::fs::read_to_string(rig.rules_dir.join("test-acct.rules")).unwrap();

    let mut calls = 0;
    let result = engine::run_interactive(
        &rig.config,
        &[],
        false,
        None,
        &mut |_| Ok(true),
        &mut |_| {
            calls += 1;
            if calls == 1 {
                Ok(Some(NewRule::new("corner", "expenses:groceries")?))
            } else {
                anyhow::bail!("interrupted")
            }
        },
    );
    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(rig.rules_dir.join("test-acct.rules")).unwrap(),
        rules_before
    );
    assert_eq!(journal_text(&rig), "");
    assert!(!rig.staging.join("test-acct.seen").exists());
}

/// GUI flow: duplicate decisions are collected up front from the preview
/// (staged keys to skip) and applied via run_with_decisions. Skipped rows
/// are excluded from the batch and recorded as resolved.
#[test]
fn run_with_decisions_skips_flagged_keys() {
    if !skip_or_panic() {
        return;
    }
    let rig = rig(vec![acct(
        "test-acct",
        "monzo_csv",
        "assets:banks:monzo:personal",
    )]);
    std::fs::write(
        &rig.config.journal,
        "2026-09-01 Big Landlord\n    assets:banks:monzo:personal      GBP-1350.00\n    expenses:home:rent                GBP1350.00\n",
    )
    .unwrap();
    std::fs::create_dir_all(&rig.rules_dir).unwrap();
    std::fs::write(
        rig.rules_dir.join("test-acct.rules"),
        "fields date, description, amount, currency, id\n\
         date-format %Y-%m-%d\n\
         currency %currency\n\
         account1 assets:banks:monzo:personal\n\
         comment bank2hledger-id:%id\n\
         account2 expenses:other\n",
    )
    .unwrap();
    std::fs::write(
        rig.in_dir.join("test-acct.csv"),
        format!(
            "{MONZO_HEADER}{}{}",
            monzo_row("tx_rent", "03/09/2026", "BIG LANDLORD LTD", "-1347.50"),
            monzo_row("tx_new", "03/09/2026", "LAPTOP WAREHOUSE", "-1350.00"),
        ),
    )
    .unwrap();

    // The GUI's flow: preview first to identify duplicates, then import with
    // the skip set built from the user's choices.
    let preview = engine::preview_account(&rig.config, "test-acct", None).unwrap();
    assert_eq!(preview.new.len(), 2);
    let duplicates = engine::preview_duplicates(&rig.config, "test-acct", None).unwrap();
    assert_eq!(duplicates.len(), 1, "{:#?}", duplicates);
    assert_eq!(duplicates[0].staged_key, "id:tx_rent");
    assert!(duplicates[0]
        .matches
        .iter()
        .any(|w| w.existing.payee == "Big Landlord"));

    let skip_keys: std::collections::HashSet<String> = duplicates
        .iter()
        .map(|row| row.staged_key.clone())
        .collect();
    let outcomes = engine::run_with_decisions(&rig.config, &[], false, None, &skip_keys).unwrap();
    assert_eq!(outcomes[0].skipped_as_duplicates, 1);
    assert_eq!(outcomes[0].new_count, 2, "rows offered before skips");

    let text = std::fs::read_to_string(&rig.config.journal).unwrap();
    assert!(!text.contains("bank2hledger-id:tx_rent"), "{text}");
    assert!(text.contains("bank2hledger-id:tx_new"));
    assert_eq!(text.lines().filter(|l| l.starts_with("20")).count(), 2);

    // Resolved rows are never re-offered.
    let outcomes = engine::run(&rig.config, &[], false, None).unwrap();
    assert_eq!(outcomes[0].new_count, 0);
    assert_eq!(outcomes[0].already_seen, 2);
}
