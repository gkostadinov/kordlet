//! The `events` table: schema, append-only triggers, appending and reading rows.
//!
//! Appending assigns, per event: the next global `seq`; the next `stream_rev` of its stream; a `v1_cursor` of
//! `max + 1` when the event is v1-visible; an id `evt-<32 hex>` whose time bytes are the commit time and whose other
//! bytes derive from the previous hash and the sequence, so a replay of the same events gives the same ids; the
//! authority epoch; the payload as canonical JSON with its SHA-256; and the chain hash over the canonical header
//! (`kordlet_types::event`). Rows are never updated or deleted: triggers abort both, except the one update that
//! replaces a payload with a redaction tombstone while `redact.rs` holds the gate (`meta.redact_gate`).

use kordlet_types::event::GENESIS_PREV_HASH;
use kordlet_types::{Entropy, Envelope, NewEvent, TsUs, new_id, sha256};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::tx::TxError;

/// The id prefix of journal events.
pub const EVENT_ID_PREFIX: &str = "evt";

/// The `meta` key that opens the redaction gate for one sequence number.
pub(crate) const REDACT_GATE: &str = "redact_gate";

/// The schema of the `events` table and its triggers (`ARCHITECTURE.md` 3.4).
pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS events (
  seq            INTEGER PRIMARY KEY,
  v1_cursor      INTEGER UNIQUE,
  id             TEXT NOT NULL UNIQUE,
  ts_us          INTEGER NOT NULL,
  stream         TEXT NOT NULL,
  stream_rev     INTEGER NOT NULL,
  type           TEXT NOT NULL,
  ver            INTEGER NOT NULL,
  actor          TEXT NOT NULL,
  cause          TEXT,
  corr           TEXT,
  epoch          INTEGER NOT NULL,
  payload        TEXT NOT NULL,
  payload_sha256 BLOB NOT NULL,
  prev_hash      BLOB NOT NULL,
  hash           BLOB NOT NULL,
  UNIQUE (stream, stream_rev)
) STRICT;
CREATE INDEX IF NOT EXISTS events_type ON events (type, seq);
CREATE INDEX IF NOT EXISTS events_corr ON events (corr, seq) WHERE corr IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
BEGIN
  SELECT RAISE(ABORT, 'events are append-only');
END;
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
WHEN NOT (
      NEW.seq IS OLD.seq AND NEW.v1_cursor IS OLD.v1_cursor AND NEW.id IS OLD.id AND NEW.ts_us IS OLD.ts_us
  AND NEW.stream IS OLD.stream AND NEW.stream_rev IS OLD.stream_rev AND NEW.type IS OLD.type AND NEW.ver IS OLD.ver
  AND NEW.actor IS OLD.actor AND NEW.cause IS OLD.cause AND NEW.corr IS OLD.corr AND NEW.epoch IS OLD.epoch
  AND NEW.payload_sha256 IS OLD.payload_sha256 AND NEW.prev_hash IS OLD.prev_hash AND NEW.hash IS OLD.hash
  AND json_valid(NEW.payload) AND json_extract(NEW.payload, '$.redacted') IS 1
  AND EXISTS (SELECT 1 FROM meta WHERE key = 'redact_gate' AND value = CAST(CAST(OLD.seq AS TEXT) AS BLOB))
)
BEGIN
  SELECT RAISE(ABORT, 'events are append-only; only an audited redaction may replace a payload');
END;
"#;

/// The columns read by [`read_row`], in order.
pub const COLUMNS: &str = "seq, v1_cursor, id, ts_us, stream, stream_rev, type, ver, actor, cause, corr, epoch, \
                           payload, payload_sha256, prev_hash, hash";

/// Entropy for event ids: SHA-256 of the previous hash and the sequence, so ids are unique and replayable.
struct ChainEntropy {
    seed: [u8; 32],
}

impl ChainEntropy {
    fn new(prev_hash: &[u8; 32], seq: i64) -> Self {
        let mut buf = Vec::with_capacity(48);
        buf.extend_from_slice(b"kordlet/event-id/v1");
        buf.extend_from_slice(prev_hash);
        buf.extend_from_slice(&seq.to_be_bytes());
        ChainEntropy { seed: sha256(&buf) }
    }
}

impl Entropy for ChainEntropy {
    fn fill(&mut self, buf: &mut [u8]) {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.seed[i % 32];
        }
    }
}

fn digest(bytes: Vec<u8>, column: &str) -> Result<[u8; 32], TxError> {
    bytes
        .try_into()
        .map_err(|_| TxError::Corrupt(format!("{column} is not 32 bytes")))
}

/// The newest row's sequence and hash, or `(0, genesis)` for an empty journal.
pub fn head(conn: &Connection) -> Result<(i64, [u8; 32]), TxError> {
    let row: Option<(i64, Vec<u8>)> = conn
        .query_row("SELECT seq, hash FROM events ORDER BY seq DESC LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    match row {
        Some((seq, hash)) => Ok((seq, digest(hash, "hash")?)),
        None => Ok((0, GENESIS_PREV_HASH)),
    }
}

/// Appends events in order and returns their envelopes. Runs inside the caller's transaction.
pub fn append(conn: &Connection, events: Vec<NewEvent>, now: TsUs, epoch: i64) -> Result<Vec<Envelope>, TxError> {
    let mut out = Vec::with_capacity(events.len());
    if events.is_empty() {
        return Ok(out);
    }
    let (mut seq, mut prev_hash) = head(conn)?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO events (seq, v1_cursor, id, ts_us, stream, stream_rev, type, ver, actor, cause, corr, epoch, \
         payload, payload_sha256, prev_hash, hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, \
         ?14, ?15, ?16)",
    )?;
    let mut rev_of = conn.prepare_cached("SELECT COALESCE(MAX(stream_rev), 0) FROM events WHERE stream = ?1")?;
    let mut cursor_max = conn.prepare_cached("SELECT COALESCE(MAX(v1_cursor), 0) FROM events")?;
    for ne in events {
        if ne.stream.is_empty() {
            return Err(TxError::Invalid("an event needs a stream".into()));
        }
        if ne.actor.is_empty() {
            return Err(TxError::Invalid("an event needs an actor".into()));
        }
        let kind = ne.event.kind_name().into_owned();
        if kind.is_empty() {
            return Err(TxError::Invalid("an event needs a kind".into()));
        }
        let ver = ne.event.ver();
        if ver == 0 {
            return Err(TxError::Invalid(format!("event kind {kind} has version 0")));
        }
        seq += 1;
        let stream_rev: i64 = rev_of.query_row(params![ne.stream], |r| r.get::<_, i64>(0))? + 1;
        let v1_cursor = if ne.event.v1_visible() {
            Some(cursor_max.query_row([], |r| r.get::<_, i64>(0))? + 1)
        } else {
            None
        };
        let payload = ne.event.payload();
        let payload_text = kordlet_types::canonical::canonical_string(&payload);
        let id = new_id(EVENT_ID_PREFIX, now, &mut ChainEntropy::new(&prev_hash, seq));
        let mut env = Envelope {
            seq,
            v1_cursor,
            id,
            ts: now,
            stream: ne.stream,
            stream_rev,
            kind,
            ver,
            actor: ne.actor,
            cause: ne.cause,
            corr: ne.corr,
            epoch,
            payload,
            payload_sha256: [0; 32],
            prev_hash,
            hash: [0; 32],
        };
        env.payload_sha256 = sha256(payload_text.as_bytes());
        env.hash = env.compute_hash();
        insert.execute(params![
            env.seq,
            env.v1_cursor,
            env.id,
            env.ts.0,
            env.stream,
            env.stream_rev,
            env.kind,
            i64::from(env.ver),
            env.actor,
            env.cause,
            env.corr,
            env.epoch,
            payload_text,
            env.payload_sha256.as_slice(),
            env.prev_hash.as_slice(),
            env.hash.as_slice(),
        ])?;
        prev_hash = env.hash;
        out.push(env);
    }
    Ok(out)
}

/// Reads one row selected with [`COLUMNS`].
pub fn read_row(r: &Row<'_>) -> rusqlite::Result<RawRow> {
    Ok(RawRow {
        seq: r.get(0)?,
        v1_cursor: r.get(1)?,
        id: r.get(2)?,
        ts_us: r.get(3)?,
        stream: r.get(4)?,
        stream_rev: r.get(5)?,
        kind: r.get(6)?,
        ver: r.get(7)?,
        actor: r.get(8)?,
        cause: r.get(9)?,
        corr: r.get(10)?,
        epoch: r.get(11)?,
        payload: r.get(12)?,
        payload_sha256: r.get(13)?,
        prev_hash: r.get(14)?,
        hash: r.get(15)?,
    })
}

/// A row as stored, before its payload is parsed.
#[derive(Debug, Clone)]
pub struct RawRow {
    pub seq: i64,
    pub v1_cursor: Option<i64>,
    pub id: String,
    pub ts_us: i64,
    pub stream: String,
    pub stream_rev: i64,
    pub kind: String,
    pub ver: i64,
    pub actor: String,
    pub cause: Option<String>,
    pub corr: Option<String>,
    pub epoch: i64,
    pub payload: String,
    pub payload_sha256: Vec<u8>,
    pub prev_hash: Vec<u8>,
    pub hash: Vec<u8>,
}

impl RawRow {
    /// Whether the stored payload text is the original: its SHA-256 matches the kept digest.
    pub fn payload_text_ok(&self) -> bool {
        sha256(self.payload.as_bytes()).as_slice() == self.payload_sha256.as_slice()
    }

    /// The envelope of this row.
    pub fn envelope(self) -> Result<Envelope, TxError> {
        let ver =
            u32::try_from(self.ver).map_err(|_| TxError::Corrupt(format!("row {} has a bad version", self.seq)))?;
        let payload = serde_json::from_str(&self.payload)
            .map_err(|_| TxError::Corrupt(format!("row {} has a payload that is not JSON", self.seq)))?;
        Ok(Envelope {
            seq: self.seq,
            v1_cursor: self.v1_cursor,
            id: self.id,
            ts: TsUs(self.ts_us),
            stream: self.stream,
            stream_rev: self.stream_rev,
            kind: self.kind,
            ver,
            actor: self.actor,
            cause: self.cause,
            corr: self.corr,
            epoch: self.epoch,
            payload,
            payload_sha256: digest(self.payload_sha256, "payload_sha256")?,
            prev_hash: digest(self.prev_hash, "prev_hash")?,
            hash: digest(self.hash, "hash")?,
        })
    }
}

/// Events after `after_seq`, oldest first, at most `limit`.
pub fn after(conn: &Connection, after_seq: i64, limit: usize) -> Result<Vec<Envelope>, TxError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![after_seq, limit], read_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.envelope()?);
    }
    Ok(out)
}

/// Events after a v1 cursor, in cursor order, at most `limit` (the order v1 clients read).
pub fn after_v1(conn: &Connection, after_cursor: i64, limit: usize) -> Result<Vec<Envelope>, TxError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM events WHERE v1_cursor > ?1 ORDER BY v1_cursor LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![after_cursor, limit], read_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.envelope()?);
    }
    Ok(out)
}

/// The row at `seq`, if any.
pub fn at(conn: &Connection, seq: i64) -> Result<Option<RawRow>, TxError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM events WHERE seq = ?1"),
            params![seq],
            read_row,
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_derive_from_the_chain() {
        let mut a = ChainEntropy::new(&[1; 32], 7);
        let mut b = ChainEntropy::new(&[1; 32], 7);
        let mut c = ChainEntropy::new(&[1; 32], 8);
        let (x, y, z) = (
            new_id("evt", TsUs(1_000_000), &mut a),
            new_id("evt", TsUs(1_000_000), &mut b),
            new_id("evt", TsUs(1_000_000), &mut c),
        );
        assert_eq!(x, y);
        assert_ne!(x, z);
        assert!(kordlet_types::ids::is_new_id(&x));
    }
}
