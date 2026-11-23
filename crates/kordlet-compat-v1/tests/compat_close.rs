//! What the v1 compatibility code does once the owner closed the compat window (`kordlet admin compat close`): the
//! mirror is no longer wanted and the handback is refused before it reads or writes anything. Until the owner's
//! explicit `false`, both behave as before.

use std::sync::Arc;

use kordlet_compat_v1::handback::{self, HandbackError, HandbackOpts};
use kordlet_compat_v1::{manifest, mirror};
use kordlet_journal::settings::COMPAT_WINDOW_OPEN;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_types::TsUs;
use serde_json::{Value, json};

fn journal(dir: &std::path::Path) -> Journal {
    let mut o = OpenOpts::new(Arc::new(kordlet_proc::clock::SystemClock));
    o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
    o.reserve_bytes = 4096;
    Journal::open(dir, o).unwrap()
}

fn set(j: &Journal, key: &'static str, value: Value) {
    j.writer().submit(move |tx| tx.put_setting(key, &value)).wait().unwrap();
}

#[test]
fn after_the_closing_the_mirror_is_not_wanted_and_the_handback_is_refused_first() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    assert!(!mirror::wanted(&j), "no v1 import: no mirror");
    set(&j, manifest::TABLES_KEY, json!({}));
    assert!(mirror::wanted(&j), "an imported journal keeps its mirror");
    set(&j, COMPAT_WINDOW_OPEN, json!(true));
    assert!(mirror::wanted(&j), "an open window keeps it");

    set(&j, COMPAT_WINDOW_OPEN, json!(false));
    assert!(!mirror::wanted(&j), "the owner closed the window");
    let opts = HandbackOpts {
        now: TsUs(1_000_000),
        ..HandbackOpts::default()
    };
    let head = j.readers().head().unwrap();
    let refused = handback::handback(&j, &opts);
    assert!(matches!(refused, Err(HandbackError::WindowClosed)), "{refused:?}");
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("no handback after the closing"),
        "a plain reason"
    );
    assert_eq!(j.readers().head().unwrap(), head, "nothing was written");
    assert!(
        !mirror::mirror_dir(dir.path()).join(mirror::MIRROR_DB).exists(),
        "and no mirror was built"
    );
}
