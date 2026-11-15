//! Continuity (P6-03): preferences from the owner's words, and the checkpoint of a long campaign.
//!
//! An owner sentence that sets a rule ("always ...", "never ...", "from now on ...", "prefer ...") becomes an
//! unconfirmed preference carrying the verbatim quote, shown once for a one-tap confirm; it is not a fact until the
//! owner confirms it ([`confirm`], owner only), and then it is an owner-stated fact whose evidence is the preference
//! itself (`preference:<id>`, the hash of the quote). The preference keeps the locator and hash of the message it
//! came from. An unconfirmed preference nobody confirmed expires ([`expire_unconfirmed`], run by decay).
//! [`checkpoint`] folds a campaign's receipts into pointers and open items, so a later session starts from where the
//! campaign is, not from its transcript.

use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use crate::acl::{Principal, Scope};
use crate::evidence::EvidenceLink;
use crate::facts::{FactCandidate, Memory, Rejected, Trust};

/// A preference the owner may confirm.
#[derive(Debug, Clone, PartialEq)]
pub struct Preference {
    /// The owner's words, verbatim.
    pub quote: String,
    pub confirmed: bool,
}

/// The rule-setting sentences of an owner message, as unconfirmed preferences.
pub fn preferences(owner_text: &str) -> Vec<Preference> {
    let markers = ["always ", "never ", "from now on", "prefer ", "do not ", "don't "];
    owner_text
        .split(['.', '!', '\n'])
        .map(str::trim)
        .filter(|s| {
            let l = s.to_lowercase();
            s.len() >= 8 && markers.iter().any(|m| l.starts_with(m) || l.contains(&format!(" {m}")))
        })
        .map(|s| Preference {
            quote: s.to_string(),
            confirmed: false,
        })
        .collect()
}

/// The table of preferences, created on first use.
pub const DDL: &str = "
CREATE TABLE IF NOT EXISTS preferences(
  id TEXT PRIMARY KEY, scope TEXT NOT NULL, quote TEXT NOT NULL, source TEXT NOT NULL, source_sha256 TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'unconfirmed', fact_id TEXT, at_us INTEGER NOT NULL, decided_us INTEGER);
CREATE INDEX IF NOT EXISTS preferences_status ON preferences(status, at_us);
";

/// How long an unconfirmed preference waits for the owner before it expires: 30 days.
pub const UNCONFIRMED_TTL_US: i64 = 30 * 24 * 3600 * 1_000_000;

/// The subject of a confirmed preference's fact.
pub const SUBJECT: &str = "owner preference";

/// The locator prefix of a preference as evidence.
pub const LOCATOR: &str = "preference:";

fn store(e: rusqlite::Error) -> Rejected {
    Rejected::Store(e.to_string())
}

/// Creates the preferences table if it is not there.
pub fn ensure(mem: &Memory) -> Result<(), Rejected> {
    mem.conn().execute_batch(DDL).map_err(store)
}

/// A stored preference.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredPreference {
    pub id: String,
    pub scope: Scope,
    pub quote: String,
    /// The locator of the owner message it came from.
    pub source: String,
    /// `unconfirmed`, `confirmed` or `expired`.
    pub status: String,
    pub fact_id: Option<String>,
    pub at_us: i64,
}

fn id_of(scope: &Scope, quote: &str) -> String {
    let digest = kordlet_types::hash::sha256_hex(format!("{}\n{quote}", scope.key()).as_bytes());
    format!("PR-{}", &digest[..12])
}

/// Records the rule-setting sentences of an owner message (`source` is its locator, `bytes` its text) as
/// unconfirmed preferences of `scope`; answers the ids recorded now. A sentence already recorded is not again.
pub fn record(mem: &Memory, scope: &Scope, source: &str, bytes: &[u8], now_us: i64) -> Result<Vec<String>, Rejected> {
    ensure(mem)?;
    let text = String::from_utf8_lossy(bytes);
    let sha = kordlet_types::hash::sha256_hex(bytes);
    let mut ids = Vec::new();
    for p in preferences(&text) {
        let id = id_of(scope, &p.quote);
        let n = mem
            .conn()
            .execute(
                // A preference that expired unconfirmed is offered again when the owner says it again; a pending
                // or confirmed one is left as it is.
                "INSERT INTO preferences(id, scope, quote, source, source_sha256, at_us) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET source = excluded.source, source_sha256 = excluded.source_sha256,
                   at_us = excluded.at_us, status = 'unconfirmed', decided_us = NULL
                 WHERE preferences.status = 'expired'",
                params![id, scope.key(), p.quote, source, sha, now_us],
            )
            .map_err(store)?;
        if n > 0 {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// A stored row, before its scope is parsed.
type Row = (String, String, String, String, String, Option<String>, i64);

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}

const COLUMNS: &str = "id, scope, quote, source, status, fact_id, at_us";

fn typed((id, scope, quote, source, status, fact_id, at_us): Row) -> Option<StoredPreference> {
    Some(StoredPreference {
        id,
        scope: Scope::parse(&scope)?,
        quote,
        source,
        status,
        fact_id,
        at_us,
    })
}

/// Preference `id`.
pub fn get(mem: &Memory, id: &str) -> Option<StoredPreference> {
    ensure(mem).ok()?;
    mem.conn()
        .query_row(&format!("SELECT {COLUMNS} FROM preferences WHERE id = ?1"), [id], row)
        .optional()
        .ok()
        .flatten()
        .and_then(typed)
}

/// The unconfirmed preferences, newest first, at most `limit`.
pub fn pending(mem: &Memory, limit: usize) -> Vec<StoredPreference> {
    if ensure(mem).is_err() {
        return Vec::new();
    }
    let sql = format!(
        "SELECT {COLUMNS} FROM preferences WHERE status = 'unconfirmed' ORDER BY at_us DESC, id LIMIT {}",
        limit.min(1000)
    );
    let Ok(mut stmt) = mem.conn().prepare(&sql) else {
        return Vec::new();
    };
    stmt.query_map([], row)
        .map(|rows| rows.flatten().filter_map(typed).collect())
        .unwrap_or_default()
}

/// The bytes a `preference:<id>` locator points at: the preference's quote.
pub fn resolve(mem: &Memory, locator: &str) -> Option<Vec<u8>> {
    let id = locator.strip_prefix(LOCATOR)?;
    get(mem, id).map(|p| p.quote.into_bytes())
}

/// Confirms preference `id` (the owner only): it becomes an owner-stated fact with the verbatim quote. Confirming
/// again answers the same fact; an expired preference is not confirmed.
pub fn confirm(mem: &Memory, principal: &Principal, id: &str, now_us: i64) -> Result<String, Rejected> {
    if *principal != Principal::Owner {
        return Err(Rejected::NotOwner);
    }
    let p = get(mem, id).ok_or(Rejected::Unknown)?;
    match (p.status.as_str(), &p.fact_id) {
        ("confirmed", Some(fact)) => return Ok(fact.clone()),
        ("unconfirmed", _) => {}
        _ => return Err(Rejected::NotCurrent),
    }
    let locator = format!("{LOCATOR}{id}");
    let evidence = EvidenceLink {
        locator: locator.clone(),
        sha256: kordlet_types::hash::sha256_hex(p.quote.as_bytes()),
    };
    let fact = mem.assert(
        &FactCandidate {
            scope: p.scope.clone(),
            subject: SUBJECT.into(),
            statement: p.quote.clone(),
            trust: Trust::OwnerStated,
            sensitivity: "normal".into(),
            world_from: None,
        },
        &[evidence],
        &|l| resolve(mem, l),
        now_us,
    )?;
    mem.conn()
        .execute(
            "UPDATE preferences SET status = 'confirmed', fact_id = ?2, decided_us = ?3 WHERE id = ?1",
            params![id, fact, now_us],
        )
        .map_err(store)?;
    Ok(fact)
}

/// Expires the unconfirmed preferences older than [`UNCONFIRMED_TTL_US`] at `now_us`; answers how many.
pub fn expire_unconfirmed(mem: &Memory, now_us: i64) -> Result<usize, Rejected> {
    ensure(mem)?;
    mem.conn()
        .execute(
            "UPDATE preferences SET status = 'expired', decided_us = ?1
             WHERE status = 'unconfirmed' AND at_us + ?2 < ?1",
            params![now_us, UNCONFIRMED_TTL_US],
        )
        .map_err(store)
}

/// Where a campaign is.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Checkpoint {
    /// Pointers to what was done: `kind:id` of each receipt.
    pub pointers: Vec<String>,
    /// What is still open.
    pub open_items: Vec<String>,
}

/// Folds receipts (`{"kind", "id", "status"}`) into a checkpoint: done receipts become pointers, open ones open items.
pub fn checkpoint(receipts: &[Value]) -> Checkpoint {
    let mut c = Checkpoint::default();
    for r in receipts {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
        let key = format!("{}:{}", s("kind"), s("id"));
        if matches!(s("status"), "done" | "landed" | "confirmed") {
            c.pointers.push(key);
        } else {
            c.open_items.push(key);
        }
    }
    c
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::asof::AsOf;

    #[test]
    fn an_owner_rule_becomes_an_unconfirmed_preference_with_its_quote() {
        let p = preferences("Thanks. From now on, run the tests before pushing. The export looks fine.");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].quote, "From now on, run the tests before pushing");
        assert!(!p[0].confirmed);
        assert!(preferences("The export looks fine.").is_empty());
    }

    #[test]
    fn a_preference_is_confirmed_only_by_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let demo = Scope::Project("demo".into());
        let text = b"Looks good. Always squash before merging. Thanks";
        let ids = record(&mem, &demo, "message:m1", text, 10).unwrap();
        assert_eq!(ids.len(), 1);
        assert!(
            record(&mem, &demo, "message:m1", text, 11).unwrap().is_empty(),
            "recorded once"
        );
        let facts = || mem.query(&Principal::Owner, &demo, None, AsOf::now(100)).unwrap().len();
        assert_eq!(facts(), 0, "an unconfirmed preference is not a fact");
        assert_eq!(pending(&mem, 10)[0].quote, "Always squash before merging");
        let session = Principal::Session {
            project: "demo".into(),
            machine: "mac".into(),
            target: "demo#main".into(),
            task: "card-1".into(),
            grants: vec![],
        };
        assert_eq!(confirm(&mem, &session, &ids[0], 20), Err(Rejected::NotOwner));
        assert_eq!(facts(), 0);
        let fact = confirm(&mem, &Principal::Owner, &ids[0], 20).unwrap();
        assert_eq!(
            confirm(&mem, &Principal::Owner, &ids[0], 21).unwrap(),
            fact,
            "idempotent"
        );
        let f = mem.get(&fact).unwrap();
        assert_eq!(
            (f.trust, f.statement.as_str()),
            (Trust::OwnerStated, "Always squash before merging")
        );
        assert!(pending(&mem, 10).is_empty());
        assert_eq!(
            confirm(&mem, &Principal::Owner, "PR-missing", 22),
            Err(Rejected::Unknown)
        );
        // One nobody confirmed expires and can no longer be confirmed.
        let late = record(&mem, &demo, "message:m2", b"Never deploy on Fridays", 30).unwrap();
        assert_eq!(expire_unconfirmed(&mem, 30 + UNCONFIRMED_TTL_US + 1).unwrap(), 1);
        assert_eq!(
            confirm(&mem, &Principal::Owner, &late[0], 40),
            Err(Rejected::NotCurrent)
        );
        // Said again later, it is offered again and can be confirmed.
        let again = record(&mem, &demo, "message:m3", b"Never deploy on Fridays", 50).unwrap();
        assert_eq!(again, late, "the same preference, offered again");
        assert!(confirm(&mem, &Principal::Owner, &again[0], 60).is_ok());
    }

    #[test]
    fn a_checkpoint_keeps_pointers_and_open_items() {
        let c = checkpoint(&[
            json!({"kind": "card", "id": "c1", "status": "landed"}),
            json!({"kind": "card", "id": "c2", "status": "running"}),
        ]);
        assert_eq!(c.pointers, ["card:c1"]);
        assert_eq!(c.open_items, ["card:c2"]);
    }
}
