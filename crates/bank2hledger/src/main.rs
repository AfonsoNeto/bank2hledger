use bank2hledger::{cli, config, engine, init, status};

#[cfg(feature = "fetch")]
use bank2hledger::fetchers;

use anyhow::{bail, Context, Result};
use clap::Parser as _;
use cli::{Cli, Command};

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init { force } => init(cli.config.as_deref(), force),
        Command::Import {
            dry_run,
            account,
            since,
            #[cfg(feature = "interactive")]
            interactive,
        } => {
            let config = load_config(cli.config.as_deref())?;
            status::require_journal(&config.journal)?;
            #[cfg(feature = "interactive")]
            let outcomes = {
                if interactive {
                    use std::io::IsTerminal;
                    if !std::io::stdin().is_terminal() {
                        bail!("--interactive needs a real terminal for arrow-key selection");
                    }
                    engine::run_interactive(
                        &config,
                        &account,
                        dry_run,
                        since,
                        &mut |row| choose_duplicate(row),
                        &mut |request| choose_category(request),
                    )?
                } else {
                    engine::run(&config, &account, dry_run, since)?
                }
            };
            #[cfg(not(feature = "interactive"))]
            let outcomes = engine::run(&config, &account, dry_run, since)?;
            let mut total_new = 0;
            for o in &outcomes {
                match (o.new_count, &o.preview) {
                    (0, _) => println!("{}: nothing new", o.account),
                    (_, Some(preview)) => {
                        total_new += o.new_count;
                        println!(
                            "{}: {} new transaction(s) ({} already imported){}",
                            o.account,
                            o.new_count,
                            o.already_seen,
                            if o.skipped_as_duplicates > 0 {
                                format!(", {} skipped as duplicates", o.skipped_as_duplicates)
                            } else {
                                String::new()
                            }
                        );
                        if dry_run {
                            println!("--- would be added ---\n{}", preview.trim_end());
                        }
                    }
                    (_, None) => {
                        total_new += o.new_count;
                        println!("{}: {} new transaction(s)", o.account, o.new_count);
                    }
                }
                if !o.rules_added.is_empty() {
                    let account = config.account(&o.account)?;
                    let path = bank2hledger::rules::rules_path(&config.rules_dir, account);
                    println!(
                        "  {} rule(s) {} {}:",
                        o.rules_added.len(),
                        if dry_run {
                            "would be added to"
                        } else {
                            "added to"
                        },
                        path.display()
                    );
                    for rule in &o.rules_added {
                        println!("    if %description {}  →  {}", rule.pattern, rule.account);
                    }
                }
                if o.uncategorized > 0 {
                    #[cfg(feature = "interactive")]
                    let hint = if interactive {
                        ""
                    } else {
                        " (re-run with --interactive to pick their accounts)"
                    };
                    #[cfg(not(feature = "interactive"))]
                    let hint = "";
                    println!(
                        "  {} transaction(s) {} {}{}",
                        o.uncategorized,
                        if dry_run {
                            "would land in"
                        } else {
                            "landed in"
                        },
                        bank2hledger::rules::CATCH_ALL_ACCOUNT,
                        hint
                    );
                }
                #[cfg(feature = "interactive")]
                if o.skipped_as_duplicates == 0 && !o.warnings.is_empty() {
                    println!(
                        "  ⚠ {} possible duplicate(s) against existing journal entries \
                         (advisory — re-run with --interactive to decide):",
                        o.warnings.len()
                    );
                    for row in &o.warnings {
                        if let Some(best) = row.matches.first() {
                            println!("    {}", best.summary());
                        }
                    }
                }
            }
            if dry_run && total_new > 0 {
                println!("\n(dry run — nothing written; run without --dry-run to import)");
            } else if !dry_run && total_new > 0 {
                println!(
                    "\nImported {} transaction(s). Now run `bank2hledger status` and \
                     compare the balances against your bank apps, then git commit to approve.",
                    total_new
                );
            }
            Ok(())
        }
        Command::Status { account } => {
            let config = load_config(cli.config.as_deref())?;
            status::run(&config, &account)
        }
        #[cfg(feature = "fetch")]
        Command::Auth { fetcher } => {
            let config = load_config(cli.config.as_deref())?;
            match fetcher {
                cli::AuthFetcher::Monzo => {
                    let c = find_fetcher(&config, "monzo")?;
                    fetchers::monzo::auth(&config, c)
                }
                cli::AuthFetcher::Wise => {
                    let c = find_fetcher(&config, "wise")?;
                    fetchers::wise::auth(&config, c)
                }
            }
        }
        #[cfg(feature = "fetch")]
        Command::Fetch { account, since } => {
            let config = load_config(cli.config.as_deref())?;
            fetchers::run(&config, account.as_deref(), since)?;
            println!("\nFetched. Now run `bank2hledger import --dry-run` to review.");
            Ok(())
        }
    }
}

/// Interactive duplicate chooser (arrow keys): pick an existing entry to
/// declare the staged row a duplicate of it, or "None" to import as-is.
#[cfg(feature = "interactive")]
fn choose_duplicate(row: &bank2hledger::overlap::RowMatches) -> anyhow::Result<bool> {
    use dialoguer::theme::ColorfulTheme;
    use dialoguer::Select;

    println!("\nPossible duplicate detected:");
    println!(
        "  new: {} {} {}{}",
        row.staged.date,
        row.staged.payee,
        row.staged.amount.normalize(),
        row.staged.currency
    );
    let mut items: Vec<String> = row.matches.iter().map(|w| w.candidate_line()).collect();
    items.push("None — import the new transaction as it is".to_string());
    let none_index = items.len() - 1;

    let selection = Select::with_theme(&ColorfulTheme::default())
        .with_prompt("Already in your journal? Pick the match, or 'None' to import anyway")
        .items(&items)
        .default(none_index)
        .interact_opt()
        .context("interactive selection failed")?;

    // Esc counts as "None"; Ctrl-C aborts the import before anything is written.
    Ok(!matches!(selection, Some(i) if i < none_index))
}

/// Interactive categorization (type to filter): pick the account for a row
/// the rules left in the catch-all, then confirm or edit the rule's pattern,
/// prefilled to match this description exactly. Esc or "Leave" keeps the
/// row (and the rest of this payee's rows) in the catch-all.
#[cfg(feature = "interactive")]
fn choose_category(
    request: &engine::CategorizeRequest,
) -> anyhow::Result<Option<bank2hledger::rules::NewRule>> {
    use bank2hledger::rules::{exact_description_pattern, NewRule, CATCH_ALL_ACCOUNT};
    use dialoguer::theme::ColorfulTheme;
    use dialoguer::{FuzzySelect, Input};

    let row = request.row;
    println!(
        "\nUncategorized ({} left): {} {} {}{}  →  {}",
        request.remaining,
        row.date,
        row.payee,
        row.amount.normalize(),
        row.currency,
        CATCH_ALL_ACCOUNT
    );
    if let Some(error) = &request.error {
        println!("  ✗ {error}");
    }

    let theme = ColorfulTheme::default();
    let mut items = vec![
        format!("Leave in {CATCH_ALL_ACCOUNT}"),
        "New account…".to_string(),
    ];
    items.extend(request.known_accounts.iter().cloned());
    let selection = FuzzySelect::with_theme(&theme)
        .with_prompt("Account (type to filter)")
        .items(&items)
        .default(0)
        .interact_opt()
        .context("interactive selection failed")?;
    let account = match selection {
        None | Some(0) => return Ok(None),
        Some(1) => Input::<String>::with_theme(&theme)
            .with_prompt("New account")
            .validate_with(|a: &String| NewRule::new("x", a).map(|_| ()).map_err(|e| e.to_string()))
            .interact_text()
            .context("interactive input failed")?,
        Some(i) => items[i].clone(),
    };

    let pattern = Input::<String>::with_theme(&theme)
        .with_prompt("Rule: description matches (regex, edit or Enter)")
        .with_initial_text(exact_description_pattern(&row.payee))
        .validate_with(|p: &String| {
            NewRule::new(p, &account)
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .interact_text()
        .context("interactive input failed")?;
    Ok(Some(NewRule::new(&pattern, &account)?))
}

#[cfg(feature = "fetch")]
fn find_fetcher<'a, T>(config: &'a config::Config, kind: &str) -> Result<&'a T>
where
    config::FetcherConfig: FetcherKind<'a, T>,
{
    config
        .fetchers
        .iter()
        .find_map(|f| f.as_kind())
        .context(format!(
            "no '{}' [[fetchers]] entry in the config — add one (see `bank2hledger init` template)",
            kind
        ))
}

#[cfg(feature = "fetch")]
trait FetcherKind<'a, T> {
    fn as_kind(&'a self) -> Option<&'a T>;
}

#[cfg(feature = "fetch")]
impl<'a> FetcherKind<'a, config::MonzoFetcherConfig> for config::FetcherConfig {
    fn as_kind(&'a self) -> Option<&'a config::MonzoFetcherConfig> {
        match self {
            config::FetcherConfig::Monzo(c) => Some(c),
            _ => None,
        }
    }
}

#[cfg(feature = "fetch")]
impl<'a> FetcherKind<'a, config::WiseFetcherConfig> for config::FetcherConfig {
    fn as_kind(&'a self) -> Option<&'a config::WiseFetcherConfig> {
        match self {
            config::FetcherConfig::Wise(c) => Some(c),
            _ => None,
        }
    }
}

fn load_config(explicit: Option<&std::path::Path>) -> Result<config::Config> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => {
            let local = std::path::PathBuf::from("bank2hledger.toml");
            if local.exists() {
                local
            } else if let Ok(env) = std::env::var("BANK2HLEDGER_CONFIG") {
                std::path::PathBuf::from(env)
            } else {
                dirs::config_dir()
                    .map(|d| d.join("bank2hledger").join("config.toml"))
                    .context("no config found — run `bank2hledger init` (or pass --config)")?
            }
        }
    };
    config::Config::load(&path)
}

fn init(explicit: Option<&std::path::Path>, force: bool) -> Result<()> {
    let report = init::run(explicit, force)?;
    println!("wrote {}", report.config_path.display());
    let base = report
        .config_path
        .parent()
        .unwrap_or(std::path::Path::new("."));
    for dir in &report.dirs {
        let rel = dir.strip_prefix(base).unwrap_or(dir);
        println!("created {}", rel.display());
    }
    for p in &report.rules_files {
        println!("wrote rules file {}", p.display());
    }
    println!("\n{}", report.next_step);
    Ok(())
}
