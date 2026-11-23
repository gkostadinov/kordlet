//! Command family `approval`: approvals and standing grants (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface
//! (F1).
//!
//! `Request` records an approval for a payload (T0 to T3; T4 is a human action, never an approval). The payload names
//! its `effect_type` and `targets`; the targets and the preview the owner sees are derived from it, and the requested
//! tier may not be below the effect type's declared class. A request for the same subject with another payload or tier
//! supersedes the pending one; the same payload and tier again answers the pending id. `Decide` is accepted only from
//! the owner and, for an accepting T3 decision, only with a passkey assertion bound to the approval, its payload and
//! one ceremony (`crate::approval::check_decision`); an accepted T3 approval stays usable for 15 minutes.
//! `Authorize` is the only way to spend authority: it derives the hash, effect and targets from the payload, finds
//! the accepted approval or the grant that covers every target, and records its use (the approval consumed, or the
//! grant use journaled) in the same step, answering the source and a nonce derived from it. A permit is signed only
//! after that step committed, so one approval yields one permit. `Expire` closes a pending approval past its time.
//! Grants: `CreateGrant` (owner only, at most T2, effect types declared at most T2, no unenforced invariants, bounded
//! rate and window) and `RevokeGrant`. The fold changes a status only from the state that permits it.

use kordlet_types::events::approval::{ApprovalDecided, ApprovalEvent, ApprovalRequested, GrantCreated};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexArg, IndexSpec, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::approval::{
    ApprovalState, AssertionProof, Authority, EffectRef, Grant, Principal, T3_VALID_S, authority, check_decision,
    payload_sha256,
};
use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::approval::{GRANT_INDEX, GRANT_KIND, KIND, STATUS_INDEX};
use crate::tier::{EffectClasses, Tier};
use crate::view::View;

/// The longest an approval stays pending.
pub const MAX_TTL_S: i64 = 7 * 86_400;
/// The longest window a grant's rate counts over.
pub const MAX_GRANT_WINDOW_S: i64 = 30 * 86_400;
/// The highest rate a grant may allow per window (the fold keeps this many uses).
pub const MAX_GRANT_RATE: u32 = 1_000;

/// Commands of the `approval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Request(Box<RequestArgs>),
    Decide {
        id: String,
        accepted: bool,
        principal: Principal,
        assertion: Option<AssertionProof>,
    },
    Authorize(Box<AuthorizeArgs>),
    Expire {
        id: String,
    },
    CreateGrant {
        grant: Box<GrantCreated>,
        principal: Principal,
    },
    RevokeGrant {
        id: String,
        principal: Principal,
    },
}

/// What a permit is asked for: the payload itself, the tier classified for it, the attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthorizeArgs {
    /// `{effect_type, targets: [...], params: {...}, ...}`: the hash is computed over all of it.
    pub payload: Value,
    /// The tier `crate::tier::classify` gave the effect on its target; never below the declared class.
    pub tier: Tier,
    pub attempt: i64,
}

/// What an approval request carries.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestArgs {
    pub kind: String,
    pub tier: Tier,
    pub subject: String,
    pub payload: Value,
    pub preview: String,
    pub targets: Vec<String>,
    pub blast_radius: String,
    pub requested_by: String,
    pub ttl_s: i64,
}

/// Replies of the `approval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Requested {
        id: String,
        superseded: Vec<String>,
    },
    Decided {
        id: String,
        status: String,
    },
    /// Authority was found and its use recorded: `source` is `approval:<id>`, `grant:<id>` or `enrollment`.
    Authorized {
        source: String,
        payload_sha256: String,
        tier: Tier,
        nonce: String,
    },
    Expired {
        id: String,
    },
    Grant {
        id: String,
    },
}

/// The effect type, targets and parameters a payload names.
pub fn payload_parts(payload: &Value) -> Result<(String, Vec<String>, Value), Rejection> {
    let effect = payload
        .get("effect_type")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        .ok_or_else(|| Rejection::BadRequest("the payload names its effect_type".into()))?
        .to_string();
    let targets: Vec<String> = payload
        .get("targets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if targets.is_empty() {
        return Err(Rejection::BadRequest("the payload names its targets".into()));
    }
    let params = payload.get("params").cloned().unwrap_or(Value::Object(Map::new()));
    Ok((effect, targets, params))
}

/// The lowest tier an effect type may be requested or authorized at: its declared class, or T3 when undeclared (exec
/// effects are classified per target and may be lower).
pub fn tier_floor(effect_type: &str) -> Tier {
    let classes = EffectClasses::builtin();
    if classes.exec.iter().any(|e| e == effect_type) {
        return Tier::T0;
    }
    classes.classes.get(effect_type).copied().unwrap_or(Tier::T3)
}

/// When an approval document stops being usable: its expiry, or 15 minutes after a T3 acceptance.
pub fn usable_until(doc: &Value) -> i64 {
    let expires = doc.get("expires_at_us").and_then(Value::as_i64).unwrap_or(0);
    match doc.get("valid_until_us").and_then(Value::as_i64) {
        Some(v) => expires.min(v),
        None => expires,
    }
}

fn event(kind: &kordlet_types::EntityKind, id: &str, e: ApprovalEvent, actor: &str) -> NewEvent {
    NewEvent {
        stream: format!("{}:{id}", kind.as_str()),
        event: Event::Approval(e),
        actor: actor.to_string(),
        cause: None,
        corr: None,
    }
}

fn reply(events: Vec<NewEvent>, r: Reply) -> Decision {
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Approval(r);
    d
}

fn s<'v>(doc: &'v Value, k: &str) -> &'v str {
    doc.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn principal_name(p: Principal) -> String {
    match p {
        Principal::Owner(c) => format!("owner:{}", c.as_str()),
        Principal::Agent => "agent".into(),
        Principal::Brain => "brain".into(),
        Principal::Participant => "participant".into(),
    }
}

/// The pending approvals.
pub fn pending(view: &dyn View) -> Vec<kordlet_types::EntityDoc> {
    view.query(STATUS_INDEX, &[IndexArg::from("pending")])
}

/// Pending approvals past their expiry at `now`.
pub fn due_expiries(view: &dyn View, now: TsUs) -> Vec<String> {
    pending(view)
        .into_iter()
        .filter(|d| {
            d.doc
                .get("expires_at_us")
                .and_then(Value::as_i64)
                .is_some_and(|t| t <= now.0)
        })
        .map(|d| d.id)
        .collect()
}

/// A grant document as the rules see it.
pub fn grant_of(doc: &Value) -> Grant {
    let strs = |k: &str| -> Vec<String> {
        doc.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    Grant {
        id: s(doc, "id").to_string(),
        tier_ceiling: Tier::parse(s(doc, "tier_ceiling")).unwrap_or(Tier::T0),
        effect_types: strs("effect_types"),
        targets: strs("targets"),
        constraints: doc
            .get("constraints")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        rate: doc.get("rate").and_then(Value::as_u64).unwrap_or(0) as u32,
        window_s: doc.get("window_s").and_then(Value::as_i64).unwrap_or(0),
        expires_at_us: doc.get("expires_at_us").and_then(Value::as_i64).unwrap_or(0),
        revoked: doc.get("revoked").and_then(Value::as_bool).unwrap_or(false),
        uses: doc
            .get("uses")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default(),
    }
}

/// The kind of an approval an MCP participant asked for: the owner's answer to a session, which never authorizes a
/// permit (its payload names the session) and never seeds a grant.
pub const PARTICIPANT_REQUEST: &str = "participant_request";

/// Whether the owner has accepted at least two identical tier 2 approvals (same effect type and targets) outside a
/// grant: the second tap offers "always allow this on this target" as a grant. A participant's requests are never
/// counted and never offer one, so sessions cannot seed a grant that would cover Kordlet's own effects.
pub fn suggests_grant(view: &dyn View, approval: &Value) -> bool {
    let effect = approval.get("payload").and_then(|p| p.get("effect_type")).cloned();
    let targets = approval.get("targets").cloned();
    s(approval, "tier") == "T2"
        && s(approval, "kind") != PARTICIPANT_REQUEST
        && view
            .query(STATUS_INDEX, &[IndexArg::from("accepted")])
            .into_iter()
            .chain(view.query(STATUS_INDEX, &[IndexArg::from("consumed")]))
            .filter(|d| {
                s(&d.doc, "tier") == "T2"
                    && s(&d.doc, "kind") != PARTICIPANT_REQUEST
                    && d.doc.get("payload").and_then(|p| p.get("effect_type")).cloned() == effect
                    && d.doc.get("targets").cloned() == targets
            })
            .count()
            >= 2
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let now = ctx.now.0;
    match cmd {
        Cmd::Request(args) => {
            let RequestArgs {
                kind,
                tier,
                subject,
                payload,
                preview,
                targets: _,
                blast_radius,
                requested_by,
                ttl_s,
            } = *args;
            if tier == Tier::T4 {
                return Err(Rejection::BadRequest("T4 is a human action, never an approval".into()));
            }
            if subject.trim().is_empty() || !payload.is_object() {
                return Err(Rejection::BadRequest(
                    "an approval needs a subject and a payload object".into(),
                ));
            }
            let (effect_type, targets, _) = payload_parts(&payload)?;
            if tier < tier_floor(&effect_type) {
                return Err(Rejection::BadRequest(format!(
                    "{effect_type} is never below {}",
                    tier_floor(&effect_type).as_str()
                )));
            }
            let hash = payload_sha256(&payload);
            let open: Vec<_> = pending(ctx.view)
                .into_iter()
                .filter(|d| s(&d.doc, "subject") == subject)
                .collect();
            if let Some(same) = open
                .iter()
                .find(|d| s(&d.doc, "payload_sha256") == hash && s(&d.doc, "tier") == tier.as_str())
            {
                return Ok(reply(
                    Vec::new(),
                    Reply::Requested {
                        id: same.id.clone(),
                        superseded: Vec::new(),
                    },
                ));
            }
            let id = new_id("ap", ctx.now, ctx.entropy);
            let mut events: Vec<NewEvent> = open
                .iter()
                .map(|d| {
                    event(
                        &KIND,
                        &d.id,
                        ApprovalEvent::Superseded {
                            id: d.id.clone(),
                            by_id: id.clone(),
                        },
                        &requested_by,
                    )
                })
                .collect();
            let superseded = open.iter().map(|d| d.id.clone()).collect();
            // What the owner reads is derived from the payload; the requester's note is labelled as such.
            let note: String = preview.chars().take(500).collect();
            let derived = format!("{} {} on {}", tier.as_str(), effect_type, targets.join(", "));
            let preview = if note.trim().is_empty() {
                derived
            } else {
                format!("{derived}\nRequester's note: {note}")
            };
            events.push(event(
                &KIND,
                &id,
                ApprovalEvent::Requested(Box::new(ApprovalRequested {
                    id: id.clone(),
                    kind,
                    tier: tier.as_str().into(),
                    subject,
                    payload,
                    payload_sha256: hash,
                    preview,
                    targets,
                    blast_radius,
                    requested_by: requested_by.clone(),
                    expires_at_us: now + ttl_s.clamp(60, MAX_TTL_S) * 1_000_000,
                })),
                &requested_by,
            ));
            Ok(reply(events, Reply::Requested { id, superseded }))
        }
        Cmd::Decide {
            id,
            accepted,
            principal,
            assertion,
        } => {
            let doc = ctx.view.entity(KIND, &id).ok_or(Rejection::NotFound)?;
            if s(&doc, "status") != "pending" {
                return Err(Rejection::Conflict("The approval is no longer pending".into()));
            }
            if doc
                .get("expires_at_us")
                .and_then(Value::as_i64)
                .is_some_and(|t| t <= now)
            {
                return Err(Rejection::Conflict("The approval has expired".into()));
            }
            let tier = Tier::parse(s(&doc, "tier")).unwrap_or(Tier::T3);
            check_decision(
                principal,
                accepted,
                tier,
                &id,
                s(&doc, "payload_sha256"),
                assertion.as_ref(),
                now,
            )
            .map_err(|e| match principal {
                Principal::Owner(_) => Rejection::BadRequest(e.to_string()),
                _ => Rejection::Forbidden(e.to_string()),
            })?;
            let channel = match principal {
                Principal::Owner(c) => c.as_str().to_string(),
                _ => String::new(),
            };
            let status = if accepted { "accepted" } else { "declined" };
            let by = principal_name(principal);
            Ok(reply(
                vec![event(
                    &KIND,
                    &id,
                    ApprovalEvent::Decided(ApprovalDecided {
                        id: id.clone(),
                        accepted,
                        channel,
                        by: by.clone(),
                        assertion: assertion.is_some(),
                        at_us: now,
                    }),
                    &by,
                )],
                Reply::Decided {
                    id,
                    status: status.into(),
                },
            ))
        }
        Cmd::Authorize(args) => {
            let AuthorizeArgs { payload, tier, attempt } = *args;
            let (effect_type, targets, params) = payload_parts(&payload)?;
            if tier < tier_floor(&effect_type) {
                return Err(Rejection::BadRequest(format!(
                    "{effect_type} is never below {}",
                    tier_floor(&effect_type).as_str()
                )));
            }
            let hash = payload_sha256(&payload);
            let approvals: Vec<ApprovalState> = ctx
                .view
                .query(STATUS_INDEX, &[IndexArg::from("accepted")])
                .into_iter()
                .map(|d| ApprovalState {
                    id: d.id.clone(),
                    tier: Tier::parse(s(&d.doc, "tier")).unwrap_or(Tier::T0),
                    payload_sha256: s(&d.doc, "payload_sha256").to_string(),
                    status: s(&d.doc, "status").to_string(),
                    expires_at_us: usable_until(&d.doc),
                })
                .collect();
            let grants: Vec<Grant> = ctx
                .view
                .query(GRANT_INDEX, &[IndexArg::from("all")])
                .iter()
                .map(|d| grant_of(&d.doc))
                .collect();
            // Every target must be covered: a grant is checked per target, an approval covers its whole payload.
            let mut found: Option<Authority> = None;
            for target in &targets {
                let effect = EffectRef {
                    tier,
                    payload_sha256: &hash,
                    effect_type: &effect_type,
                    target,
                    params: &params,
                };
                let a = authority(effect, &approvals, &grants, now).map_err(|e| Rejection::Conflict(e.to_string()))?;
                match (&found, &a) {
                    (None, _) => found = Some(a),
                    (Some(Authority::Grant(g1)), Authority::Grant(g2)) if g1 != g2 => {
                        return Err(Rejection::Conflict("one grant must cover every target".into()));
                    }
                    _ => {}
                }
            }
            let auth = found.ok_or_else(|| Rejection::Conflict("nothing covers this effect".into()))?;
            let source = match &auth {
                Authority::Automatic => "enrollment".to_string(),
                // The source names the tier the owner approved at (a tier 3 one with the passkey), and the permit's
                // signature covers it: the custody process holds the effect to that tier, never to "an approval".
                Authority::Approval(id) => {
                    let approved = approvals.iter().find(|a| &a.id == id).map_or(tier, |a| a.tier);
                    format!("approval:{}:{id}", approved.as_str().to_ascii_lowercase())
                }
                Authority::Grant(id) => format!("grant:{id}"),
            };
            let nonce =
                kordlet_types::hash::sha256_hex(format!("{source}\0{attempt}\0{hash}").as_bytes())[..32].to_string();
            let events = match &auth {
                Authority::Automatic => Vec::new(),
                Authority::Approval(id) => vec![event(
                    &KIND,
                    id,
                    ApprovalEvent::Consumed {
                        id: id.clone(),
                        nonce: nonce.clone(),
                        at_us: now,
                    },
                    "system",
                )],
                Authority::Grant(id) => targets
                    .iter()
                    .take(1)
                    .map(|target| {
                        event(
                            &GRANT_KIND,
                            id,
                            ApprovalEvent::GrantUsed {
                                id: id.clone(),
                                effect_type: effect_type.clone(),
                                target: target.clone(),
                                payload_sha256: hash.clone(),
                                at_us: now,
                            },
                            "system",
                        )
                    })
                    .collect(),
            };
            Ok(reply(
                events,
                Reply::Authorized {
                    source,
                    payload_sha256: hash,
                    tier,
                    nonce,
                },
            ))
        }
        Cmd::Expire { id } => {
            let doc = ctx.view.entity(KIND, &id).ok_or(Rejection::NotFound)?;
            if s(&doc, "status") != "pending" {
                return Err(Rejection::Conflict("The approval is no longer pending".into()));
            }
            if doc.get("expires_at_us").and_then(Value::as_i64).is_none_or(|t| t > now) {
                return Err(Rejection::Conflict("The approval has not expired yet".into()));
            }
            Ok(reply(
                vec![event(&KIND, &id, ApprovalEvent::Expired { id: id.clone() }, "system")],
                Reply::Expired { id },
            ))
        }
        Cmd::CreateGrant { grant, principal } => {
            if !matches!(principal, Principal::Owner(_)) {
                return Err(Rejection::Forbidden("only the owner creates grants".into()));
            }
            let ceiling = Tier::parse(&grant.tier_ceiling).unwrap_or(Tier::T3);
            if ceiling >= Tier::T3 {
                return Err(Rejection::BadRequest("grants never cover T3 or above".into()));
            }
            let classes = EffectClasses::builtin();
            if !grant.invariants.is_empty() {
                return Err(Rejection::BadRequest(
                    "grant invariants are not enforced yet; a grant cannot carry them".into(),
                ));
            }
            if grant.effect_types.is_empty()
                || grant.targets.is_empty()
                || grant.rate == 0
                || grant.rate > MAX_GRANT_RATE
                || grant.window_s <= 0
                || grant.window_s > MAX_GRANT_WINDOW_S
                || grant.expires_at_us <= now
            {
                return Err(Rejection::BadRequest(
                    "a grant names effect types, targets, a rate, a window and a future expiry".into(),
                ));
            }
            if grant
                .effect_types
                .iter()
                .any(|e| classes.classes.get(e).is_none_or(|t| *t >= Tier::T3) && !classes.exec.contains(e))
            {
                return Err(Rejection::BadRequest(
                    "a grant covers only effect types declared at T2 or below".into(),
                ));
            }
            let id = if grant.id.is_empty() {
                new_id("grant", ctx.now, ctx.entropy)
            } else {
                grant.id.clone()
            };
            if ctx.view.entity(GRANT_KIND, &id).is_some() {
                return Err(Rejection::Conflict("The grant exists".into()));
            }
            let mut g = *grant;
            g.id = id.clone();
            g.by = principal_name(principal);
            let by = g.by.clone();
            Ok(reply(
                vec![event(&GRANT_KIND, &id, ApprovalEvent::GrantCreated(Box::new(g)), &by)],
                Reply::Grant { id },
            ))
        }
        Cmd::RevokeGrant { id, principal } => {
            if !matches!(principal, Principal::Owner(_)) {
                return Err(Rejection::Forbidden("only the owner revokes grants".into()));
            }
            ctx.view.entity(GRANT_KIND, &id).ok_or(Rejection::NotFound)?;
            let by = principal_name(principal);
            Ok(reply(
                vec![event(
                    &GRANT_KIND,
                    &id,
                    ApprovalEvent::GrantRevoked {
                        id: id.clone(),
                        by: by.clone(),
                    },
                    &by,
                )],
                Reply::Grant { id },
            ))
        }
    }
}

/// Registration point: folds one event of the `ApprovalEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &ApprovalEvent) {
    let mut map: Map<String, Value> = doc.doc.as_object().cloned().unwrap_or_default();
    let set_status = |map: &mut Map<String, Value>, s: &str| {
        map.insert("status".into(), json!(s));
    };
    let status = map
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match event {
        ApprovalEvent::Requested(r) => {
            if status.is_empty() {
                if let Value::Object(fields) = serde_json::to_value(r.as_ref()).unwrap_or(Value::Null) {
                    map.extend(fields);
                }
                set_status(&mut map, "pending");
            }
        }
        ApprovalEvent::Decided(d) if status == "pending" => {
            set_status(&mut map, if d.accepted { "accepted" } else { "declined" });
            if d.accepted && map.get("tier").and_then(Value::as_str) == Some("T3") {
                map.insert("valid_until_us".into(), json!(d.at_us + T3_VALID_S * 1_000_000));
            }
            map.insert("decision".into(), serde_json::to_value(d).unwrap_or(Value::Null));
        }
        ApprovalEvent::Superseded { by_id, .. } if status == "pending" => {
            set_status(&mut map, "superseded");
            map.insert("superseded_by".into(), json!(by_id));
        }
        ApprovalEvent::Expired { .. } if status == "pending" => set_status(&mut map, "expired"),
        ApprovalEvent::Consumed { nonce, at_us, .. } if status == "accepted" => {
            set_status(&mut map, "consumed");
            map.insert("consumed".into(), json!({"nonce": nonce, "at_us": at_us}));
        }
        ApprovalEvent::GrantCreated(g) => {
            if map.get("id").is_none() {
                if let Value::Object(fields) = serde_json::to_value(g.as_ref()).unwrap_or(Value::Null) {
                    map.extend(fields);
                }
                map.insert("revoked".into(), json!(false));
                map.insert("uses".into(), json!([]));
            }
        }
        ApprovalEvent::GrantUsed { at_us, .. } => {
            let uses = map.entry("uses").or_insert_with(|| json!([]));
            if let Some(a) = uses.as_array_mut() {
                a.push(json!(at_us));
                if a.len() > MAX_GRANT_RATE as usize {
                    a.drain(..a.len() - MAX_GRANT_RATE as usize);
                }
            }
        }
        ApprovalEvent::GrantRevoked { .. } => {
            map.insert("revoked".into(), json!(true));
        }
        // A transition from a state that does not permit it changes nothing.
        _ => {}
    }
    doc.status = map.get("status").and_then(Value::as_str).map(str::to_string);
    doc.doc = Value::Object(map);
}

/// The effect type of a command an agent session asked to run that its project marks as needing a decision.
pub const AGENT_COMMAND: &str = "agent.command";

fn agent_command_run(doc: &Value) -> Option<&str> {
    let payload = doc.get("payload")?;
    (payload.get("effect_type").and_then(Value::as_str) == Some(AGENT_COMMAND))
        .then(|| {
            payload
                .get("params")
                .and_then(|p| p.get("run_id"))
                .and_then(Value::as_str)
        })
        .flatten()
}

/// How many times one step may park on permission decisions before it stops for the owner instead.
pub const MAX_PERMISSION_ROUNDS: u64 = 3;

fn agent_command_param<'v>(doc: &'v Value, key: &str) -> Option<&'v Value> {
    let payload = doc.get("payload")?;
    (payload.get("effect_type").and_then(Value::as_str) == Some(AGENT_COMMAND))
        .then(|| payload.get("params").and_then(|p| p.get(key)))
        .flatten()
}

/// `RoutedPermissionPrompts`: the commands an implement session asked to run that need the owner's decision become
/// T2 approval records (`agent.command`, targets `project:<id>`, the argv, run, step and round in their parameters),
/// and the run parks on them with the step to retry. Nothing parks unless at least one approval was opened; a step
/// past [`MAX_PERMISSION_ROUNDS`] stops for the owner instead of asking again.
pub fn request_permissions(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    project: &str,
    step_id: &str,
    round: u64,
    commands: &[String],
) -> Vec<NewEvent> {
    if round > MAX_PERMISSION_ROUNDS {
        let summary = "The session asked again for commands that need your decision; retry the step or cancel the run.";
        return crate::wait::park_with_stop(ctx, run_id, summary);
    }
    let mut out: Vec<NewEvent> = Vec::new();
    let mut opened = 0;
    for (n, command) in commands.iter().enumerate() {
        let argv: Vec<String> = command.split_whitespace().map(str::to_string).collect();
        if argv.is_empty() {
            continue;
        }
        let payload = json!({"effect_type": AGENT_COMMAND, "targets": [format!("project:{project}")],
            "params": {"argv": argv, "run_id": run_id, "step_id": step_id, "round": round}});
        let args = RequestArgs {
            kind: "permission".into(),
            tier: Tier::T2,
            subject: format!("permission:{run_id}:{round}:{n}"),
            payload,
            preview: format!("Allow exactly `{command}` for this run of {project}"),
            targets: vec![format!("project:{project}")],
            blast_radius: "project".into(),
            requested_by: "system".into(),
            ttl_s: 7 * 86_400,
        };
        if let Ok(d) = crate::engine::on_top(ctx, &out, |ctx| handle(ctx, Cmd::Request(Box::new(args)))) {
            opened += usize::from(!d.events.is_empty());
            out.extend(d.events);
        }
    }
    if opened == 0 {
        // No approval could be opened: the step must not stay blocked with nothing to resume it.
        let summary = "A command the session asked to run needs your decision, but no approval could be opened; retry the step or cancel the run.";
        let more = crate::engine::on_top(ctx, &out, |ctx| crate::wait::park_with_stop(ctx, run_id, summary));
        out.extend(more);
        return out;
    }
    let summary = "A command the session asked to run needs your decision; the step resumes once you approve it.";
    let more = crate::engine::on_top(ctx, &out, |ctx| {
        crate::wait::park_for_approval(ctx, run_id, step_id, summary)
    });
    out.extend(more);
    out
}

/// Registration point: submissions this family reacts with after events were applied. When an `agent.command`
/// approval is decided or expires and no approval of its round is pending any more: every one accepted clears the
/// run's permission wait (the step is retried with the grants in its policy); any declined or expired turns the
/// wait into an owner stop (Retry or Cancel), so the run is never left parked with nothing to do.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (now, config);
    if !flags.on(kordlet_types::Flag::RoutedPermissionPrompts) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut done: Vec<(String, u64)> = Vec::new();
    for env in applied
        .iter()
        .filter(|e| e.kind == "approval.decided" || e.kind == "approval.expired")
    {
        let Some(id) = env.payload.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(doc) = view.entity(KIND, id) else { continue };
        let Some(run_id) = agent_command_run(&doc).map(str::to_string) else {
            continue;
        };
        let round = agent_command_param(&doc, "round").and_then(Value::as_u64).unwrap_or(0);
        if done.contains(&(run_id.clone(), round)) {
            continue;
        }
        let of_round: Vec<kordlet_types::EntityDoc> = view
            .query(STATUS_INDEX, &[IndexArg::from("pending")])
            .into_iter()
            .chain(view.query(STATUS_INDEX, &[IndexArg::from("accepted")]))
            .chain(view.query(STATUS_INDEX, &[IndexArg::from("declined")]))
            .chain(view.query(STATUS_INDEX, &[IndexArg::from("expired")]))
            .filter(|d| {
                agent_command_run(&d.doc) == Some(run_id.as_str())
                    && agent_command_param(&d.doc, "round")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        == round
            })
            .collect();
        if of_round.iter().any(|d| s(&d.doc, "status") == "pending") {
            continue;
        }
        done.push((run_id.clone(), round));
        let all_accepted = !of_round.is_empty() && of_round.iter().all(|d| s(&d.doc, "status") == "accepted");
        for wait_id in crate::wait::open_approval_waits(view, &run_id) {
            let cmd = if all_accepted {
                crate::wait::Cmd::Clear {
                    wait_id,
                    by: "approval".into(),
                }
            } else {
                crate::wait::Cmd::ToStop {
                    wait_id,
                    summary: "A command the session asked to run was declined or not decided in time; retry the step (it will not get that command) or cancel the run.".into(),
                }
            };
            out.push(Submission::new(
                crate::engine::Command::Wait(cmd),
                crate::engine::Actor::new("system"),
            ));
        }
    }
    out
}

/// Whether `decision` names `argv`: its program, then its words in order among the arguments that are not options
/// (the same rule as the session's classifier, `kordlet_kit::hooks::names_decision`).
fn names_decision(decision: &[String], argv: &[String]) -> bool {
    let Some((prog, words)) = decision.split_first() else {
        return false;
    };
    if argv.first() != Some(prog) {
        return false;
    }
    let mut want = words.iter().peekable();
    for a in argv.iter().skip(1).filter(|a| !a.starts_with('-')) {
        if want.peek() == Some(&a) {
            want.next();
        }
    }
    want.peek().is_none()
}

/// The exact commands the owner approved for run `run_id` of `project`, still usable at `now`: accepted
/// `agent.command` approvals the system requested for that run (subject `permission:<run>:*`) whose argv is plain
/// words named by one of the project's `decisions`. Each is allowed exactly, never as a prefix.
pub fn granted_commands(
    view: &dyn View,
    project: &str,
    run_id: &str,
    decisions: &[Vec<String>],
    now: TsUs,
) -> Vec<Vec<String>> {
    let target = format!("project:{project}");
    let subject = format!("permission:{run_id}:");
    let plain = |a: &str| {
        !a.is_empty()
            && a.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ',' | ':' | '=' | '+' | '@' | '%')
            })
    };
    view.query(STATUS_INDEX, &[IndexArg::from("accepted")])
        .into_iter()
        .filter(|d| {
            let p = d.doc.get("payload");
            p.and_then(|p| p.get("effect_type")).and_then(Value::as_str) == Some(AGENT_COMMAND)
                && s(&d.doc, "requested_by") == "system"
                && s(&d.doc, "subject").starts_with(&subject)
                && agent_command_run(&d.doc) == Some(run_id)
                && p.and_then(|p| p.get("targets"))
                    .and_then(Value::as_array)
                    .is_some_and(|t| t.iter().any(|x| x.as_str() == Some(target.as_str())))
                && usable_until(&d.doc) > now.0
        })
        .filter_map(|d| {
            let argv = d.doc.get("payload")?.get("params")?.get("argv")?.as_array()?.clone();
            argv.iter()
                .map(|a| a.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .filter(|a| !a.is_empty() && a.iter().all(|w| plain(w)) && decisions.iter().any(|d| names_decision(d, a)))
        .collect()
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::approval::{Channel, t3_challenge};
    use crate::engine::{Actor, Command};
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

    struct World {
        view: MemView,
        now: i64,
        entropy: Counter,
    }

    impl World {
        fn run(&mut self, cmd: Cmd) -> Result<crate::Reply, Rejection> {
            let config = Config::default();
            let flags = Flags::none();
            let mut ctx = Ctx {
                view: &self.view,
                now: TsUs(self.now),
                config: &config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            };
            let d = crate::engine::decide(&mut ctx, Submission::new(Command::Approval(cmd), Actor::new("test")))?;
            self.view.apply_events(&d.events);
            Ok(d.reply)
        }
    }

    fn request(subject: &str, payload: Value, tier: Tier) -> Cmd {
        Cmd::Request(Box::new(RequestArgs {
            kind: "effect".into(),
            tier,
            subject: subject.into(),
            payload,
            preview: "please".into(),
            targets: vec![],
            blast_radius: "host".into(),
            requested_by: "agent".into(),
            ttl_s: 3600,
        }))
    }

    fn id_of(r: crate::Reply) -> String {
        match r {
            crate::Reply::Approval(Reply::Requested { id, .. }) => id,
            other => panic!("{other:?}"),
        }
    }

    fn authorize(payload: Value, tier: Tier, attempt: i64) -> Cmd {
        Cmd::Authorize(Box::new(AuthorizeArgs { payload, tier, attempt }))
    }

    fn deploy(head: &str) -> Value {
        json!({"effect_type": "deploy.run", "targets": ["env:staging"], "params": {"head": head}})
    }

    fn world() -> World {
        World {
            view: MemView::new(),
            now: 1_000_000,
            entropy: Counter(0),
        }
    }

    #[test]
    fn a_changed_payload_supersedes_and_only_the_owner_decides() {
        let mut w = world();
        let a = id_of(w.run(request("run:r1", deploy("a"), Tier::T2)).unwrap());
        let again = id_of(w.run(request("run:r1", deploy("a"), Tier::T2)).unwrap());
        assert_eq!(a, again, "the same payload and tier answer the pending approval");
        let b = id_of(w.run(request("run:r1", deploy("b"), Tier::T2)).unwrap());
        assert_eq!(w.view.entity(KIND, &a).unwrap()["status"], "superseded");
        let doc = w.view.entity(KIND, &b).unwrap();
        assert!(
            doc["preview"]
                .as_str()
                .unwrap()
                .starts_with("T2 deploy.run on env:staging")
        );
        assert_eq!(doc["targets"], json!(["env:staging"]), "targets come from the payload");
        for who in [Principal::Agent, Principal::Brain, Principal::Participant] {
            let r = w.run(Cmd::Decide {
                id: b.clone(),
                accepted: true,
                principal: who,
                assertion: None,
            });
            assert!(matches!(r, Err(Rejection::Forbidden(_))), "{who:?}");
        }
        assert!(matches!(
            w.run(request(
                "run:r2",
                json!({"effect_type": "payment.make", "targets": ["bank"]}),
                Tier::T4
            )),
            Err(Rejection::BadRequest(_))
        ));
        assert!(
            matches!(
                w.run(request(
                    "host:lab",
                    json!({"effect_type": "host.reboot", "targets": ["host:lab"]}),
                    Tier::T2
                )),
                Err(Rejection::BadRequest(_))
            ),
            "a host reboot is never below T3"
        );
        assert!(
            matches!(
                w.run(request("run:r3", json!({"effect_type": "deploy.run"}), Tier::T2)),
                Err(Rejection::BadRequest(_))
            ),
            "the payload names its targets"
        );
    }

    #[test]
    fn one_accepted_approval_authorizes_exactly_one_permit_for_its_own_payload() {
        let mut w = world();
        let id = id_of(w.run(request("run:r1", deploy("a"), Tier::T2)).unwrap());
        assert!(
            matches!(w.run(authorize(deploy("a"), Tier::T2, 1)), Err(Rejection::Conflict(_))),
            "pending"
        );
        w.run(Cmd::Decide {
            id: id.clone(),
            accepted: true,
            principal: Principal::Owner(Channel::Cli),
            assertion: None,
        })
        .unwrap();
        assert!(
            matches!(w.run(authorize(deploy("b"), Tier::T2, 1)), Err(Rejection::Conflict(_))),
            "another payload is not covered"
        );
        match w.run(authorize(deploy("a"), Tier::T2, 1)).unwrap() {
            crate::Reply::Approval(Reply::Authorized { source, nonce, .. }) => {
                assert_eq!(
                    source,
                    format!("approval:t2:{id}"),
                    "it names the tier the owner approved at"
                );
                assert_eq!(nonce.len(), 32);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(w.view.entity(KIND, &id).unwrap()["status"], "consumed");
        assert!(
            matches!(w.run(authorize(deploy("a"), Tier::T2, 2)), Err(Rejection::Conflict(_))),
            "the approval is spent"
        );
        assert!(
            matches!(
                w.run(authorize(deploy("a"), Tier::T0, 3)),
                Err(Rejection::BadRequest(_))
            ),
            "no tier below the declared class"
        );
    }

    #[test]
    fn a_participants_accepted_requests_never_offer_a_grant() {
        for (kind, offers) in [("effect", true), (PARTICIPANT_REQUEST, false)] {
            let mut w = world();
            let ask = |w: &mut World, subject: &str| {
                let cmd = Cmd::Request(Box::new(RequestArgs {
                    kind: kind.into(),
                    tier: Tier::T2,
                    subject: subject.into(),
                    payload: deploy(subject),
                    preview: String::new(),
                    targets: vec!["env:staging".into()],
                    blast_radius: "env".into(),
                    requested_by: "someone".into(),
                    ttl_s: 3600,
                }));
                id_of(w.run(cmd).unwrap())
            };
            for subject in ["a", "b"] {
                let id = ask(&mut w, subject);
                w.run(Cmd::Decide {
                    id,
                    accepted: true,
                    principal: Principal::Owner(Channel::Web),
                    assertion: None,
                })
                .unwrap();
            }
            let third = ask(&mut w, "c");
            let doc = w.view.entity(KIND, &third).unwrap();
            assert_eq!(suggests_grant(&w.view, &doc), offers, "{kind}");
        }
    }

    #[test]
    fn a_t3_acceptance_needs_its_own_ceremony_and_lasts_fifteen_minutes() {
        let mut w = world();
        let reboot = |h: &str| json!({"effect_type": "host.reboot", "targets": [h]});
        let x = id_of(w.run(request("host:lab", reboot("host:lab"), Tier::T3)).unwrap());
        let y = id_of(w.run(request("host:other", reboot("host:other"), Tier::T3)).unwrap());
        let hash_y = w.view.entity(KIND, &y).unwrap()["payload_sha256"]
            .as_str()
            .unwrap()
            .to_string();
        let nonce = "c".repeat(16);
        let for_y = AssertionProof {
            challenge: t3_challenge(&y, &hash_y, &nonce),
            nonce,
            started_us: w.now,
        };
        assert!(
            matches!(
                w.run(Cmd::Decide {
                    id: x.clone(),
                    accepted: true,
                    principal: Principal::Owner(Channel::Web),
                    assertion: Some(for_y.clone()),
                }),
                Err(Rejection::BadRequest(_))
            ),
            "an assertion for one approval cannot decide another"
        );
        w.run(Cmd::Decide {
            id: y.clone(),
            accepted: true,
            principal: Principal::Owner(Channel::Web),
            assertion: Some(for_y),
        })
        .unwrap();
        assert!(
            matches!(w.run(Cmd::Expire { id: x.clone() }), Err(Rejection::Conflict(_))),
            "not expired yet"
        );
        w.now += 16 * 60 * 1_000_000;
        assert!(
            matches!(
                w.run(authorize(reboot("host:other"), Tier::T3, 1)),
                Err(Rejection::Conflict(_))
            ),
            "an accepted T3 approval is usable for 15 minutes"
        );
        w.now += 3_600_000_000;
        assert_eq!(due_expiries(&w.view, TsUs(w.now)), std::slice::from_ref(&x));
        w.run(Cmd::Expire { id: x.clone() }).unwrap();
        assert_eq!(w.view.entity(KIND, &x).unwrap()["status"], "expired");
    }

    #[test]
    fn grants_are_owner_only_at_most_t2_bounded_and_journal_each_use() {
        let mut w = world();
        let g = |ceiling: &str, effects: &[&str]| GrantCreated {
            id: String::new(),
            tier_ceiling: ceiling.into(),
            effect_types: effects.iter().map(|e| e.to_string()).collect(),
            targets: vec!["vm:lab/1".into()],
            constraints: Map::new(),
            invariants: vec![],
            rate: 1,
            window_s: 3600,
            expires_at_us: 10_000_000_000,
            by: String::new(),
        };
        let create = |grant: GrantCreated, principal| Cmd::CreateGrant {
            grant: Box::new(grant),
            principal,
        };
        let owner = Principal::Owner(Channel::Web);
        assert!(matches!(
            w.run(create(g("T2", &["vm.start"]), Principal::Brain)),
            Err(Rejection::Forbidden(_))
        ));
        assert!(matches!(
            w.run(create(g("T3", &["vm.start"]), owner)),
            Err(Rejection::BadRequest(_))
        ));
        assert!(matches!(
            w.run(create(g("T2", &["host.reboot"]), owner)),
            Err(Rejection::BadRequest(_))
        ));
        let mut with_invariant = g("T2", &["vm.start"]);
        with_invariant.invariants = vec!["snapshot clean".into()];
        assert!(
            matches!(w.run(create(with_invariant, owner)), Err(Rejection::BadRequest(_))),
            "not enforced yet"
        );
        let mut huge = g("T2", &["vm.start"]);
        huge.window_s = i64::MAX;
        assert!(
            matches!(w.run(create(huge, owner)), Err(Rejection::BadRequest(_))),
            "bounded window"
        );
        let id = match w.run(create(g("T2", &["vm.start"]), owner)).unwrap() {
            crate::Reply::Approval(Reply::Grant { id }) => id,
            other => panic!("{other:?}"),
        };
        let start = json!({"effect_type": "vm.start", "targets": ["vm:lab/1"], "params": {}});
        match w.run(authorize(start.clone(), Tier::T2, 1)).unwrap() {
            crate::Reply::Approval(Reply::Authorized { source, .. }) => assert_eq!(source, format!("grant:{id}")),
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(
                w.run(authorize(start.clone(), Tier::T2, 2)),
                Err(Rejection::Conflict(_))
            ),
            "rate 1/h"
        );
        assert_eq!(
            w.view.entity(GRANT_KIND, &id).unwrap()["uses"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let two = json!({"effect_type": "vm.start", "targets": ["vm:lab/1", "vm:lab/2"], "params": {}});
        w.now += 3_700_000_000;
        assert!(
            matches!(w.run(authorize(two, Tier::T2, 3)), Err(Rejection::Conflict(_))),
            "every target covered"
        );
        w.run(Cmd::RevokeGrant {
            id: id.clone(),
            principal: owner,
        })
        .unwrap();
        assert!(
            matches!(w.run(authorize(start, Tier::T2, 4)), Err(Rejection::Conflict(_))),
            "revoked"
        );
    }

    #[test]
    fn the_fold_ignores_a_transition_its_state_does_not_permit() {
        let mut doc = EntityDoc {
            kind: KIND,
            id: "ap".into(),
            rev: 0,
            status: None,
            doc: json!({"status": "consumed"}),
        };
        apply(
            &mut doc,
            &ApprovalEvent::Decided(ApprovalDecided {
                id: "ap".into(),
                accepted: true,
                channel: "web".into(),
                by: "owner".into(),
                assertion: false,
                at_us: 1,
            }),
        );
        assert_eq!(
            doc.doc["status"], "consumed",
            "a consumed approval never turns accepted again"
        );
    }
}
