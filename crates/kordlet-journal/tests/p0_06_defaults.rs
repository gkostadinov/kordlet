//! P0-06 with P0-07: the journal opens a real directory with its default options, which use the `statfs` check of
//! `kordlet-proc` instead of the mock the other tests inject.

mod p0_06_support;

use kordlet_journal::{Journal, OpenOpts};
use p0_06_support::*;

#[test]
fn a_journal_opens_with_the_default_pragmas_and_the_real_filesystem_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = OpenOpts::new(ManualClock::at(T0));
    opts.reserve_bytes = 64 * 1024;
    let j = Journal::open(dir.path(), opts).expect("open with the default pragmas");
    let committed = commit(&j, vec![toy("toy:1", serde_json::json!({"n": 1}))]);
    assert_eq!(committed.len(), 1);
    j.close();
}
