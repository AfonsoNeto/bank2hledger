use std::fmt;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// A bank transaction normalized from any source (file profile or API fetcher).
///
/// `account` is the *user's* hledger account name for the bank side of the
/// posting — it comes from their config, never from the tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transaction {
    pub date: NaiveDate,
    pub payee: String,
    /// Signed amount in `currency` (positive = money in, negative = money out),
    /// as seen from the bank account.
    pub amount: Decimal,
    pub currency: String,
    pub account: String,
    /// Bank's unique transaction id, if the source provides one. Used for
    /// exact duplicate detection across re-dropped files and re-fetches.
    pub external_id: Option<String>,
    pub notes: Option<String>,
    /// 1-based position of this row among the rows of its source file that
    /// share its date, payee, amount and currency. Without a bank id, this
    /// is what tells two genuine identical same-day rows apart (two £1.00
    /// savings round-ups), while the same row in an overlapping export
    /// still gets the same key. Set by [`crate::profiles::parse_file`].
    #[serde(default = "first_occurrence")]
    pub occurrence: u32,
}

fn first_occurrence() -> u32 {
    1
}

impl Transaction {
    /// Stable key used by the import engine's seen-ids state file. Repeats
    /// of an id-less row get a `#<occurrence>` suffix; the first keeps the
    /// bare key, so seen-files written before the suffix existed still
    /// match it.
    pub fn dedup_key(&self) -> String {
        match &self.external_id {
            Some(id) => format!("id:{}", id),
            None => {
                let key = format!(
                    "synthetic:{}:{}:{}:{}",
                    self.date.format("%Y-%m-%d"),
                    self.payee,
                    self.amount.normalize(),
                    self.currency
                );
                if self.occurrence > 1 {
                    format!("{key}#{}", self.occurrence)
                } else {
                    key
                }
            }
        }
    }
}

impl fmt::Display for Transaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {:?} {}{} [{}]",
            self.date.format("%Y-%m-%d"),
            self.payee,
            self.amount.normalize(),
            self.currency,
            self.account
        )
    }
}

/// Columns of the normalized staging CSV the engine hands to `hledger import`.
/// The generated rules files reference these by position, so the order here
/// is load-bearing.
pub const STAGING_COLUMNS: [&str; 5] = ["date", "description", "amount", "currency", "id"];

#[cfg(test)]
mod tests {
    use super::*;

    fn tx(id: Option<&str>, payee: &str, amount: &str, currency: &str) -> Transaction {
        Transaction {
            date: chrono::NaiveDate::from_ymd_opt(2026, 5, 1).unwrap(),
            payee: payee.to_string(),
            amount: rust_decimal::Decimal::from_str_exact(amount).unwrap(),
            currency: currency.to_string(),
            account: "assets:bank:test".to_string(),
            external_id: id.map(String::from),
            notes: None,
            occurrence: 1,
        }
    }

    #[test]
    fn dedup_key_prefers_bank_id() {
        let t = tx(Some("tx_123"), "Coffee", "-3.80", "GBP");
        assert_eq!(t.dedup_key(), "id:tx_123");
    }

    #[test]
    fn dedup_key_synthetic_is_stable_and_discriminating() {
        let a = tx(None, "Coffee", "-3.80", "GBP");
        let b = tx(None, "Coffee", "-3.80", "GBP");
        let c = tx(None, "Coffee", "-3.80", "EUR");
        let d = tx(None, "Coffee", "-4.00", "GBP");
        let e = tx(None, "Other shop", "-3.80", "GBP");
        assert_eq!(a.dedup_key(), b.dedup_key());
        // Two identical coffees on the same day must NOT collapse into one.
        let mut a2 = tx(None, "Coffee", "-3.80", "GBP");
        a2.occurrence = 2;
        assert_ne!(a.dedup_key(), a2.dedup_key());
        assert_ne!(a.dedup_key(), c.dedup_key());
        assert_ne!(a.dedup_key(), d.dedup_key());
        assert_ne!(a.dedup_key(), e.dedup_key());
    }

    #[test]
    fn dedup_key_first_occurrence_keeps_the_legacy_key() {
        let t = tx(None, "Coffee", "-3.80", "GBP");
        assert_eq!(t.dedup_key(), "synthetic:2026-05-01:Coffee:-3.8:GBP");
        let mut repeat = t.clone();
        repeat.occurrence = 2;
        assert_eq!(repeat.dedup_key(), "synthetic:2026-05-01:Coffee:-3.8:GBP#2");
        // Bank ids are unique on their own.
        let mut with_id = tx(Some("tx_1"), "Coffee", "-3.80", "GBP");
        with_id.occurrence = 2;
        assert_eq!(with_id.dedup_key(), "id:tx_1");
    }

    #[test]
    fn dedup_key_normalizes_trailing_zeros() {
        let a = tx(None, "Coffee", "-3.80", "GBP");
        let b = tx(None, "Coffee", "-3.8", "GBP");
        assert_eq!(a.amount.normalize(), b.amount.normalize());
        assert_eq!(a.dedup_key(), b.dedup_key());
    }

    #[test]
    fn display_is_human_readable() {
        let t = tx(Some("tx_1"), "Coffee", "-3.8", "GBP");
        let s = t.to_string();
        assert!(s.contains("2026-05-01"), "{s}");
        assert!(s.contains("\"Coffee\""), "{s}");
        assert!(s.contains("-3.8GBP"), "{s}");
        assert!(s.contains("assets:bank:test"), "{s}");
    }
}
