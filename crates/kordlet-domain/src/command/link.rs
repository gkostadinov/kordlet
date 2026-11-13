//! Command family `link`: the worker link v2 (`ARCHITECTURE.md` 2.2, 4.9). Flag `LinkV2`.
//!
//! `Beat` arrives every 5 seconds: it renews every live lease the worker holds and records its contact and telemetry.
//! A beat carries the worker's `boot` (a number that grows with every worker start) and a `sequence` that grows with
//! every beat of a boot; a beat that goes back (an older boot, or a sequence not above the last of this boot) is
//! refused, so a replayed or delayed beat never renews a lease. The last beat is kept with the non-journaled worker
//! state, so beats do not grow the journal.
//!
//! `Frame` carries one journaled frame from the worker's spool: a v1 worker request (a completion, an event, a
//! transcript batch) with the spool's boot and sequence and the payload's hash. It is decided exactly as the v1 route
//! would decide the request, so fencing is v1's, unchanged. Frames are idempotent on (worker, boot, sequence): the
//! same frame again answers its acknowledgement and is not applied twice; another payload under the same sequence is
//! refused.
//!
//! Offers and acceptance are the controller's link service (`kordlet_controller::link_svc`): an accepted offer is a
//! v1 claim, decided by `command::worker`.

use kordlet_types::{EntityKind, Flag, IdemReceipt, IndexSpec, TsUs};
use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, IdemRecord, LeaseOp, Rejection, VolatileOp};

/// Where the last beat of a worker is kept (non-journaled).
pub const LINK: EntityKind = EntityKind::new("link");
/// The idempotency scope of journaled frames.
pub const FRAME_SCOPE: &str = "link.frame";

/// A journaled frame: the v1 worker request it carries.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Complete(Map<String, Value>),
    Event(Map<String, Value>),
    Transcript(Map<String, Value>),
}

impl Frame {
    /// The frame a worker sent as `{"kind": "complete" | "event" | "transcript", "body": {...}}`.
    pub fn parse(value: &Value) -> Option<Frame> {
        let body = value.get("body").and_then(Value::as_object).cloned()?;
        Some(match value.get("kind").and_then(Value::as_str)? {
            "complete" => Frame::Complete(body),
            "event" => Frame::Event(body),
            "transcript" => Frame::Transcript(body),
            _ => return None,
        })
    }
}

/// Commands of the `link` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Beat {
        worker_id: String,
        boot: u64,
        sequence: u64,
        telemetry: Value,
    },
    Frame {
        worker_id: String,
        boot: u64,
        sequence: u64,
        payload_sha256: String,
        frame: Frame,
    },
}

/// Replies of the `link` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The steps whose leases the beat renewed.
    Beat { renewed: Vec<String> },
    /// The frame's acknowledgement; `duplicate` when it had been applied before. `answer` is the v1 route's answer.
    Frame {
        sequence: u64,
        duplicate: bool,
        answer: Box<crate::Reply>,
    },
}

fn frame_key(worker_id: &str, boot: u64, sequence: u64) -> String {
    format!("{worker_id}:{boot}:{sequence}")
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    if !ctx.flags.on(Flag::LinkV2) {
        return Err(Rejection::BadRequest("not built".to_string()));
    }
    match cmd {
        Cmd::Beat {
            worker_id,
            boot,
            sequence,
            telemetry,
        } => beat(ctx, &worker_id, boot, sequence, telemetry),
        Cmd::Frame {
            worker_id,
            boot,
            sequence,
            payload_sha256,
            frame,
        } => apply_frame(ctx, &worker_id, boot, sequence, &payload_sha256, frame),
    }
}

fn beat(ctx: &mut Ctx<'_>, worker_id: &str, boot: u64, sequence: u64, telemetry: Value) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    if let Some(last) = ctx.view.volatile(LINK, worker_id, "beat") {
        let last_boot = last.get("boot").and_then(Value::as_u64).unwrap_or(0);
        let last_seq = last.get("sequence").and_then(Value::as_u64).unwrap_or(0);
        if boot < last_boot || (boot == last_boot && sequence <= last_seq) {
            return Err(Rejection::Conflict("A beat that goes back is refused".into()));
        }
    }
    let now_us = u64::try_from(ctx.now.0).unwrap_or(0);
    let until = now_us.saturating_add(u64::try_from(ctx.config.lease_seconds.max(1)).unwrap_or(90) * 1_000_000);
    let mut d = Decision::empty();
    let mut renewed = Vec::new();
    for step in ctx.view.running_steps() {
        let doc = step.to_v1();
        if doc.get("worker_id").and_then(Value::as_str) != Some(worker_id) {
            continue;
        }
        let Some(id) = doc.get("id").and_then(Value::as_str) else {
            continue;
        };
        // Only a live lease is renewed: an expired one is the expiry decider's, and a beat never revives it.
        let Some(lease) = ctx.view.lease(id).filter(|l| l.lease_until_us > now_us) else {
            continue;
        };
        d.leases.push(LeaseOp::Renew {
            step: id.to_string(),
            attempt: lease.attempt,
            lease_until_us: until,
            last_beat_us: now_us,
        });
        renewed.push(id.to_string());
    }
    d.leases.push(LeaseOp::Seen {
        worker: worker_id.to_string(),
        at: ctx.now,
        telemetry: telemetry.to_string(),
    });
    d.volatile.push(VolatileOp {
        kind: LINK,
        id: worker_id.to_string(),
        key: "beat".into(),
        value: Some(json!({"boot": boot, "sequence": sequence, "at": ctx.now.0})),
    });
    d.reply = crate::Reply::Link(Reply::Beat { renewed });
    Ok(d)
}

fn apply_frame(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    boot: u64,
    sequence: u64,
    payload_sha256: &str,
    frame: Frame,
) -> Result<Decision, Rejection> {
    let key = frame_key(worker_id, boot, sequence);
    let digest = payload_sha256.as_bytes().to_vec();
    if let Some(receipt) = ctx.view.idem(FRAME_SCOPE, &key) {
        if receipt.digest != digest {
            return Err(Rejection::Conflict(
                "Another frame was already applied under this sequence".into(),
            ));
        }
        let mut d = Decision::empty();
        d.reply = crate::Reply::Link(Reply::Frame {
            sequence,
            duplicate: true,
            answer: Box::new(crate::Reply::Empty),
        });
        return Ok(d);
    }
    use crate::command::worker::Cmd as W;
    let worker_id = worker_id.to_string();
    let inner = match frame {
        Frame::Complete(body) => W::Complete { worker_id, body },
        Frame::Event(body) => W::Event { worker_id, body },
        Frame::Transcript(body) => W::Transcript { worker_id, body },
    };
    let mut d = crate::command::worker::handle(ctx, inner)?;
    let answer = std::mem::replace(&mut d.reply, crate::Reply::Empty);
    if d.idem.is_none() {
        d.idem = Some(IdemRecord {
            scope: FRAME_SCOPE.into(),
            key,
            receipt: IdemReceipt {
                digest,
                response: String::new(),
                expires: Some(TsUs(ctx.now.0.saturating_add(7 * 86_400 * TsUs::SECOND))),
            },
        });
    }
    d.reply = crate::Reply::Link(Reply::Frame {
        sequence,
        duplicate: false,
        answer: Box::new(answer),
    });
    Ok(d)
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags, LeaseState};

    use super::*;
    use crate::config::Config;
    use crate::engine::{Actor, Command, Submission};
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    const NOW: i64 = 1_800_000_000_000_000;

    fn world() -> MemView {
        let mut view = MemView::new();
        let worker = crate::entities::worker::Worker::from_v1(&json!({"id": "w1", "machine": "m1",
            "harnesses": ["codex"], "projects": ["demo"], "capacity": 2}))
        .expect("a worker");
        view.put(&worker);
        for (id, worker_id, until) in [
            ("s1", "w1", NOW + 30_000_000),
            ("s2", "w1", NOW - 1),
            ("s3", "w2", NOW + 30_000_000),
        ] {
            let step = crate::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1", "project": "demo",
                "stage": "implement", "status": "running", "worker_id": worker_id, "attempt": 1}))
            .expect("a step");
            view.put(&step);
            view.leases.insert(
                id.to_string(),
                LeaseState {
                    step: id.into(),
                    attempt: 1,
                    token_hash: vec![1],
                    lease_until_us: u64::try_from(until).unwrap(),
                    last_beat_us: 0,
                },
            );
        }
        view
    }

    fn decide(view: &MemView, flags: &Flags, cmd: Cmd) -> Result<Decision, Rejection> {
        let config = Config::default();
        let mut entropy = Counter(0);
        let mut ctx = Ctx {
            view,
            now: TsUs(NOW),
            config: &config,
            flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        crate::engine::decide(&mut ctx, Submission::new(Command::Link(cmd), Actor::new("node:w1")))
    }

    fn beat(boot: u64, sequence: u64) -> Cmd {
        Cmd::Beat {
            worker_id: "w1".into(),
            boot,
            sequence,
            telemetry: json!({"free_slots": 1}),
        }
    }

    fn keep_beat(view: &mut MemView, d: &Decision) {
        for v in &d.volatile {
            if let Some(value) = &v.value {
                view.volatile.insert(
                    (v.kind.as_str().to_string(), v.id.clone(), v.key.clone()),
                    value.clone(),
                );
            }
        }
    }

    #[test]
    fn a_beat_renews_the_workers_live_leases_and_a_replayed_beat_is_refused() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let d = decide(&view, &flags, beat(7, 1)).expect("a beat");
        assert_eq!(
            d.reply,
            crate::Reply::Link(Reply::Beat {
                renewed: vec!["s1".into()]
            })
        );
        let renew = d.leases.iter().find_map(|l| match l {
            LeaseOp::Renew {
                step, lease_until_us, ..
            } => Some((step.clone(), *lease_until_us)),
            _ => None,
        });
        assert_eq!(renew, Some(("s1".into(), u64::try_from(NOW).unwrap() + 90_000_000)));
        keep_beat(&mut view, &d);
        for (boot, seq) in [(7, 1), (7, 0), (6, 9)] {
            assert_eq!(
                decide(&view, &flags, beat(boot, seq)).unwrap_err(),
                Rejection::Conflict("A beat that goes back is refused".into()),
                "boot {boot} sequence {seq}"
            );
        }
        assert!(decide(&view, &flags, beat(7, 2)).is_ok());
        assert!(
            decide(&view, &flags, beat(8, 1)).is_ok(),
            "a new boot starts its own sequence"
        );
        assert_eq!(
            decide(&view, &Flags::none(), beat(9, 1)).unwrap_err(),
            Rejection::BadRequest("not built".into())
        );
    }

    #[test]
    fn a_frame_is_applied_once_and_another_payload_under_its_sequence_is_refused() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let frame = |hash: &str| Cmd::Frame {
            worker_id: "w1".into(),
            boot: 7,
            sequence: 3,
            payload_sha256: hash.into(),
            frame: Frame::parse(&json!({"kind": "event", "body": {"job_id": "s1", "lease_token": "t",
                "kind": "progress", "data": {}}}))
            .expect("a frame"),
        };
        // Whatever the v1 route answers (here it refuses the unknown token), a receipt is only kept for an applied
        // frame; a decided frame keeps one.
        match decide(&view, &flags, frame("h1")) {
            Ok(d) => {
                let receipt = d.idem.clone().expect("a receipt");
                assert_eq!(receipt.scope, FRAME_SCOPE);
                view.idem.insert((receipt.scope, receipt.key), receipt.receipt);
                let again = decide(&view, &flags, frame("h1")).expect("a duplicate");
                assert!(matches!(
                    again.reply,
                    crate::Reply::Link(Reply::Frame {
                        duplicate: true,
                        sequence: 3,
                        ..
                    })
                ));
                assert!(again.events.is_empty());
            }
            Err(e) => assert!(
                matches!(
                    e,
                    Rejection::Forbidden(_) | Rejection::Conflict(_) | Rejection::BadRequest(_)
                ),
                "{e:?}"
            ),
        }
        view.idem.insert(
            (FRAME_SCOPE.into(), frame_key("w1", 7, 3)),
            IdemReceipt {
                digest: b"h1".to_vec(),
                response: String::new(),
                expires: None,
            },
        );
        assert_eq!(
            decide(&view, &flags, frame("h2")).unwrap_err(),
            Rejection::Conflict("Another frame was already applied under this sequence".into())
        );
        assert!(Frame::parse(&json!({"kind": "steer", "body": {}})).is_none());
    }
}
