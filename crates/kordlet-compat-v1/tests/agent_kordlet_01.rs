//! AGENT-KORDLET-01: a project's `agent_kordlet_access` survives a handback to v1 and the flip back to the journal.

mod p1_13_support;

use kordlet_compat_v1::handback::{self, HandbackOpts};
use kordlet_compat_v1::manifest;
use kordlet_compat_v1::mirror::{MIRROR_DB, MirrorOpts};
use kordlet_domain::entities::run::V1Entity;
use kordlet_domain::entities::settings::Setting;
use kordlet_journal::db::{self, Mode};
use kordlet_types::TsUs;
use serde_json::{Value, json};

use p1_13_support::*;

fn handback_opts() -> HandbackOpts {
    HandbackOpts {
        mirror: MirrorOpts {
            pragmas: pragmas(),
            vault: None,
        },
        now: TsUs(T0 + 1_000_000),
        ..HandbackOpts::default()
    }
}

#[test]
fn a_projects_agent_kordlet_access_survives_a_handback_and_the_flip_back() {
    let v1 = V1Data::build(&[]);
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    manifest::import(&v1.db(), &j, &import_opts()).unwrap();
    let projects = json!({"demo": {"managed": true, "name": "Demo", "github_repo": "acme/demo",
        "allowed_harnesses": ["codex"], "authorization": "Local test fixture only",
        "agent_kordlet_access": "read_message"}});
    // As the project update writes it: the `settings` entity v1's `settings` table maps to.
    let doc = Setting::new("managed_projects", projects.clone()).to_doc("managed_projects", 1);
    j.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();

    // v1 reads the project, the access with it, from its settings table.
    let report = handback::handback(&j, &handback_opts()).unwrap();
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let text: String = conn
        .query_row("SELECT data FROM settings WHERE key = 'managed_projects'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let held: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(held["demo"]["agent_kordlet_access"], "read_message", "{held}");
    drop(conn);

    // Installed for v1 and imported again, the project keeps it.
    let target = tempfile::tempdir().unwrap();
    let data = target.path().join("data");
    handback::install(&report.mirror.path, &data, "test").unwrap();
    let back_dir = tempfile::tempdir().unwrap();
    let back = journal(back_dir.path());
    manifest::import(&data.join(MIRROR_DB), &back, &import_opts()).unwrap();
    let again = back
        .readers()
        .entity(kordlet_domain::entities::settings::KIND, "managed_projects")
        .unwrap()
        .expect("the setting is imported again")
        .doc["data"]
        .clone();
    assert_eq!(
        kordlet_domain::projects::agent_kordlet_access(&again["demo"]),
        "read_message"
    );
    assert_eq!(again, projects);
}
