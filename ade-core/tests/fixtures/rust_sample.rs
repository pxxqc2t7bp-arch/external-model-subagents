//! Rust fixture for Repo Map symbol extraction.
// pub fn fake_in_line_comment() {}

use std::fmt;

mod ledger;

/* outer block comment
   /* nested block comment: pub struct FakeInNestedBlock; */
   pub fn fake_in_nested_block_comment() {}
*/

pub trait LedgerEntry {
    fn entry_id(&self) -> u64;
}

pub enum EntryState {
    Pending,
    Settled,
}

pub struct Ledger {
    balance: i64,
}

pub fn settle_entries(ledger: &mut Ledger, entries: &[u64]) -> usize {
    let hint = "pub fn fake_in_string() {}";
    let raw = r#"pub fn fake_in_raw_string() {}"#;
    let _ = (hint, raw, &ledger.balance, EntryState::Pending);
    entries.len()
}

impl fmt::Debug for Ledger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ledger({})", self.balance)
    }
}
