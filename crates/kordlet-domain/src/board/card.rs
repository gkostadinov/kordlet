//! Card create and update, the public card shape and the board listing (`swarmhub/board.py`).
//!
//! Every card document is handled as a JSON object ([`Doc`]): v1 keeps a card in one `board_cards.data` row with
//! fields no type here names (`created_by`, `approved_plan_task`, `external_reported_at`, ...), and a decision that
//! changes a card writes only the keys it changed ([`json_put`]), so everything else round-trips untouched.
//!
//! A card's Trash state (`task_lifecycle:<id>`) is applied on every read, as v1's `_raw` does
//! ([`crate::board::trash::apply_lifecycle`]).
//!
//! What the board cannot know from a [`View`] arrives in [`PublicInputs`], computed by the owners (attention,
//! follow-up actions, retry advice) or read from the journal's events by the facade (first action times, the
//! acknowledged cancellations), as `Run::public_v1` does for the run.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use kordlet_types::link::{
    COMPUTER_USE_KEY, COMPUTER_USE_PENDING_KEY, COMPUTER_USE_REQUEST_KEY, ComputerUseLevel, ComputerUseRequest,
};
use kordlet_types::{EntityKind, IdemReceipt, NewEvent, TsUs, new_id, rfc3339, sha256};
use serde_json::{Map, Value, json};

use crate::board::completion::{self, Live, Seams};
use crate::board::{deps, lanes, trash};
use crate::config::{Config, effective_project, effective_projects};
use crate::engine::{Ctx, Decision, IdemRecord, Rejection, VolatileOp, on_top};
use crate::entities::card as card_entity;
use crate::entities::run::truthy;
use crate::reply::Reply;
use crate::view::{Overlay, View, fields_set, v1_event};

/// A document as v1 keeps it: a JSON object.
pub type Doc = Map<String, Value>;

/// v1 `LANES` (`board.py:13`).
pub const LANES: [&str; 6] = ["backlog", "plan", "implement", "test", "review", "done"];

/// v1 `COMPLETION_ACTIONS` (`board.py:14`): the rank of each terminal action. A card may never gain rank.
pub const COMPLETION_ACTIONS: [(&str, u8); 3] = [("verify", 0), ("merge", 1), ("deploy", 2)];

/// The text of a card whose manager is the original agent hub session (`hub_intake.EXTERNAL_REASON`).
pub const EXTERNAL_REASON: &str = "Managed by the original Agent Hub session. Update or finish the task there; Kordlet observes it without launching duplicate work.";
/// The text of a card made from imported conversation history (`session_history.HISTORY_REASON`).
pub const HISTORY_REASON: &str =
    "Imported conversation history is read-only. Ask a follow-up or create a separate task for new work.";

/// The setting that lists the projects the owner deleted (`projects._ARCHIVED`).
pub const ARCHIVED_PROJECTS: &str = "archived_projects";

/// The volatile key of the tick's per-card throttle stamp (v1's `_auto_checked`), in microseconds.
pub const AUTO_CHECKED: &str = "auto_checked";

fn bad<T>(message: &str) -> Result<T, Rejection> {
    Err(Rejection::BadRequest(message.to_string()))
}

// --- small helpers shared by the board modules --------------------------------------------------------------------

/// The JSON object of a value; the empty object for anything else.
pub(crate) fn doc_of(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A string field.
pub(crate) fn text<'a>(doc: &'a Doc, key: &str) -> Option<&'a str> {
    doc.get(key).and_then(Value::as_str)
}

/// Python truthiness of a field; a missing key is false.
pub(crate) fn truthy_at(doc: &Doc, key: &str) -> bool {
    doc.get(key).is_some_and(truthy)
}

/// An object field, or the empty object (v1's `x.get("k", {})` on a value that holds an object).
pub(crate) fn map_at<'a>(doc: &'a Doc, key: &str) -> Option<&'a Doc> {
    doc.get(key).and_then(Value::as_object)
}

/// Walks nested objects.
pub(crate) fn path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(value, |at, key| at.get(*key))
}

/// A field of the object at `key`, with v1's `doc.get(key, {}).get(inner)`.
pub(crate) fn inner<'a>(doc: &'a Doc, key: &str, field: &str) -> Option<&'a Value> {
    map_at(doc, key).and_then(|m| m.get(field))
}

/// `value is True`.
pub(crate) fn is_true(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)))
}

/// Python's `str.strip`.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// `text[:limit]` by characters.
pub(crate) fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// The first line of `text` as Python's `splitlines()[0]`.
fn first_line(text: &str) -> &str {
    let end = text
        .find(|c: char| {
            matches!(
                c,
                '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
            )
        })
        .unwrap_or(text.len());
    &text[..end]
}

// --- titles (AUTO-TITLE-01) ---------------------------------------------------------------------------------------

/// AUTO-TITLE-01: the card field that says where its title came from: [`TITLE_OWNER`] (given when the card was made,
/// or edited since), [`TITLE_DERIVED`] (the placeholder made from its description) or [`TITLE_PLAN`] (named by its
/// accepted plan). A card without the field (one made before it existed) counts as the owner's.
pub const TITLE_SOURCE: &str = "title_source";
/// The title the owner (or whoever made the card) gave it, or edited: never renamed.
pub const TITLE_OWNER: &str = "owner";
/// The placeholder made from the description when the card was made without a title.
pub const TITLE_DERIVED: &str = "derived";
/// The title the card's accepted plan gave it; a later plan may rename it again.
pub const TITLE_PLAN: &str = "plan";
/// The longest placeholder title, its "…" included.
pub const DERIVED_TITLE_MAX: usize = 70;
/// The longest title a plan gives its card.
pub const PLAN_TITLE_MAX: usize = 60;

/// Whether the card's plan may name it: its title is the placeholder or an earlier plan's.
pub fn renamed_by_plan(card: &Doc) -> bool {
    matches!(text(card, TITLE_SOURCE), Some(TITLE_DERIVED | TITLE_PLAN))
}

/// AUTO-TITLE-01: the placeholder title of a card made without one: the first sentence of its description (of its
/// first line that says something, as v1's title was the first line), with markdown markers and extra whitespace
/// taken out, at most [`DERIVED_TITLE_MAX`] characters, cut at a word with "…" when it is longer. Never empty.
pub fn derived_title(description: &str) -> String {
    let sentence = first_sentence(&first_plain_line(description));
    let title = word_clip(&sentence, DERIVED_TITLE_MAX, true);
    if !title.is_empty() {
        return title;
    }
    let plain = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = word_clip(&plain, DERIVED_TITLE_MAX, true);
    if title.is_empty() {
        "New task".to_string()
    } else {
        title
    }
}

/// AUTO-TITLE-01: the card title a plan's `title` gives, in plain words: whitespace collapsed, markdown markers and a
/// trailing period taken out, at most [`PLAN_TITLE_MAX`] characters cut at a word. `None` when the plan gave none.
pub fn plan_title(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?;
    let plain = inline_plain(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    let plain = plain.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let title = word_clip(plain, PLAN_TITLE_MAX, false);
    (!title.is_empty()).then_some(title)
}

/// The first line of a markdown text that says something, as plain words: fenced code and lines of markers only are
/// skipped, as v1's title took the first line.
fn first_plain_line(text: &str) -> String {
    let mut fenced = false;
    let breaks = |c: char| {
        matches!(
            c,
            '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    for line in text.split(breaks) {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let plain = inline_plain(block_marker(line))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !plain.is_empty() {
            return plain;
        }
    }
    String::new()
}

/// A line without its block markers: headings, quotes, list bullets and numbers, task boxes.
fn block_marker(line: &str) -> &str {
    let mut rest = line;
    loop {
        let before = rest;
        if let Some(stripped) = rest.strip_prefix('>') {
            rest = stripped.trim_start();
        }
        let hashes = rest.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && rest[hashes..].starts_with([' ', '\t']) {
            rest = rest[hashes..].trim_start();
        }
        for bullet in ["- ", "* ", "+ "] {
            if let Some(stripped) = rest.strip_prefix(bullet) {
                rest = stripped.trim_start();
            }
        }
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if (1..=9).contains(&digits) && (rest[digits..].starts_with(". ") || rest[digits..].starts_with(") ")) {
            rest = rest[digits + 2..].trim_start();
        }
        for box_ in ["[ ] ", "[x] ", "[X] "] {
            if let Some(stripped) = rest.strip_prefix(box_) {
                rest = stripped.trim_start();
            }
        }
        if rest == before {
            return rest;
        }
    }
}

/// Text without its inline markdown: a link or an image becomes its text, and emphasis, code and strike-through
/// markers go (an underscore inside a word, as in `snake_case`, stays).
fn inline_plain(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // `[text](target)` and `![alt](target)` keep their text.
        if c == '[' || (c == '!' && chars.get(i + 1) == Some(&'[')) {
            let open = if c == '!' { i + 1 } else { i };
            if let Some(close) = chars[open..].iter().position(|ch| *ch == ']').map(|p| open + p)
                && chars.get(close + 1) == Some(&'(')
                && let Some(end) = chars[close + 1..]
                    .iter()
                    .position(|ch| *ch == ')')
                    .map(|p| close + 1 + p)
            {
                out.extend(&chars[open + 1..close]);
                i = end + 1;
                continue;
            }
        }
        // `<https://...>` keeps its address.
        if c == '<'
            && chars[i + 1..].starts_with(&['h', 't', 't', 'p'])
            && let Some(end) = chars[i..].iter().position(|ch| *ch == '>').map(|p| i + p)
        {
            out.extend(&chars[i + 1..end]);
            i = end + 1;
            continue;
        }
        let prev = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1).copied();
        let edge = |ch: Option<char>| ch.is_none_or(|ch| ch.is_whitespace() || ch.is_ascii_punctuation());
        match c {
            '*' | '`' => {}
            '~' if next == Some('~') || prev == Some('~') => {}
            '_' if edge(prev) || edge(next) => {}
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// The first sentence of plain text, without the period that ends it (a question or an exclamation keeps its mark),
/// and without a trailing colon, semicolon or comma.
fn first_sentence(text: &str) -> String {
    const ABBREVIATIONS: [&str; 6] = ["e.g", "i.e", "vs", "cf", "etc", "approx"];
    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    for (i, c) in chars.iter().enumerate() {
        let closes = matches!(c, '。' | '！' | '？')
            || (matches!(c, '.' | '!' | '?') && chars.get(i + 1).is_none_or(|n| n.is_whitespace()));
        if !closes {
            continue;
        }
        if *c == '.' {
            let word: String = chars[..i]
                .iter()
                .rev()
                .take_while(|ch| !ch.is_whitespace())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if ABBREVIATIONS.contains(&word.to_lowercase().as_str()) {
                continue;
            }
            end = i;
        } else {
            end = i + 1;
        }
        break;
    }
    let sentence: String = chars[..end].iter().collect();
    sentence
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | ';' | ',' | '.'))
        .to_string()
}

/// `text` trimmed, at most `max` characters: a longer one is cut at the last whole word that fits (a word longer than
/// half of it is cut where it must be), with "…" at the end when `ellipsis` (counted in `max`).
fn word_clip(text: &str, max: usize, ellipsis: bool) -> String {
    let text = text.trim();
    if char_len(text) <= max {
        return text.to_string();
    }
    let room = max.saturating_sub(usize::from(ellipsis));
    let head: String = text.chars().take(room).collect();
    let whole_word = text.chars().nth(room).is_some_and(char::is_whitespace);
    let cut = match head.rfind(char::is_whitespace) {
        _ if whole_word => head.as_str(),
        Some(at) if char_len(&head[..at]) * 2 >= room => &head[..at],
        _ => head.as_str(),
    };
    let cut = cut.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '(' | '—'));
    if ellipsis { format!("{cut}…") } else { cut.to_string() }
}

/// AUTO-TITLE-01: names the card after its accepted plan, when its title is the placeholder or an earlier plan's: the
/// card takes `title` and [`TITLE_PLAN`], and `card.retitled` records the change on the run's timeline. An owner's
/// title (or a card without [`TITLE_SOURCE`]) is never renamed, and the same title changes nothing.
pub(crate) fn retitle_from_plan(
    work: &mut Work<'_, '_>,
    card_id: &str,
    run_id: &str,
    title: &str,
) -> Result<(), Rejection> {
    let mut card = work.raw(card_id)?;
    if !renamed_by_plan(&card) {
        return Ok(());
    }
    let from = text(&card, "title").unwrap_or_default().to_string();
    if from == title {
        return Ok(());
    }
    card.insert("title".to_string(), json!(title));
    card.insert(TITLE_SOURCE.to_string(), json!(TITLE_PLAN));
    work.put_card(card);
    work.push(Some(event(
        "card.retitled",
        json!({"card_id": card_id, "from": from, "to": title, "source": TITLE_PLAN}),
        Some(run_id),
    )));
    Ok(())
}

/// v1 `identifier` (`config.py:27-30`): `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
pub fn identifier(value: &str, name: &str) -> Result<(), Rejection> {
    let mut chars = value.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && value.len() <= 96
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if ok { Ok(()) } else { bad(&format!("Invalid {name}")) }
}

/// v1 `branch_name` (`github_api.py:21-28`): the git ref rules the trusted target branch must meet.
pub fn branch_name(value: &str) -> Result<String, Rejection> {
    let invalid = || bad("Invalid target branch");
    let len = char_len(value);
    if !(1..=240).contains(&len)
        || value.starts_with(['-', '/', '.'])
        || value.ends_with(['/', '.'])
        || value.ends_with(".lock")
    {
        return invalid();
    }
    if value
        .chars()
        .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c))
        || value.contains("..")
        || value.contains("@{")
        || value.contains("//")
        || value == "@"
    {
        return invalid();
    }
    if value
        .split('/')
        .any(|part| part.starts_with('.') || part.ends_with(".lock"))
    {
        return invalid();
    }
    Ok(value.to_string())
}

/// `branch_name` of a JSON value: anything but a string is invalid.
pub(crate) fn branch_value(value: &Value) -> Result<String, Rejection> {
    match value.as_str() {
        Some(text) => branch_name(text),
        None => bad("Invalid target branch"),
    }
}

/// `re.fullmatch(r"[0-9a-f]{40}", text)`.
pub(crate) fn is_commit(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// v1's `now()` as text.
pub(crate) fn now_text(now: TsUs) -> String {
    rfc3339(now)
}

/// The allowed harnesses of a project policy, with v1's default.
pub(crate) fn allowed_harnesses(project: &Value) -> Vec<String> {
    match project.get("allowed_harnesses") {
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => vec!["codex".to_string(), "claude".to_string()],
    }
}

/// v1 `self.c.project(id)`: the effective policy, as the JSON object v1 reads.
pub(crate) fn project_policy(view: &dyn View, config: &Config, id: &str) -> Result<Doc, Rejection> {
    effective_project(view, config, id).map(|p| doc_of(p.to_v1()))
}

/// What an empty target branch means in a project that merges (v1 `board.py:496`): the default merge branch, which
/// for an owner-managed project is one of the branches its publishing worker was privately granted
/// (`projects::apply_publication`), else the repository's default branch. `None` for a project that does not merge.
/// A new card takes it and the project's public view shows it; an edit that clears the target leaves it empty, and
/// such a card is published to its own branch with a pull request instead (EMPTY-TARGET-PR-01).
pub fn default_target_branch(project: &Doc) -> Option<Value> {
    if !(project.get("merge_enabled").is_some_and(truthy) || project.get("auto_merge").is_some_and(truthy)) {
        return None;
    }
    project
        .get("default_target_branch")
        .or_else(|| project.get("default_branch"))
        .filter(|v| truthy(v))
        .cloned()
}

/// v1 `completion_action(project)` (`board.py:17-22`): trusted project policy only.
pub fn completion_action(project: &Doc) -> Result<&'static str, Rejection> {
    let default = if project.get("auto_deploy").is_some_and(truthy) {
        "deploy"
    } else {
        "merge"
    };
    let action = match project.get("completion_action") {
        None => Some(default),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    COMPLETION_ACTIONS
        .iter()
        .find(|(name, _)| Some(*name) == action)
        .map(|(name, _)| *name)
        .ok_or_else(|| Rejection::BadRequest("completion_action must be verify, merge or deploy".to_string()))
}

/// The rank of a card's terminal action; v1's `COMPLETION_ACTIONS[action]` raises `KeyError` for an unknown one.
pub(crate) fn action_rank(action: Option<&Value>) -> Result<u8, Rejection> {
    let name = match action {
        None => "merge",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(Rejection::NotFound),
    };
    COMPLETION_ACTIONS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, rank)| *rank)
        .ok_or(Rejection::NotFound)
}

/// The field change that turns `before` into `after` (v1's `store.put` of the mutated dict).
pub(crate) fn json_put(kind: EntityKind, id: &str, before: Option<&Doc>, after: &Doc) -> Option<NewEvent> {
    let empty = Map::new();
    let old = before.unwrap_or(&empty);
    let set: Map<String, Value> = after
        .iter()
        .filter(|(key, value)| old.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let unset: Vec<String> = old.keys().filter(|key| !after.contains_key(*key)).cloned().collect();
    if set.is_empty() && unset.is_empty() {
        return None;
    }
    Some(fields_set(kind, id, set, unset))
}

/// A v1 event of a kind this crate knows.
pub(crate) fn event(kind: &str, data: Value, run_id: Option<&str>) -> NewEvent {
    v1_event(kind, doc_of(data), run_id).unwrap_or_else(|| unreachable!("{kind} is a v1 event kind"))
}

/// Python's `json.dumps(value, sort_keys=True)`: sorted keys, `", "` and `": "` separators, ASCII only.
pub(crate) fn py_dumps(value: &Value) -> String {
    fn go(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            // `repr(float)` and `int`: `1e+16`, `1e-05`, `0.5`, `3`, as Python writes them.
            Value::Number(n) => out.push_str(&crate::plan::py::number(n)),
            Value::String(s) => string(s, out),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    go(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, key) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    string(key, out);
                    out.push_str(": ");
                    go(&map[key], out);
                }
                out.push('}');
            }
        }
    }
    fn string(text: &str, out: &mut String) {
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        let _ = write!(out, "\\u{unit:04x}");
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    let mut out = String::new();
    go(value, &mut out);
    out
}

// --- the decision under construction ------------------------------------------------------------------------------

/// A decision being built across several of v1's steps: the events so far, and the view as they leave it.
///
/// v1 mutates rows in place and a later statement reads what an earlier one wrote; a later step here runs on the
/// view with the earlier steps' events folded in ([`on_top`]).
pub(crate) struct Work<'a, 'b> {
    pub ctx: &'a mut Ctx<'b>,
    pub d: Decision,
}

impl<'a, 'b> Work<'a, 'b> {
    pub fn new(ctx: &'a mut Ctx<'b>) -> Self {
        Work {
            ctx,
            d: Decision::empty(),
        }
    }

    /// The view with this decision's events folded in.
    pub fn view(&self) -> Overlay<'b> {
        let mut overlay = Overlay::new(self.ctx.view);
        overlay.apply_events(&self.d.events);
        overlay
    }

    pub fn now(&self) -> TsUs {
        self.ctx.now
    }

    pub fn push(&mut self, event: Option<NewEvent>) {
        self.d.events.extend(event);
    }

    pub fn extend(&mut self, events: Vec<NewEvent>) {
        self.d.events.extend(events);
    }

    /// Runs `f` (a seam of another module) on the view as this decision leaves it.
    pub fn seam<R>(&mut self, f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
        on_top(self.ctx, &self.d.events, f)
    }

    /// Adds a seam's whole decision (its events, timers, outbox, lease and volatile work) after this one's; its
    /// reply is dropped, because the board answers with the card.
    pub fn absorb(&mut self, decision: Decision) {
        let reply = std::mem::replace(&mut self.d.reply, Reply::Empty);
        self.d.merge(decision);
        self.d.reply = reply;
    }

    pub fn run(&self, id: &str) -> Option<Doc> {
        self.view().run(id).map(|r| doc_of(r.to_v1()))
    }

    pub fn steps_of_run(&self, run_id: &str) -> Vec<Doc> {
        self.view()
            .steps_of_run(run_id)
            .into_iter()
            .map(|s| doc_of(s.to_v1()))
            .collect()
    }

    /// v1 `_raw(card_id)`: the card with its Trash state applied.
    pub fn raw(&self, card_id: &str) -> Result<Doc, Rejection> {
        raw_in(&self.view(), card_id)
    }

    /// v1 `_put(card)`: writes the card (Trash state applied, `updated_at` now).
    pub fn put_card(&mut self, after: Doc) {
        let view = self.view();
        let event = card_put(&view, self.ctx.now, after);
        self.d.events.extend(event);
    }

    /// v1 `store.put("runs", run)`: writes the run's changes.
    pub fn put_run(&mut self, after: &Doc) {
        let Some(id) = text(after, "id").map(str::to_string) else {
            return;
        };
        let before = self.run(&id);
        self.push(json_put(crate::entities::run::KIND, &id, before.as_ref(), after));
    }

    /// v1 `store.put("jobs", job)`.
    pub fn put_step(&mut self, after: &Doc) {
        let Some(id) = text(after, "id").map(str::to_string) else {
            return;
        };
        let before = self.view().step(&id).map(|s| doc_of(s.to_v1()));
        self.push(json_put(crate::entities::step::KIND, &id, before.as_ref(), after));
    }

    /// v1 `store.set_setting(key, value)`.
    pub fn set_setting(&mut self, key: &str, value: Value) {
        self.d.events.push(crate::entities::settings::put(key, value));
    }

    /// v1's `self._auto_checked.pop(card_id, None)`.
    pub fn clear_auto_checked(&mut self, card_id: &str) {
        self.d.volatile.push(VolatileOp {
            kind: card_entity::KIND,
            id: card_id.to_string(),
            key: AUTO_CHECKED.to_string(),
            value: None,
        });
    }

    pub fn finish(self) -> Decision {
        self.d
    }
}

/// v1 `BoardManager._raw(card_id)` on a view: the card with its Trash state applied; `NotFound` for a card that does
/// not exist (v1's `KeyError`).
///
/// Acknowledged cancellations. v1 derives `deletion` from the journal's `job.cancel_acknowledged` events, which a
/// [`View`] does not carry. A decider (this function, [`card_put`] and [`public_pure_on`]) therefore derives it with
/// none acknowledged: `deletion.status` is `cancellation_requested` with every active job id until the next write
/// after the acknowledgements, where v1 would say `hidden` or `restored`. The reply of a decider and the stored
/// derived keys (`deletion`, `deleted_at`, `restored_at`, `restore_paused`) are right in everything else, and the
/// settings `task_lifecycle:<id>` stay the source of truth. A read that must show acknowledgements, the card API of
/// P1-18 above all, calls [`public`] with [`PublicInputs::acked`] and re-derives the key (a test pins this).
pub fn raw_in(view: &dyn View, card_id: &str) -> Result<Doc, Rejection> {
    identifier(card_id, "card id")?;
    let card = view.card(card_id).ok_or(Rejection::NotFound)?;
    let mut doc = doc_of(card.to_v1());
    trash::apply_lifecycle(view, &mut doc, &BTreeSet::new());
    Ok(doc)
}

/// v1 `BoardManager._put(card)` on a view: the event that stores `after`, with its Trash state applied and `updated_at`
/// now; `None` when nothing changed. The derived Trash keys are stored as of this write, with no cancellation
/// acknowledged (see [`raw_in`]).
pub fn card_put(view: &dyn View, now: TsUs, mut after: Doc) -> Option<NewEvent> {
    let id = text(&after, "id")?.to_string();
    trash::apply_lifecycle(view, &mut after, &BTreeSet::new());
    after.insert("updated_at".to_string(), Value::String(now_text(now)));
    let before = view.card(&id).map(|c| doc_of(c.to_v1()));
    json_put(card_entity::KIND, &id, before.as_ref(), &after)
}

// --- agent assignment ---------------------------------------------------------------------------------------------

/// v1 `BoardManager._assignee` (`board.py:441-456`): the validated agent assignment of a card.
pub fn assignee(view: &dyn View, config: &Config, project: &str, value: Option<&Value>) -> Result<Value, Rejection> {
    let settings = project_policy(view, config, project)?;
    let planner = settings
        .get("planner_harness")
        .cloned()
        .unwrap_or_else(|| Value::String("codex".to_string()));
    let value = match value {
        Some(v) if truthy(v) => v.clone(),
        _ => json!({"harness": planner}),
    };
    let invalid = || bad("Invalid card agent assignment");
    let Some(object) = value.as_object() else {
        return invalid();
    };
    if object.keys().any(|key| key != "harness" && key != "worker_id") {
        return invalid();
    }
    let harness = object.get("harness").cloned().unwrap_or(planner);
    let allowed = allowed_harnesses(&Value::Object(settings));
    let Some(harness) = harness.as_str().filter(|h| allowed.iter().any(|a| a == h)) else {
        return bad("Card agent is not allowed for this project");
    };
    let mut result = Map::new();
    result.insert("harness".to_string(), Value::String(harness.to_string()));
    if let Some(worker_id) = object.get("worker_id").filter(|v| truthy(v)) {
        let Some(worker_id) = worker_id.as_str() else {
            return bad("Invalid assigned worker");
        };
        identifier(worker_id, "assigned worker")?;
        if let Some(worker) = view.worker(worker_id) {
            let worker = doc_of(worker.to_v1());
            let lists = |key: &str, wanted: &str| map_list(&worker, key).iter().any(|v| v.as_str() == Some(wanted));
            if !lists("projects", project) || !lists("harnesses", harness) {
                return bad("Assigned worker does not support this project and agent");
            }
        }
        result.insert("worker_id".to_string(), Value::String(worker_id.to_string()));
    }
    Ok(Value::Object(result))
}

fn map_list<'a>(doc: &'a Doc, key: &str) -> &'a [Value] {
    doc.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

// --- create -------------------------------------------------------------------------------------------------------

/// v1 `BoardManager.create_card` (`board.py:458-529`). The card is stored first, then, when it should start, moved
/// to Plan as a second step, as v1 does in two transactions: a refused start keeps the card and answers the
/// refusal after the commit.
pub fn create(
    ctx: &mut Ctx<'_>,
    body: &Map<String, Value>,
    actor: &str,
    terminal_permissions: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    create_with(&Live, ctx, body, actor, terminal_permissions)
}

pub(crate) fn create_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    body: &Doc,
    actor: &str,
    terminal_permissions: &Doc,
) -> Result<Decision, Rejection> {
    let projects = effective_projects(ctx.view, ctx.config);
    let project_id = match body.get("project").filter(|v| truthy(v)) {
        Some(value) => Some(value.clone()),
        None => match ctx.config.get("default_project").filter(|v| truthy(v)) {
            Some(value) => Some(value.clone()),
            None if projects.len() == 1 => projects.keys().next().map(|k| Value::String(k.clone())),
            None => None,
        },
    };
    let Some(project) = project_id.as_ref().and_then(Value::as_str).map(str::to_string) else {
        return bad("Project is not enrolled");
    };
    let settings = project_policy(ctx.view, ctx.config, &project)?;
    if map_at_setting(ctx.view, ARCHIVED_PROJECTS, &project) {
        return bad("This project is deleted; restore it from Trash first");
    }
    let description = match body
        .get("description")
        .or_else(|| body.get("idea"))
        .or_else(|| body.get("title"))
    {
        None => Some(""),
        Some(value) => value.as_str(),
    };
    let description = match description {
        Some(text) if (1..=20000).contains(&char_len(py_strip(text))) => text,
        _ => return bad("Describe the task in 1–20000 characters"),
    };
    let description = py_strip(description).to_string();
    // AUTO-TITLE-01: a card made without a title gets a placeholder from its description, which its plan may rename;
    // the request's identity keeps v1's title (the description's first line), so a retried request is the same one.
    let owner_title = body.get("title").filter(|v| truthy(v));
    let title_source = if owner_title.is_some() {
        TITLE_OWNER
    } else {
        TITLE_DERIVED
    };
    let title = match owner_title {
        Some(value) => value.clone(),
        None => Value::String(clip(first_line(&description), 120)),
    };
    let title = match title.as_str() {
        Some(text) if (1..=240).contains(&char_len(py_strip(text))) => py_strip(text).to_string(),
        _ => return bad("Card title must contain 1–240 characters"),
    };
    if !description.starts_with(&title) && char_len(&description) + char_len(&title) + 2 > 20000 {
        return bad("Combined task title and description exceed 20000 characters");
    }
    let lane = match body.get("lane") {
        None => "backlog",
        Some(Value::String(s)) if s == "backlog" || s == "plan" => s.as_str(),
        Some(_) => return bad("New cards start in Backlog or Plan"),
    };
    let bool_of = |key: &str, default: bool, message: &str| -> Result<bool, Rejection> {
        match body.get(key) {
            None => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => bad(message),
        }
    };
    let autopilot = bool_of("autopilot", true, "autopilot must be boolean")?;
    let start_immediately = bool_of("start_immediately", true, "start_immediately must be boolean")?;
    // v1 `body.get("ci_autofix", settings.get("ci_autofix", True))`: the card's own value wins, then the project's,
    // and whichever is there must be a boolean, a project's too.
    let ci_autofix = match body.get("ci_autofix").or_else(|| settings.get("ci_autofix")) {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return bad("ci_autofix must be boolean"),
    };
    let external = body.get("external_plan").filter(|v| !v.is_null());
    if settings.get("history_only").is_some_and(truthy) && (autopilot || lane != "backlog" || external.is_some()) {
        return bad("Imported projects accept manual To do drafts until source and verification checks are connected");
    }
    let action = completion_action(&settings)?;
    let base_commit = body.get("base_commit").cloned().unwrap_or(Value::Null);
    if let Some(plan) = external {
        let Some(plan) = plan.as_object().filter(|_| is_commit(Some(&base_commit))) else {
            return bad("External card plans require a valid base commit and plan");
        };
        seams.validate_plan(plan, &allowed_harnesses(&Value::Object(settings.clone())))?;
    }
    let target = match body.get("target_branch").filter(|v| truthy(v)) {
        Some(value) => Some(value.clone()),
        None => default_target_branch(&settings),
    };
    let target = match target {
        Some(value) => Some(branch_value(&value)?),
        None => None,
    };
    let request_id = match body.get("idempotency_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if (1..=160).contains(&char_len(s)) => Some(s.clone()),
        Some(_) => return bad("Invalid card idempotency key"),
    };
    let mut fields = vec![
        json!(project),
        json!(title),
        json!(description),
        body.get("assignee").cloned().unwrap_or(Value::Null),
        target.clone().map_or(Value::Null, Value::String),
        json!(autopilot),
        json!(start_immediately),
        json!(lane),
        external.cloned().unwrap_or(Value::Null),
        base_commit.clone(),
    ];
    // Preserve pre-upgrade request identities when the caller did not send the new optional policy.
    if body.contains_key("ci_autofix") {
        fields.push(json!({"ci_autofix": ci_autofix}));
    }
    // `WorkflowTemplates`: a card on a template other than `code-change`; absent, the card and its digest are v1's.
    let workflow = crate::workflow::engine::checked(ctx, body.get(crate::workflow::engine::TEMPLATE_FIELD))?;
    if workflow.is_some() && external.is_some() {
        return bad("A workflow template card takes no external plan");
    }
    if let Some(id) = &workflow {
        fields.push(json!({"template": id}));
    }
    // COMPUTER-USE-REQUEST-01: what the new card asks for (the owner's in force at once, anyone else's pending the
    // owner's approval); absent, the request and its digest are as before.
    let computer_use = match body.get("computer_use") {
        None | Some(Value::Null) => None,
        Some(value) => Some(ComputerUseRequest::parse(value).map_err(Rejection::BadRequest)?),
    };
    if let Some(request) = &computer_use {
        fields.push(json!({"computer_use": request.to_json()}));
    }
    // IDEAS-01: the publish mode, auto-merge of an idea's pull request and subagents the card asks for, checked as a
    // draft's are; absent, the request and its digest are as before.
    let policy = Value::Object(settings.clone());
    let asked_mode = crate::brainstorm::card_publish_mode(&policy, body)?;
    for key in ["publish_mode", "pr_auto_merge", "subagents"] {
        if let Some(value) = body.get(key) {
            fields.push(json!({key: value}));
        }
    }
    // v1 `body.get("_terminal_permissions", {"merge": True, "deploy": True})`: an internal caller without the key gets
    // both. R5 (flag `R5TerminalPermissionDefault`): it gets neither.
    let permissions = if terminal_permissions.is_empty() {
        let allowed = !ctx.flags.on(kordlet_types::Flag::R5TerminalPermissionDefault);
        json!({"merge": allowed, "deploy": allowed})
    } else {
        Value::Object(terminal_permissions.clone())
    };
    let idea = idea_of_one(
        &policy,
        asked_mode,
        workflow.is_some(),
        permissions.get("merge") == Some(&Value::Bool(true)),
    )?;
    let digest = sha256(py_dumps(&Value::Array(fields)).as_bytes()).to_vec();
    let digest_hex = hex::encode(&digest);
    // This controller's receipt, else v1's row of it (a card v1 created before a flip, or one created here before a
    // handback and a later flip).
    let prior = request_id.as_ref().and_then(|key| {
        ctx.view
            .idem(BOARD_SUBMISSIONS, key)
            .map(|p| (p.digest == digest, p.response))
            .or_else(|| {
                crate::view::v1_receipt(ctx.view, BOARD_SUBMISSIONS, "card_id", key)
                    .map(|r| (r.digest_hex == digest_hex, r.response))
            })
    });
    if let Some((same, card_id)) = prior {
        if !same {
            return Err(Rejection::Conflict(
                "Card idempotency key was used for a different task".to_string(),
            ));
        }
        let card = raw_in(ctx.view, &card_id)?;
        return Ok(Decision::reply(Reply::V1(Value::Object(public_pure(ctx, card)?))));
    }
    let now = now_text(ctx.now);
    let card_id = new_id("card", ctx.now, ctx.entropy);
    let mut card = Map::new();
    let mut put = |key: &str, value: Value| {
        card.insert(key.to_string(), value);
    };
    put("id", json!(card_id));
    put("project", json!(project));
    if title_source == TITLE_DERIVED {
        put("title", json!(derived_title(&description)));
    } else {
        put("title", json!(title));
    }
    put(TITLE_SOURCE, json!(title_source));
    put("description", json!(description));
    put("lane", json!("backlog"));
    put(
        "assignee",
        assignee(ctx.view, ctx.config, &project, body.get("assignee"))?,
    );
    put("target_branch", target.map_or(Value::Null, Value::String));
    put(
        "assignment_explicit",
        json!(body.get("assignee").is_some_and(|v| !v.is_null())),
    );
    // IDEAS-01: `verify` asked for publishes nothing (a card may always lose rank).
    let action = if asked_mode == Some(crate::ideas::VERIFY) {
        "verify"
    } else {
        action
    };
    // IDEAS-01: in an idea_branch project a card published on its own merges into its target by itself only when its
    // own `pr_auto_merge` says so (else the project's), and otherwise waits for the owner's merge
    // (`ideas::card_auto_merge`). Only the owner turns that on for a card.
    let own_auto_merge = match body.get("pr_auto_merge") {
        Some(flag) if !idea && crate::ideas::project_mode(&policy) == crate::ideas::IDEA_MODE => {
            let owner = matches!(actor, crate::command::system::OWNER_ACTOR | OWNER_V1_ACTOR);
            if flag == &Value::Bool(true) && !owner {
                return bad("Only the owner can turn on auto-merge for a card published on its own");
            }
            Some(flag.clone())
        }
        _ => None,
    };
    put("completion_action", json!(action));
    if let Some(flag) = own_auto_merge {
        put("pr_auto_merge", flag);
    }
    put("autopilot", json!(autopilot));
    put("ci_autofix", json!(ci_autofix));
    put("run_id", Value::Null);
    put("revision", json!(0));
    put("created_at", json!(now));
    put("updated_at", json!(now));
    put("created_by", json!(clip(actor, 120)));
    put("terminal_permissions", permissions);
    if let Some(plan) = external {
        put("external_plan", plan.clone());
        put("base_commit", base_commit);
    }
    if let Some(id) = workflow {
        put(crate::workflow::engine::TEMPLATE_FIELD, json!(id));
    }
    if let Some(flag) = body.get("subagents") {
        put("subagents", flag.clone());
    }
    let mut work = Work::new(ctx);
    if idea {
        // IDEAS-01: a card made on its own in the idea mode is an idea of one: its draft holds the idea as a plan's
        // does, and the card lands in the idea branch like a card of a plan.
        let owner = matches!(actor, crate::command::system::OWNER_ACTOR | OWNER_V1_ACTOR);
        let made = work.seam(|c| crate::brainstorm::card_idea(c, &policy, &card, body, actor, owner))?;
        let branch = crate::ideas::idea_of(&made.draft)
            .and_then(|i| i.get("branch"))
            .cloned()
            .unwrap_or(Value::Null);
        card.insert("target_branch".to_string(), branch);
        card.insert("completion_action".to_string(), json!("merge"));
        card.insert(
            crate::ideas::IDEA_ID_KEY.to_string(),
            made.draft.get("id").cloned().unwrap_or(Value::Null),
        );
        work.put_card(card);
        work.extend(made.events);
        work.absorb(made.approval);
    } else {
        work.put_card(card);
    }
    work.d.events.push(event(
        "card.created",
        json!({"card_id": card_id, "project": project}),
        None,
    ));
    if let Some(key) = request_id {
        // v1's `INSERT INTO board_submissions`, kept as v1's row so the handback mirror carries the key.
        work.d.events.push(crate::view::v1_receipt_event(
            BOARD_SUBMISSIONS,
            "id",
            "card_id",
            &key,
            &card_id,
            &digest_hex,
        ));
        work.d.idem = Some(IdemRecord {
            scope: BOARD_SUBMISSIONS.to_string(),
            key,
            receipt: IdemReceipt {
                digest,
                response: card_id.clone(),
                expires: None,
            },
        });
    }
    if let Some(request) = &computer_use {
        apply_computer_use(&mut work, &card_id, request, actor)?;
    }
    if start_immediately && (autopilot || lane == "plan") {
        // v1 moves the stored card to Plan in a second call; a refusal there keeps the card.
        let moved = work.seam(|c| {
            lanes::move_card_with(
                seams,
                c,
                &card_id,
                &json!({"lane": "plan"}).as_object().cloned().unwrap_or_default(),
            )
        });
        match moved {
            Ok(decision) => {
                let reply = decision.reply.clone();
                work.absorb(decision);
                work.d.reply = reply;
                return Ok(work.finish());
            }
            Err(rejection) => {
                work.d.reply = Reply::RejectedAfterCommit(rejection);
                return Ok(work.finish());
            }
        }
    }
    let card = work.raw(&card_id)?;
    let shown = public_pure_on(&work.view(), work.ctx.config, work.ctx.now, card)?;
    work.d.reply = Reply::V1(Value::Object(shown));
    Ok(work.finish())
}

/// The actor the owner's hub routes submit as (the v2 routes' is [`crate::command::system::OWNER_ACTOR`]).
const OWNER_V1_ACTOR: &str = "operator";

/// IDEAS-01: whether a new card is an idea of one: its publish mode (the body's, else the project's) is
/// `idea_branch`, the project merges, the card is on no workflow template and its creator may merge. A body that asks
/// for `idea_branch` when the card cannot be one is refused; a project default that cannot apply leaves the card a
/// card that publishes on its own, as before.
fn idea_of_one(policy: &Value, asked: Option<&str>, templated: bool, may_merge: bool) -> Result<bool, Rejection> {
    let mode = asked.unwrap_or_else(|| crate::ideas::default_publish_mode(policy));
    if mode != crate::ideas::IDEA_MODE {
        return Ok(false);
    }
    let fits = crate::ideas::can_merge(policy) && !templated && may_merge;
    match asked {
        None => Ok(fits),
        Some(_) if templated => bad("A workflow template card cannot be an idea; choose per_card or verify"),
        Some(_) if !may_merge => {
            bad("This card's creator may not merge, so it cannot be an idea; choose per_card or verify")
        }
        Some(_) => Ok(fits),
    }
}

/// The idempotency scope of v1's `board_submissions` table.
pub const BOARD_SUBMISSIONS: &str = "board_submissions";

/// Whether a setting that holds an object has `key`.
pub(crate) fn map_at_setting(view: &dyn View, setting: &str, key: &str) -> bool {
    matches!(view.setting(setting), Some(Value::Object(map)) if map.contains_key(key))
}

// --- cards from a brainstorm --------------------------------------------------------------------------------------

/// IDEAS-01: how much of a run's 20,000-character idea a card's title, description and contracts may fill.
const CONTRACTS_ROOM: usize = 19_900;

/// v1 `BoardManager._commit_brainstorm` (`board.py:98-128`): one backlog card for each task of an approved plan.
///
/// `draft` is the brainstorm draft and `plan` its plan as the brainstorm module validated it
/// (`brainstorm.validate_plan`): `{summary, tasks: [{id, title, prompt, depends_on, acceptance_criteria}]}`. The
/// caller holds the owner's commit and answers with the draft; no card starts here. The reply is
/// `{"cards": [...]}`, the stored cards. A card is never given a terminal action the committer may not use.
///
/// IDEAS-01: a draft that carries an `idea` (the brainstorm module adds it in idea mode) makes cards of that idea:
/// each targets the idea branch, merges into it (`completion_action` `merge`, whatever the committer's own merge
/// permission, which `terminal_permissions` still records) and carries `idea_id` = the draft id. A plan's `contracts`
/// go into every card's `approved_plan_task` and, under "Contracts:", its description.
pub fn commit_brainstorm(
    ctx: &mut Ctx<'_>,
    draft: &Map<String, Value>,
    plan: &Map<String, Value>,
    context: &crate::command::run::ActionContext,
) -> Result<Decision, Rejection> {
    let project_id = text(draft, "project").unwrap_or_default().to_string();
    let project = project_policy(ctx.view, ctx.config, &project_id)?;
    if project.get("history_only").is_some_and(truthy) && truthy_at(draft, "autopilot") {
        return bad("Connect source and checks before automatic work");
    }
    let idea = crate::ideas::idea_of(draft);
    let mut action = completion_action(&project)?;
    if action == "deploy" && !context.deploy {
        action = if context.merge { "merge" } else { "verify" };
    }
    if action == "merge" && !context.merge {
        action = "verify";
    }
    if idea.is_some() {
        action = "merge";
    }
    let contracts = plan
        .get("contracts")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty());
    let target = match idea.and_then(|i| i.get("branch")).filter(|v| truthy(v)) {
        Some(branch) => Some(branch.clone()),
        None => match draft.get("target_branch").filter(|v| truthy(v)) {
            Some(value) => Some(value.clone()),
            None if project.get("merge_enabled").is_some_and(truthy) => project
                .get("default_target_branch")
                .or_else(|| project.get("default_branch"))
                .filter(|v| truthy(v))
                .cloned(),
            None => None,
        },
    };
    let target = match target {
        Some(value) => Value::String(branch_value(&value)?),
        None => Value::Null,
    };
    let tasks: Vec<Doc> = plan
        .get("tasks")
        .and_then(Value::as_array)
        .map(|list| list.iter().cloned().map(doc_of).collect())
        .unwrap_or_default();
    let mut ids: Vec<(String, String)> = Vec::new();
    for task in &tasks {
        ids.push((
            text(task, "id").unwrap_or_default().to_string(),
            new_id("card", ctx.now, ctx.entropy),
        ));
    }
    let harness = draft.get("brain_harness").cloned().unwrap_or(Value::Null);
    let ci_autofix = draft
        .get("ci_autofix")
        .cloned()
        .unwrap_or_else(|| project.get("ci_autofix").cloned().unwrap_or(json!(true)));
    let assignee = assignee(ctx.view, ctx.config, &project_id, Some(&json!({"harness": harness})))?;
    let now = now_text(ctx.now);
    // `PlanDedupe`: every card is checked against the open and recently landed cards on its target before it is
    // created, at the head the main brain's read-only checkout read, with what the brain said it searched.
    let dedupe = ctx
        .flags
        .on(kordlet_types::Flag::PlanDedupe)
        .then(|| brainstorm_search(ctx.view, draft));
    // The draft's files, by reference: every card of the plan holds them (pinned), so they stay the cards' after the
    // draft is deleted. No byte is copied.
    let inherited = crate::brainstorm::inherited_attachments(draft, &now);
    let mut work = Work::new(ctx);
    let mut cards: Vec<Value> = Vec::new();
    for (task, (_, card_id)) in tasks.iter().zip(&ids) {
        let mut description = text(task, "prompt").unwrap_or_default().to_string();
        let criteria: Vec<&str> = task
            .get("acceptance_criteria")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !criteria.is_empty() {
            description.push_str("\n\nAcceptance criteria:\n");
            description.push_str(&criteria.iter().map(|c| format!("- {c}")).collect::<Vec<_>>().join("\n"));
        }
        let mut approved = task.clone();
        if let Some(contracts) = contracts {
            // The card's run takes its title and description as its idea, at most 20,000 characters: the contracts
            // shown are clipped to fit, and the approved task keeps them whole.
            let title = task.get("title").and_then(Value::as_str).unwrap_or_default();
            let room = CONTRACTS_ROOM.saturating_sub(title.chars().count() + description.chars().count());
            description.push_str("\n\nContracts:\n");
            description.push_str(&clip(contracts, room));
            approved.insert("contracts".to_string(), json!(contracts));
        }
        let depends_on: Vec<&str> = task
            .get("depends_on")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|dep| ids.iter().find(|(id, _)| id == dep).map(|(_, card)| card.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        let mut card = doc_of(json!({
            "id": card_id, "project": project_id, "title": task.get("title").cloned().unwrap_or(Value::Null),
            "description": description, "lane": "backlog", "assignee": assignee,
            "assignment_explicit": false, "target_branch": target, "completion_action": action,
            "autopilot": draft.get("autopilot").cloned().unwrap_or(Value::Null), "ci_autofix": ci_autofix,
            "run_id": null, "revision": 0, "created_at": now, "updated_at": now,
            "created_by": clip(&context.actor, 120),
            "terminal_permissions": {"merge": context.merge, "deploy": context.deploy},
            "origin": {"source": "brainstorm", "draft_id": draft.get("id").cloned().unwrap_or(Value::Null),
                "task_id": task.get("id").cloned().unwrap_or(Value::Null),
                "revision": draft.get("revision").cloned().unwrap_or(Value::Null)},
            "approved_plan_task": Value::Object(approved), "depends_on_cards": depends_on,
        }));
        if idea.is_some() {
            card.insert(
                crate::ideas::IDEA_ID_KEY.to_string(),
                draft.get("id").cloned().unwrap_or(Value::Null),
            );
        }
        if !inherited.is_empty() {
            card.insert("attachments".to_string(), Value::Array(inherited.clone()));
        }
        if let Some((head, searched)) = &dedupe {
            // Against the cards already made in this commit too: two tasks of one plan can repeat each other.
            let seen = work.view();
            crate::dedupe::hold_if_duplicate(
                &seen,
                &mut card,
                head.as_deref().map_err(|r| *r),
                searched.clone(),
                work.ctx.now,
            );
        }
        work.put_card(card.clone());
        cards.push(Value::Object(card));
        work.d.events.push(event(
            "card.created",
            json!({"card_id": card_id, "project": project_id, "brainstorm_id": draft.get("id").cloned().unwrap_or(Value::Null)}),
            None,
        ));
    }
    work.d.reply = Reply::V1(json!({"cards": cards}));
    Ok(work.finish())
}

/// `PlanDedupe`: the head a brainstorm's plan was made at (its run's base commit, which the read-only rounds never
/// move) and what the main brain said it searched (its last reply, clipped).
/// When the brainstorm's run is gone, or never recorded its base, the head is unknown and the reason says why.
fn brainstorm_search(view: &dyn View, draft: &Map<String, Value>) -> (Result<String, &'static str>, Vec<String>) {
    let head = match text(draft, "brain_run_id")
        .filter(|id| !id.is_empty())
        .and_then(|id| view.run(id))
    {
        None => Err("the brainstorm's run is missing, so the head its plan was made at is unknown"),
        Some(run) => run
            .base_commit
            .get()
            .filter(|b| !b.is_empty())
            .cloned()
            .ok_or("the brainstorm's run recorded no base commit"),
    };
    let said = draft
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|m| {
            m.iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        })
        .and_then(|m| m.get("text").and_then(Value::as_str))
        .map(|t| format!("main brain: {}", clip(t, 500)))
        .into_iter()
        .collect();
    (head, said)
}

/// v1 `BoardManager.card` (`board.py:382-384`): one card as the API shows it.
pub fn card(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    card_id: &str,
    inputs: &PublicInputs,
) -> Result<Doc, Rejection> {
    public(view, config, now, raw_in(view, card_id)?, inputs)
}

// --- update -------------------------------------------------------------------------------------------------------

/// v1 `BoardManager.update_card` (`board.py:531-573`).
pub fn update(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    const ALLOWED: [&str; 6] = [
        "title",
        "description",
        "assignee",
        "target_branch",
        "autopilot",
        "ci_autofix",
    ];
    if body.keys().any(|key| !ALLOWED.contains(&key.as_str())) {
        return bad("Unsupported card fields");
    }
    let mut card = raw_in(ctx.view, card_id)?;
    if truthy_at(&card, "deleted_at") || truthy_at(&card, "restore_paused") {
        return bad("Restore and explicitly restart the task before editing it");
    }
    if truthy_at(&card, "managed_externally") {
        return bad(EXTERNAL_REASON);
    }
    let project = text(&card, "project").unwrap_or_default().to_string();
    let policy = project_policy(ctx.view, ctx.config, &project)?;
    if policy.get("history_only").is_some_and(truthy) && body.get("autopilot").is_some_and(truthy) {
        return bad("Connect source and verification checks before enabling automatic work");
    }
    // `PlanDedupe`: a card held as a likely duplicate leaves the hold only by the owner's move to Plan (start anyway),
    // which also gives it back its autopilot; switching autopilot on would let the board tick start it instead.
    if text(&card, "lane") == Some(crate::dedupe::HELD_LANE) && body.get("autopilot").is_some_and(truthy) {
        return bad(crate::dedupe::HELD_AUTOPILOT);
    }
    let run_id = text(&card, "run_id").filter(|id| !id.is_empty()).map(str::to_string);
    let active = run_id.as_deref().is_some_and(|id| holding_step(ctx.view, id));
    if body.keys().any(|key| key != "autopilot" && key != "ci_autofix") && active {
        return bad("Wait for active card work before changing its assignment or scope");
    }
    if text(&card, "lane") == Some("done") {
        return bad("Completed cards are immutable; create a follow-up card");
    }
    if (body.contains_key("title") || body.contains_key("description")) && truthy_at(&card, "run_id") {
        return bad("Move the card to Backlog before changing its task scope");
    }
    let title_before = card.get("title").cloned();
    for (key, limit) in [("title", 240usize), ("description", 20000)] {
        if let Some(value) = body.get(key) {
            match value.as_str() {
                Some(text) if (1..=limit).contains(&char_len(py_strip(text))) => {
                    card.insert(key.to_string(), json!(py_strip(text)));
                }
                _ => return bad(&format!("Invalid card {key}")),
            }
        }
    }
    // AUTO-TITLE-01: a title the owner changed is theirs, which no plan renames; a form sending the card's title back
    // unchanged keeps where it came from.
    if body.contains_key("title") && card.get("title") != title_before.as_ref() {
        card.insert(TITLE_SOURCE.to_string(), json!(TITLE_OWNER));
    }
    if let Some(value) = body.get("assignee") {
        card.insert(
            "assignee".to_string(),
            assignee(ctx.view, ctx.config, &project, Some(value))?,
        );
        card.insert("assignment_explicit".to_string(), json!(true));
    }
    if let Some(value) = body.get("target_branch") {
        // EMPTY-TARGET-PR-01: cleared, the target stays empty, and Done publishes the verified work to the card's own
        // branch with a pull request into the branch it started from, merging nothing (`lanes::merge`).
        let target = match Some(value).filter(|v| truthy(v)) {
            Some(branch) => json!(branch_value(branch)?),
            None => Value::Null,
        };
        card.insert("target_branch".to_string(), target);
    }
    if let Some(value) = body.get("autopilot") {
        let Value::Bool(flag) = value else {
            return bad("autopilot must be boolean");
        };
        card.insert("autopilot".to_string(), json!(flag));
    }
    if let Some(value) = body.get("ci_autofix") {
        let Value::Bool(flag) = value else {
            return bad("ci_autofix must be boolean");
        };
        card.insert("ci_autofix".to_string(), json!(flag));
    }
    let mut work = Work::new(ctx);
    work.clear_auto_checked(card_id);
    if let Some(run_id) = run_id {
        let mut run = work.run(&run_id).ok_or(Rejection::NotFound)?;
        run.insert(
            "assignee".to_string(),
            card.get("assignee").cloned().unwrap_or(Value::Null),
        );
        run.insert(
            "autopilot".to_string(),
            card.get("autopilot").cloned().unwrap_or(Value::Null),
        );
        run.insert(
            "target_branch".to_string(),
            card.get("target_branch").cloned().unwrap_or(Value::Null),
        );
        run.insert(
            "ci_autofix".to_string(),
            card.get("ci_autofix").cloned().unwrap_or(json!(true)),
        );
        work.put_run(&run);
    }
    work.put_card(card);
    let shown = work.raw(card_id)?;
    let shown = public_pure_on(&work.view(), work.ctx.config, work.ctx.now, shown)?;
    work.d.reply = Reply::V1(Value::Object(shown));
    Ok(work.finish())
}

// --- attachments --------------------------------------------------------------------------------------------------

/// The most files one card holds, inherited and uploaded: the bound of a draft's uploads.
pub const MAX_CARD_ATTACHMENTS: usize = 100;

/// The refusal of every attachment action on a card in Trash.
pub const CARD_IN_TRASH: &str = "This card is in Trash; restore it first";

/// The setting that records an owner's attachment action under its idempotency key.
fn attachment_receipt_key(card_id: &str, body: &Doc, required: bool) -> Result<Option<String>, Rejection> {
    let key = match body.get("idempotency_key") {
        None | Some(Value::Null) if !required => return Ok(None),
        Some(Value::String(k)) if (1..=160).contains(&k.chars().count()) && !k.chars().any(|c| (c as u32) < 32) => k,
        _ => return bad("Invalid attachment idempotency key"),
    };
    let digest = sha256(format!("{card_id}\0{key}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Some(format!("card_attachment_request:{hex}")))
}

/// A receipt recorded before: `Some(true)` when it records this same request, `Some(false)` for another one.
fn prior_receipt(view: &dyn View, key: Option<&str>, request: &Value) -> Result<bool, Rejection> {
    match key.and_then(|k| view.setting(k)).filter(truthy) {
        None => Ok(false),
        Some(previous) if previous == *request => Ok(true),
        Some(_) => Err(Rejection::Conflict(
            "Attachment key was used for another request".to_string(),
        )),
    }
}

/// The card an attachment action changes: it exists and is not in Trash.
fn attachable(view: &dyn View, card_id: &str) -> Result<Doc, Rejection> {
    let card = raw_in(view, card_id)?;
    if truthy_at(&card, "deleted_at") {
        return Err(Rejection::Conflict(CARD_IN_TRASH.to_string()));
    }
    Ok(card)
}

/// A card's `attachments` list.
pub fn attachments_of(card: &Doc) -> Vec<Value> {
    card.get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// What the routes answer for one of a card's files: the recorded details ([`crate::brainstorm::attachment_view`])
/// with the card, and how the card holds it (`pinned`, `source`, `added_at`, the `draft_id` it came from).
pub fn attachment_entry_view(view: &dyn View, card_id: &str, entry: &Value) -> Value {
    let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
    let doc = view
        .entity(crate::brainstorm::ATTACHMENT_KIND, id)
        .unwrap_or_else(|| entry.clone());
    let mut out = match crate::brainstorm::attachment_view(&doc) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("card_id".to_string(), json!(card_id));
    for key in ["pinned", "source", "added_at", "draft_id"] {
        if let Some(value) = entry.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(out)
}

/// The owner's upload to a card, whose bytes the facade already stored after checking them: `facts` holds `name`,
/// `type`, `size`, `sha256` and `uploader` (checked again, as a draft's upload is) and may hold an
/// `idempotency_key`, under which the same file sent again answers the attachment it made. The new file is pinned,
/// unless `facts` holds `"pinned": false` (a file the steer composer uploads for one steer).
pub fn attach(ctx: &mut Ctx<'_>, card_id: &str, facts: &Map<String, Value>) -> Result<Decision, Rejection> {
    identifier(card_id, "card id")?;
    let key = attachment_receipt_key(card_id, facts, false)?;
    let sha = facts.get("sha256").cloned().unwrap_or(Value::Null);
    if let Some(Value::Object(previous)) = key.as_deref().and_then(|k| ctx.view.setting(k)) {
        let same = previous.get("action") == Some(&json!("attach"))
            && previous.get("card_id") == Some(&json!(card_id))
            && previous.get("sha256") == Some(&sha);
        if !same {
            return Err(Rejection::Conflict(
                "Attachment key was used for another request".to_string(),
            ));
        }
        let id = previous.get("attachment_id").cloned().unwrap_or(Value::Null);
        let card = raw_in(ctx.view, card_id)?;
        let entry = attachments_of(&card)
            .into_iter()
            .find(|e| e.get("id") == Some(&id))
            .or_else(|| {
                ctx.view
                    .entity(crate::brainstorm::ATTACHMENT_KIND, id.as_str().unwrap_or_default())
            })
            .ok_or(Rejection::NotFound)?;
        return Ok(Decision::reply(Reply::V1(attachment_entry_view(
            ctx.view, card_id, &entry,
        ))));
    }
    let mut card = attachable(ctx.view, card_id)?;
    let mut entries = attachments_of(&card);
    if entries.len() >= MAX_CARD_ATTACHMENTS {
        return Err(Rejection::Conflict(
            "This card reached its file limit; remove a file first".to_string(),
        ));
    }
    let project = text(&card, "project").unwrap_or_default().to_string();
    let (id, doc) = crate::brainstorm::new_attachment(ctx, facts, ("card_id", card_id), &project)?;
    let mut entry = crate::brainstorm::card_attachment_entry(
        &Value::Object(doc.clone()),
        crate::brainstorm::SOURCE_CARD,
        None,
        &now_text(ctx.now),
    );
    // A steer's file (the steer composer's upload): kept in the card's history, given to no later stage unless the
    // owner pins it (owner decision `steer_attachment_lifetime = steer_only`).
    if facts.get("pinned") == Some(&Value::Bool(false))
        && let Value::Object(map) = &mut entry
    {
        map.insert("pinned".to_string(), json!(false));
    }
    entries.push(entry.clone());
    card.insert("attachments".to_string(), Value::Array(entries));
    let mut work = Work::new(ctx);
    work.push(Some(fields_set(crate::brainstorm::ATTACHMENT_KIND, &id, doc, vec![])));
    work.put_card(card);
    if let Some(key) = key {
        work.set_setting(
            &key,
            json!({"action": "attach", "card_id": card_id, "sha256": sha, "attachment_id": id}),
        );
    }
    work.d.reply = Reply::V1(attachment_entry_view(&work.view(), card_id, &entry));
    Ok(work.finish())
}

/// The files a steer of `step` names (`raw`, the steer body's `attachments`): at most
/// [`attachment::MAX_PER_STEER`] distinct ids, each a file the card of the step's run holds now, as references bound
/// to their checksums (`id`, `name`, `type`, `kind`, `size`, `sha256`). No list, `null` or an empty list is none. A
/// file of another card or project is not the card's, so it is refused as an unknown one is.
///
/// [`attachment::MAX_PER_STEER`]: kordlet_types::api::common::attachment::MAX_PER_STEER
pub fn steer_attachments(view: &dyn View, step: &Doc, raw: Option<&Value>) -> Result<Vec<Value>, Rejection> {
    use kordlet_types::api::common::attachment;
    let ids = match raw {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return bad("Steer attachments must be a list of attachment ids"),
    };
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if ids.len() > attachment::MAX_PER_STEER {
        return bad(&format!(
            "A steer can carry at most {} attachments",
            attachment::MAX_PER_STEER
        ));
    }
    let card = text(step, "run_id")
        .and_then(|run_id| view.run(run_id))
        .and_then(|run| run.to_v1().get("card_id").and_then(Value::as_str).map(str::to_string))
        .filter(|id| !id.is_empty())
        .and_then(|id| view.card(&id))
        .and_then(|card| card.to_v1().as_object().cloned());
    let held = card.as_ref().map(attachments_of).unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(id) = id.as_str() else {
            return bad("Steer attachments must be a list of attachment ids");
        };
        let shown = clip(id, 80);
        if !attachment::is_attachment_id(id) {
            return bad(&format!("Attachment {shown} is not a file of this card"));
        }
        if !seen.insert(id) {
            return bad(&format!("Attachment {shown} is listed twice"));
        }
        let Some(entry) = held.iter().find(|e| e.get("id").and_then(Value::as_str) == Some(id)) else {
            return bad(&format!("Attachment {shown} is not a file of this card"));
        };
        let doc = view.entity(crate::brainstorm::ATTACHMENT_KIND, id);
        let project = card.as_ref().and_then(|c| text(c, "project"));
        if doc.as_ref().and_then(|d| d.get("project")).and_then(Value::as_str) != project {
            return bad(&format!("Attachment {shown} is not a file of this card"));
        }
        out.push(crate::brainstorm::attachment_reference(doc.as_ref().unwrap_or(entry)));
    }
    Ok(out)
}

/// The owner pins (every stage job of the card receives it) or unpins (it stays in the card's history only) one of
/// the card's files: `{pinned, idempotency_key}`. Answers the card.
pub fn pin_attachment(
    ctx: &mut Ctx<'_>,
    card_id: &str,
    attachment_id: &str,
    body: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    let exact = body.len() == 2 && body.contains_key("idempotency_key");
    let Some(pinned) = body.get("pinned").and_then(Value::as_bool).filter(|_| exact) else {
        return bad("Pinning requires pinned (true or false) and idempotency_key");
    };
    let request = json!({"action": if pinned { "pin" } else { "unpin" }, "card_id": card_id,
        "attachment_id": attachment_id});
    edit_attachment(ctx, card_id, attachment_id, body, &request, |entries, index| {
        if let Some(Value::Object(entry)) = entries.get_mut(index) {
            entry.insert("pinned".to_string(), json!(pinned));
        }
    })
}

/// The owner removes one of the card's files from the card: no stage job receives it again. Its record, its bytes
/// and the events that added and changed it are kept. `{idempotency_key}`. Answers the card.
pub fn remove_attachment(
    ctx: &mut Ctx<'_>,
    card_id: &str,
    attachment_id: &str,
    body: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    if body.len() != 1 || !body.contains_key("idempotency_key") {
        return bad("Removing an attachment requires only an idempotency_key");
    }
    let request = json!({"action": "remove", "card_id": card_id, "attachment_id": attachment_id});
    edit_attachment(ctx, card_id, attachment_id, body, &request, |entries, index| {
        entries.remove(index);
    })
}

fn edit_attachment(
    ctx: &mut Ctx<'_>,
    card_id: &str,
    attachment_id: &str,
    body: &Doc,
    request: &Value,
    change: impl FnOnce(&mut Vec<Value>, usize),
) -> Result<Decision, Rejection> {
    identifier(card_id, "card id")?;
    let key = attachment_receipt_key(card_id, body, true)?;
    let mut work = Work::new(ctx);
    if !prior_receipt(&work.view(), key.as_deref(), request)? {
        if !kordlet_types::api::common::attachment::is_attachment_id(attachment_id) {
            return Err(Rejection::NotFound);
        }
        let mut card = attachable(&work.view(), card_id)?;
        let mut entries = attachments_of(&card);
        let index = entries
            .iter()
            .position(|e| e.get("id").and_then(Value::as_str) == Some(attachment_id))
            .ok_or(Rejection::NotFound)?;
        change(&mut entries, index);
        card.insert("attachments".to_string(), Value::Array(entries));
        work.put_card(card);
        if let Some(key) = key {
            work.set_setting(&key, request.clone());
        }
    }
    let shown = public_pure_on(&work.view(), work.ctx.config, work.ctx.now, work.raw(card_id)?)?;
    work.d.reply = Reply::V1(Value::Object(shown));
    Ok(work.finish())
}

// --- the public card ----------------------------------------------------------------------------------------------

/// One recorded first action of a run (`worker.session.started` or `worker.command.started`), oldest first.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunAction {
    pub created_at: String,
    pub job_id: Option<String>,
    pub worker_id: Option<String>,
}

/// What a card's public shape needs beyond the view.
///
/// `retry`, `followup_actions` and `attention` are computed by their owners (`operator::retry_advice`, the
/// follow-up actions of publication, the attention table); when `None` the key is left out. `acked` and `actions`
/// come from the journal's events, which a `View` does not carry.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PublicInputs {
    /// The job ids of `job.cancel_acknowledged` events (Trash: which cancellations a worker confirmed). A decider's
    /// reply and the stored card are derived with none (see [`raw_in`]); a caller that reads the journal passes the
    /// ids here to get `deletion` as v1 shows it.
    pub acked: BTreeSet<String>,
    /// The first-action events of the card's run, in event order.
    pub actions: Vec<RunAction>,
    pub retry: Option<Value>,
    pub followup_actions: Option<Value>,
    pub attention: Option<Value>,
}

/// v1 `_public(card)` (`board.py:263-380`) for a decider's reply: everything a view can derive.
pub(crate) fn public_pure(ctx: &Ctx<'_>, card: Doc) -> Result<Doc, Rejection> {
    public_pure_on(ctx.view, ctx.config, ctx.now, card)
}

pub(crate) fn public_pure_on(view: &dyn View, config: &Config, now: TsUs, card: Doc) -> Result<Doc, Rejection> {
    public(view, config, now, card, &PublicInputs::default())
}

/// v1 `BoardManager._public` (`board.py:263-380`): the card as the API shows it.
///
/// Not ported here: v1's `followups.refresh_actions(c, run["id"])` and `followups.actions(...)`
/// (`followups.py:159-345`), which `_public` runs on every read of a card with a run (`board.py:296-300`). No work
/// package's port list names those lines. The natural owner is P1-07 (`publication/followups.rs`), so the
/// orchestrator should assign them there, or to P1-09 with the follow-up messages.
/// - `refresh_actions` writes, so its owner makes it a reaction: when a follow-up run reaches a status, the parent's
///   message `action.status` and the parent run's `publication` field follow it.
/// - `actions` is what [`PublicInputs::followup_actions`] carries: the facade (P1-18) computes it with its owner's
///   function and passes it in.
///
/// Until both are wired, a card read shows the message and publication fields as last written, and
/// `followup_actions` is left out. P1-12's parity sweep must check both.
pub fn public(view: &dyn View, config: &Config, now: TsUs, card: Doc, inputs: &PublicInputs) -> Result<Doc, Rejection> {
    let mut card = card;
    trash::apply_lifecycle(view, &mut card, &inputs.acked);
    let project_id = text(&card, "project").unwrap_or_default().to_string();
    let project = project_policy(view, config, &project_id)?;
    // COMPUTER-USE-REQUEST-01: what the card asks for, what waits and what its sessions declined, always present.
    let computer_use = computer_use_public(view, Some((config, now)), &card);
    card.insert("computer_use".to_string(), computer_use);
    // IDEAS-01: the card's idea in short (`idea_id` is the card's own key).
    if let Some(summary) = crate::ideas::card_summary(view, &card) {
        card.insert("idea".to_string(), summary);
    }
    card.entry("completion_action".to_string())
        .or_insert_with(|| json!("merge"));
    card.entry("ci_autofix".to_string())
        .or_insert_with(|| project.get("ci_autofix").cloned().unwrap_or(json!(true)));
    let deleted = truthy_at(&card, "deleted_at");
    if deleted || truthy_at(&card, "restore_paused") {
        let reason = if deleted {
            "This task is in Trash. Restore it before requesting work."
        } else {
            "Restored paused. Restart this card explicitly to create new work."
        };
        let external = truthy_at(&card, "managed_externally");
        let blocked: Map<String, Value> = LANES
            .iter()
            .filter(|lane| **lane != "plan" || deleted)
            .map(|lane| (lane.to_string(), json!(reason)))
            .collect();
        let unavailable = json!({"available": false, "reason": reason});
        card.insert("autopilot".to_string(), json!(false));
        card.insert("queued_for_auto".to_string(), json!(false));
        card.insert(
            "available_transitions".to_string(),
            if deleted || external {
                json!([])
            } else {
                json!(["plan"])
            },
        );
        card.insert("transition_blocked".to_string(), Value::Object(blocked));
        card.insert(
            "followup_actions".to_string(),
            json!({"task": unavailable.clone(), "merge": unavailable.clone()}),
        );
        card.insert("retry".to_string(), unavailable);
        card.insert("active_jobs".to_string(), json!([]));
        card.insert("mutation_blocked".to_string(), json!(reason));
        card.insert(
            "status".to_string(),
            json!(if deleted { "deleted" } else { "restored_paused" }),
        );
        if let Some(followup) = card.get("followup").filter(|v| truthy(v)).cloned() {
            let mut followup = doc_of(followup);
            followup.insert("available".to_string(), json!(false));
            followup.insert("reason".to_string(), json!(reason));
            card.insert("followup".to_string(), Value::Object(followup));
        }
        return Ok(card);
    }
    if truthy_at(&card, "managed_externally") {
        return Ok(public_external(view, card));
    }
    Ok(public_working(view, config, card, &project, inputs))
}

fn public_external(view: &dyn View, mut card: Doc) -> Doc {
    let id = text(&card, "id").unwrap_or_default().to_string();
    let project = text(&card, "project").unwrap_or_default().to_string();
    if let Some(Value::Object(followup)) = view.setting(&format!("history_followup:{id}"))
        && let Some(discussion) = followup
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|run_id| !run_id.is_empty())
            .and_then(|run_id| view.run(run_id))
    {
        let discussion = doc_of(discussion.to_v1());
        if text(&discussion, "kind") == Some("session_history")
            && text(&discussion, "project") == Some(project.as_str())
            && text(&discussion, "source_card_id") == Some(id.as_str())
        {
            card.insert("followup".to_string(), Value::Object(followup));
        }
    }
    let reason = if inner(&card, "origin", "source").and_then(Value::as_str) == Some("session_history") {
        HISTORY_REASON
    } else {
        EXTERNAL_REASON
    };
    let blocked: Map<String, Value> = LANES.iter().map(|lane| (lane.to_string(), json!(reason))).collect();
    card.insert("read_only".to_string(), json!(true));
    card.insert("autopilot".to_string(), json!(false));
    card.insert("queued_for_auto".to_string(), json!(false));
    card.insert("run_id".to_string(), Value::Null);
    card.insert("available_transitions".to_string(), json!([]));
    card.insert("mutation_blocked".to_string(), json!(reason));
    card.insert("transition_blocked".to_string(), Value::Object(blocked));
    card.insert("active_jobs".to_string(), json!([]));
    for key in [
        "dispatch_at",
        "first_action_at",
        "current_stage_dispatched_at",
        "current_stage_started_at",
        "started_at",
    ] {
        card.insert(key.to_string(), Value::Null);
    }
    card
}

/// The `status` that [`public`] gives a card whose Trash state is applied, when it is simply its run's status and can
/// be told without building the card: the card is not in Trash, not restored paused, not managed externally, has a
/// run, and has no dependency check (`public_working` checks dependencies only for a card without a run, or one that
/// depends on cards and is not Done). The text is `""` for a status that is not a string, as `text` reads it. `None`
/// when only the built card tells. The project policy is not read: where it refuses, `public` refuses whatever the
/// status.
pub(crate) fn plain_status(view: &dyn View, card: &Doc) -> Option<String> {
    if truthy_at(card, "deleted_at") || truthy_at(card, "restore_paused") || truthy_at(card, "managed_externally") {
        return None;
    }
    if truthy_at(card, "depends_on_cards") && text(card, "lane").unwrap_or_default() != "done" {
        return None;
    }
    let run = text(card, "run_id")
        .filter(|id| !id.is_empty())
        .and_then(|id| view.run(id))?;
    let run = doc_of(run.to_v1());
    Some(match run.get("status") {
        None => "idle".to_string(),
        Some(status) => status.as_str().unwrap_or_default().to_string(),
    })
}

fn public_working(view: &dyn View, config: &Config, mut card: Doc, project: &Doc, inputs: &PublicInputs) -> Doc {
    card.entry("completion_action".to_string())
        .or_insert_with(|| json!("merge"));
    let run = text(&card, "run_id")
        .filter(|id| !id.is_empty())
        .and_then(|id| view.run(id))
        .map(|r| doc_of(r.to_v1()));
    let status = run
        .as_ref()
        .map_or(json!("idle"), |r| r.get("status").cloned().unwrap_or(json!("idle")));
    card.insert("status".to_string(), status);
    let queued_for_auto = truthy_at(&card, "autopilot") && run.is_none();
    card.insert("queued_for_auto".to_string(), json!(queued_for_auto));
    if queued_for_auto {
        card.insert("status".to_string(), json!("queued"));
    }
    card.insert(
        "summary".to_string(),
        run.as_ref()
            .map_or(json!(""), |r| r.get("summary").cloned().unwrap_or(json!(""))),
    );
    card.insert(
        "source_context".to_string(),
        match run.as_ref().and_then(|r| r.get("source_context")).filter(|v| truthy(v)) {
            Some(context) => context.clone(),
            None => Value::Null,
        },
    );
    if let Some(run) = &run {
        if let Some(actions) = &inputs.followup_actions {
            card.insert("followup_actions".to_string(), actions.clone());
        }
        for (from, to) in [
            ("publication", "publication"),
            ("recovery", "recovery"),
            ("ci_recovery", "ci_recovery"),
        ] {
            if let Some(value) = run.get(from).filter(|v| v.is_object()) {
                card.insert(to.to_string(), value.clone());
            }
        }
        let list = |key: &str| run.get(key).filter(|v| truthy(v));
        if list("deployments").is_some() || list("approvals").is_some() {
            let deployments = run
                .get("deployments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let tail = deployments.len().saturating_sub(6);
            card.insert("deployments".to_string(), Value::Array(deployments[tail..].to_vec()));
            card.insert(
                "deployment".to_string(),
                run.get("deployment").cloned().unwrap_or(Value::Null),
            );
            let pending: Vec<Value> = run
                .get("approvals")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|a| a.get("status").and_then(Value::as_str) == Some("pending"))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            card.insert("pending_approvals".to_string(), Value::Array(pending));
        }
    }
    for key in [
        "dispatch_at",
        "first_action_at",
        "current_stage_dispatched_at",
        "current_stage_started_at",
    ] {
        card.insert(key.to_string(), Value::Null);
    }
    card.insert("active_jobs".to_string(), json!([]));
    let jobs: Vec<Doc> = run
        .as_ref()
        .and_then(|r| text(r, "id"))
        .map(|id| view.steps_of_run(id).into_iter().map(|s| doc_of(s.to_v1())).collect())
        .unwrap_or_default();
    if let Some(run) = &run {
        timing(&mut card, run, &jobs, inputs);
    }
    let first = card.get("first_action_at").cloned().unwrap_or(Value::Null);
    card.insert("started_at".to_string(), first);
    let status = card
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let lane = text(&card, "lane").unwrap_or_default().to_string();
    let mut transitions: Vec<&str> = Vec::new();
    if run.is_none() {
        transitions = vec!["plan"];
    } else {
        match status.as_str() {
            // A parked run (automatic recovery stopped) can be started again from Plan or put back, like a blocked one.
            "failed" | "blocked" | "parked" | "cancelled" => {
                transitions = vec!["backlog", "plan"];
                if status == "failed" && matches!(lane.as_str(), "implement" | "test" | "review") {
                    transitions.push(match lane.as_str() {
                        "implement" => "implement",
                        "test" => "test",
                        _ => "review",
                    });
                }
            }
            "planned" => transitions = vec!["backlog", "plan", "implement"],
            "implemented" => transitions = vec!["backlog", "plan", "test"],
            "tested" => transitions = vec!["backlog", "plan", "review"],
            "verified" => {
                transitions = vec!["backlog", "plan"];
                // A reason that cannot be computed (an unknown card action) blocks Done as well.
                match completion::completion_reason(view, config, &card, run.as_ref()) {
                    Ok(None) => transitions.push("done"),
                    Ok(Some(reason)) => {
                        card.insert("transition_blocked".to_string(), json!({"done": reason}));
                    }
                    Err(_) => {
                        card.insert(
                            "transition_blocked".to_string(),
                            json!({"done": "Card completion policy is unreadable; reconcile the card"}),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    // `WorkflowTemplates`: a templated card's lanes follow its receipts; the owner only restarts it or puts it back.
    if crate::workflow::engine::template_id(&card).is_some() {
        transitions.retain(|lane| matches!(*lane, "backlog" | "plan"));
    }
    card.insert("available_transitions".to_string(), json!(transitions));
    if let Some(retry) = &inputs.retry {
        card.insert("retry".to_string(), retry.clone());
    } else if run.is_none() {
        card.insert(
            "retry".to_string(),
            json!({"available": false, "reason": "This card has not started"}),
        );
    }
    if project.get("history_only").is_some_and(truthy) {
        let blocked: Map<String, Value> = LANES
            .iter()
            .map(|lane| {
                (
                    lane.to_string(),
                    json!("Connect source and verification checks before starting agent work"),
                )
            })
            .collect();
        card.insert("available_transitions".to_string(), json!([]));
        card.insert("transition_blocked".to_string(), Value::Object(blocked));
    }
    if run.is_none() || (truthy_at(&card, "depends_on_cards") && lane != "done") {
        match deps::dependency_reason(view, config, &card) {
            Some(reason) => {
                card.insert("status".to_string(), json!("waiting_dependencies"));
                card.insert("available_transitions".to_string(), json!([]));
                card.insert("dependency_blocked_reason".to_string(), json!(reason));
                card.insert("transition_blocked".to_string(), json!({"plan": reason}));
            }
            None => {
                if let Some(error) = card.get("dependency_preflight_error").filter(|v| truthy(v)).cloned() {
                    card.insert("status".to_string(), json!("blocked"));
                    card.insert("dependency_blocked_reason".to_string(), error);
                    card.insert("available_transitions".to_string(), json!(["plan"]));
                }
            }
        }
    }
    let holding = holding_in(&jobs);
    if let Some(step) = holding {
        let mut shown = Map::new();
        for key in ["id", "stage", "status", "worker_id", "harness"] {
            shown.insert(key.to_string(), step.get(key).cloned().unwrap_or(Value::Null));
        }
        card.insert("active_step".to_string(), Value::Object(shown));
    }
    let holding = holding.map(|step| {
        (
            text(step, "stage").unwrap_or_default().to_string(),
            text(step, "status").unwrap_or_default().to_string(),
        )
    });
    if let Some((stage, state)) = &holding {
        card.insert(
            "edit_blocked".to_string(),
            json!(format!(
                "{}; the agent and target branch can change once it finishes or the run is stopped",
                holding_text(stage, state)
            )),
        );
    }
    explain_blocked_moves(&mut card, run.is_some(), holding.as_ref());
    if let Some(attention) = &inputs.attention {
        card.insert("attention".to_string(), attention.clone());
    }
    card
}

/// Whether a step of the card's run holds it, as v1's `update_card` checks: any step, of any stage or cycle, that is
/// queued or running. While one does only `autopilot` and `ci_autofix` can change ([`update`]); the public card names
/// the step in `active_step`, says what is locked in `edit_blocked`, and the lanes it blocks say why
/// ([`public_working`]).
pub(crate) fn holding_step(view: &dyn View, run_id: &str) -> bool {
    let jobs: Vec<Doc> = view
        .steps_of_run(run_id)
        .into_iter()
        .map(|s| doc_of(s.to_v1()))
        .collect();
    holding_in(&jobs).is_some()
}

/// The step that holds the run: the first running step, else the first queued one.
fn holding_in(jobs: &[Doc]) -> Option<&Doc> {
    ["running", "queued"]
        .into_iter()
        .find_map(|status| jobs.iter().find(|job| text(job, "status") == Some(status)))
}

/// A lane or a stage as the board names it.
fn stage_name(stage: &str) -> &str {
    match stage {
        "backlog" => "To do",
        "plan" => "Plan",
        "implement" => "Implement",
        "test" => "Test",
        "review" => "Review",
        "done" => "Done",
        "merge" => "Merge",
        "deploy" => "Deploy",
        "answer" => "A follow-up answer",
        "health" => "A health check",
        "" => "A step",
        other => other,
    }
}

/// "Plan is queued", "Implement is running".
fn holding_text(stage: &str, status: &str) -> String {
    format!("{} is {status}", stage_name(stage))
}

/// "To do", "To do or Plan", "To do, Plan or Implement".
fn or_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

/// Gives every lane the card cannot move to a reason, keeping a reason already given (Done's completion policy, a
/// prerequisite, an imported project), so a refused move always says why: the move's 409 answers it, and the board
/// shows it instead of a generic "not available". v1 gave reasons only for those three.
fn explain_blocked_moves(card: &mut Doc, has_run: bool, holding: Option<&(String, String)>) {
    let available: Vec<String> = map_list(card, "available_transitions")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let mut blocked = map_at(card, "transition_blocked").cloned().unwrap_or_default();
    let status = text(card, "status").unwrap_or_default().replace('_', " ");
    let finished = status == "completed" || text(card, "lane") == Some("done");
    let names: Vec<&str> = available.iter().map(|lane| stage_name(lane)).collect();
    for lane in LANES {
        if available.iter().any(|l| l == lane) || blocked.contains_key(lane) {
            continue;
        }
        let reason = if finished {
            "This task is done; create a follow-up task for more work".to_string()
        } else if !has_run || status == "waiting dependencies" {
            match blocked.get("plan").and_then(Value::as_str) {
                Some(reason) => reason.to_string(),
                None => "A task starts with Plan".to_string(),
            }
        } else if !names.is_empty() {
            format!("From here this task can move only to {}", or_list(&names))
        } else if let Some((stage, state)) = holding {
            let what = holding_text(stage, state);
            if matches!(stage.as_str(), "merge" | "deploy") {
                format!("{what}; wait for it to finish")
            } else if matches!(lane, "backlog" | "plan") {
                format!("{what}; stop the run to move this task")
            } else {
                format!("{what}; stages run in order")
            }
        } else {
            format!("The run is {status}; no move is available until it settles")
        };
        blocked.insert(lane.to_string(), json!(reason));
    }
    if !blocked.is_empty() {
        card.insert("transition_blocked".to_string(), Value::Object(blocked));
    }
}

/// The dispatch and first-action times of the card's current stage (`board.py:322-343`).
fn timing(card: &mut Doc, run: &Doc, jobs: &[Doc], inputs: &PublicInputs) {
    let started = |job: &Doc| text(job, "started_at").filter(|s| !s.is_empty()).map(str::to_string);
    let dispatched: Vec<String> = jobs.iter().filter_map(started).collect();
    card.insert(
        "dispatch_at".to_string(),
        dispatched.iter().min().map_or(Value::Null, |s| json!(s)),
    );
    card.insert(
        "first_action_at".to_string(),
        inputs.actions.first().map_or(Value::Null, |a| json!(a.created_at)),
    );
    // An automatic retry or failover leaves a lane run in v1's plain `running`: its stages are then the card's lane's
    // (a merge and a deploy run in the Review lane), so the step it moved, often to another agent, is still the card's
    // active step.
    let stages: &[&str] = match card.get("status").and_then(Value::as_str) {
        Some("planning") => &["plan"],
        Some("implementing") => &["implement"],
        Some("testing") => &["test"],
        Some("reviewing") => &["review"],
        Some("merging") => &["merge"],
        Some("deploying") => &["deploy"],
        Some("running") => match text(card, "lane") {
            Some("plan") => &["plan"],
            Some("implement") => &["implement"],
            Some("test") => &["test"],
            Some("review") => &["review", "merge", "deploy"],
            _ => &[],
        },
        _ => &[],
    };
    let zero = json!(0);
    let cycle = |doc: &Doc| doc.get("cycle").unwrap_or(&zero).clone();
    let active: Vec<&Doc> = jobs
        .iter()
        .filter(|job| {
            matches!(text(job, "status"), Some("queued" | "running"))
                && cycle(job) == cycle(run)
                && text(job, "stage").is_some_and(|s| stages.contains(&s))
        })
        .collect();
    let shown: Vec<Value> = active
        .iter()
        .map(|job| {
            let mut out = Map::new();
            for key in ["id", "stage", "status", "worker_id", "harness", "started_at"] {
                out.insert(key.to_string(), job.get(key).cloned().unwrap_or(Value::Null));
            }
            Value::Object(out)
        })
        .collect();
    card.insert("active_jobs".to_string(), Value::Array(shown));
    let running: Vec<&&Doc> = active
        .iter()
        .filter(|job| text(job, "status") == Some("running") && started(job).is_some())
        .collect();
    card.insert(
        "current_stage_dispatched_at".to_string(),
        running
            .iter()
            .filter_map(|job| started(job))
            .min()
            .map_or(Value::Null, |s| json!(s)),
    );
    for action in &inputs.actions {
        let job = running
            .iter()
            .find(|job| action.job_id.as_deref().is_some_and(|id| text(job, "id") == Some(id)));
        if let Some(job) = job {
            let worker = text(job, "worker_id").map(str::to_string);
            let begun = started(job).unwrap_or_default();
            if action.worker_id == worker && action.created_at >= begun {
                card.insert("current_stage_started_at".to_string(), json!(action.created_at));
                break;
            }
        }
    }
}

// --- the board listing --------------------------------------------------------------------------------------------

/// The query of v1's `BoardManager.board`, as raw JSON so v1's validation messages apply to what a client sent.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardQuery {
    pub project: Option<String>,
    pub cursor: Option<Value>,
    pub limit: Value,
    pub allowed_projects: Option<Vec<String>>,
    pub include_history: Value,
    pub search: Option<Value>,
}

impl Default for BoardQuery {
    fn default() -> Self {
        BoardQuery {
            project: None,
            cursor: None,
            limit: json!(100),
            allowed_projects: None,
            include_history: json!(true),
            search: None,
        }
    }
}

fn all_digits(text: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

/// The cards of every enrolled project, newest first (v1's `ORDER BY rowid DESC`), with their Trash state applied.
pub(crate) fn all_cards(view: &dyn View, config: &Config) -> Vec<Doc> {
    cards_by(view, config, "card_project")
}

/// The members of [`all_cards`] whose stored document is on autopilot and not managed externally
/// (`card_entity::AUTOPILOT_INDEX`), in the same order. Their Trash state may still turn autopilot off; it never turns
/// it on, so every card of `all_cards` that is on autopilot is here.
pub(crate) fn autopilot_cards(view: &dyn View, config: &Config) -> Vec<Doc> {
    cards_by(view, config, card_entity::AUTOPILOT_INDEX)
}

/// The cards an index keyed by project lists for every enrolled project, ordered as [`all_cards`].
fn cards_by(view: &dyn View, config: &Config, index: &str) -> Vec<Doc> {
    let mut found: Vec<(u64, usize, Doc)> = Vec::new();
    for (i, project) in effective_projects(view, config).keys().enumerate() {
        for doc in view.query(index, &[kordlet_types::IndexArg::from(project.as_str())]) {
            let at = view.ordinal(&card_entity::KIND, &doc.id).unwrap_or(0);
            found.push((at, i, doc_of(doc.doc)));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    found
        .into_iter()
        .map(|(_, _, mut card)| {
            trash::apply_lifecycle(view, &mut card, &BTreeSet::new());
            card
        })
        .collect()
}

/// Python's `str(value or "")`.
fn text_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(v) if truthy(v) => match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        _ => String::new(),
    }
}

/// v1 `BoardManager.board` (`board.py:386-439`). `drafts` are the project's brainstorm drafts as
/// `get_brainstorms(c).list(project, allowed)` answers them; `inputs` supplies each card's [`PublicInputs`].
pub fn board_listing(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    query: &BoardQuery,
    drafts: &[Value],
    inputs: &dyn Fn(&Doc) -> PublicInputs,
) -> Result<Value, Rejection> {
    if let Some(project) = &query.project {
        project_policy(view, config, project)?;
    }
    let limit = match &query.limit {
        Value::String(s) if all_digits(s, 3) => s.parse::<i64>().ok(),
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    };
    let Some(limit) = limit.filter(|l| (1..=100).contains(l)).map(|l| l as usize) else {
        return bad("Board page limit must be 1–100");
    };
    let offset = match &query.cursor {
        None | Some(Value::Null) => 0usize,
        Some(Value::String(s)) if all_digits(s, 7) && s.parse::<u64>().is_ok_and(|n| n <= 1_000_000) => {
            s.parse::<usize>().unwrap_or(0)
        }
        Some(_) => return bad("Invalid board history cursor"),
    };
    let Value::Bool(include_history) = query.include_history else {
        return bad("History visibility must be boolean");
    };
    let search = match &query.search {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if char_len(s) <= 200 && !s.chars().any(|c| (c as u32) < 32) => s.clone(),
        Some(_) => return bad("Board search must contain at most 200 printable characters"),
    };
    let needle = py_strip(&search).to_lowercase();
    let archived = match view.setting(ARCHIVED_PROJECTS) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut cards: Vec<Doc> = Vec::new();
    for card in all_cards(view, config) {
        let project = text(&card, "project").unwrap_or_default();
        if truthy_at(&card, "deleted_at") || archived.contains_key(project) {
            continue;
        }
        if inner(&card, "origin", "source").and_then(Value::as_str) == Some("session_history")
            && kordlet_workspace(text_or_empty(inner(&card, "origin", "project_path")).as_str())
        {
            continue;
        }
        if query.project.as_deref().is_some_and(|p| p != project)
            || query
                .allowed_projects
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|a| a == project))
        {
            continue;
        }
        if !needle.is_empty() {
            let origin = map_at(&card, "origin");
            let mut parts = vec![
                text_or_empty(card.get("title")),
                text_or_empty(card.get("description")),
                text_or_empty(inner(&card, "assignee", "harness")),
            ];
            for key in ["provider", "tool", "machine", "thread_id", "project_path"] {
                parts.push(text_or_empty(origin.and_then(|o| o.get(key))));
            }
            if !parts.join(" ").to_lowercase().contains(&needle) {
                continue;
            }
        }
        let extra = inputs(&card);
        cards.push(public(view, config, now, card, &extra)?);
    }
    let sort_key = |card: &Doc| {
        [card.get("external_reported_at"), card.get("created_at")]
            .into_iter()
            .flatten()
            .find(|v| truthy(v))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    cards.sort_by_key(|card| std::cmp::Reverse(sort_key(card)));
    let is_history = |card: &Doc| inner(card, "origin", "source").and_then(Value::as_str) == Some("session_history");
    let total = cards.len();
    let (history, current): (Vec<Doc>, Vec<Doc>) = cards.into_iter().partition(|card| is_history(card));
    let history_total = history.len();
    let page: Vec<Doc> = if include_history {
        history.into_iter().skip(offset).take(limit).collect()
    } else {
        Vec::new()
    };
    let next_cursor = if include_history {
        (offset + page.len() < history_total).then(|| (offset + page.len()).to_string())
    } else {
        (history_total > 0).then(|| "0".to_string())
    };
    let drafts: Vec<Value> = drafts
        .iter()
        .filter(|draft| {
            needle.is_empty() || {
                let title = text_or_empty(draft.get("title"));
                let first = text_or_empty(
                    path(draft, &["messages"])
                        .and_then(|m| m.get(0))
                        .and_then(|m| m.get("text")),
                );
                format!("{title} {first}").to_lowercase().contains(&needle)
            }
        })
        .filter(|draft| draft.get("status").and_then(Value::as_str) != Some("committed"))
        .map(draft_summary)
        .collect();
    let shown: Vec<Value> = current.into_iter().chain(page).map(Value::Object).collect();
    // `PlanDedupe`: a board that holds a card held as a likely duplicate shows the held lane too, so the owner sees it.
    // A board without one (every board with the flag off) is v1's.
    let held = shown
        .iter()
        .any(|c| c.get("lane").and_then(Value::as_str) == Some(crate::dedupe::HELD_LANE));
    let base: &[&str] = if held { &crate::dedupe::BOARD_LANES } else { &LANES };
    let mut lanes: Vec<String> = base.iter().map(|l| l.to_string()).collect();
    // `WorkflowTemplates`: a board that holds a templated card shows its template's lanes too, before Done, in the
    // template's order (its `inbox` is the Backlog). A board without one is v1's.
    for card in &shown {
        let Some(template) = card.as_object().and_then(crate::workflow::engine::of_doc) else {
            continue;
        };
        for lane in template.lanes.iter().filter(|l| *l != "inbox") {
            if !lanes.contains(lane) {
                let at = lanes.iter().position(|l| l == "done").unwrap_or(lanes.len());
                lanes.insert(at, lane.clone());
            }
        }
    }
    Ok(
        json!({"cards": shown, "brainstorms": drafts, "lanes": lanes, "total": total,
        "history_total": history_total, "next_cursor": next_cursor}),
    )
}

/// The keys of a draft the board shows, and its task count (`board.py:435-437`).
fn draft_summary(draft: &Value) -> Value {
    const KEYS: [&str; 17] = [
        "id",
        "draft_id",
        "project",
        "title",
        "type",
        "lane",
        "brain_harness",
        "status",
        "revision",
        "autopilot",
        "target_branch",
        "can_commit",
        "commit_blocked_reason",
        "created_at",
        "updated_at",
        "active_job",
        "attention",
    ];
    let mut out = Map::new();
    for key in KEYS {
        if let Some(value) = draft.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    let tasks = draft
        .get("plan")
        .filter(|v| truthy(v))
        .and_then(|plan| plan.get("tasks"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    out.insert("task_count".to_string(), json!(tasks));
    Value::Object(out)
}

/// v1 `private_history.kordlet_workspace` without the filesystem step (no roots are passed in this call): job
/// worktrees, managed sources and worker state are Kordlet's, never owner history folders.
pub fn kordlet_workspace(path: &str) -> bool {
    let text = path.replace('\\', "/").to_lowercase();
    [
        "/worker-state/",
        "/kordletworktrees/",
        "/.config/kordlet/",
        "/managed-sources/",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

// --- branch metadata ----------------------------------------------------------------------------------------------

/// v1 `BoardManager.branches` (`board.py:745-777`) as far as the domain can go: the worker-observed branch list
/// of the project, valid only for the project's own repository and only while fresh (at most 300 s old, at most
/// 60 s ahead). Anything else, or no observation, answers v1's "unavailable" result and invents no branch.
///
/// The controller's own live GitHub read (v1's `GitHubAPI`) is I/O: the forge service of the controller stores its
/// result under the same `github:<project>` setting in the same shape, which this reads.
pub fn branches(view: &dyn View, config: &Config, project_id: &str, now: TsUs) -> Result<Value, Rejection> {
    let settings = project_policy(view, config, project_id)?;
    let unavailable = || {
        json!({"available": false, "branches": [],
            "reason": "Configure trusted github_repo and repository read access; no branches were fabricated"})
    };
    let Some(Value::Object(observation)) = view.setting(&format!("github:{project_id}")) else {
        return Ok(unavailable());
    };
    let valid = || -> Option<Value> {
        let repo = settings.get("github_repo");
        if observation.get("repo") != repo || repo.is_none() {
            return None;
        }
        let observed = observation.get("observed_at")?.as_str()?;
        let age = now.since(kordlet_types::parse_rfc3339(observed)?) / TsUs::SECOND;
        let rows = observation.get("branches")?.as_array()?;
        if !(-60..=300).contains(&age) || rows.len() > 1000 {
            return None;
        }
        let mut branches = Vec::new();
        for item in rows {
            let protected = item.get("protected")?.as_bool()?;
            branches.push(json!({"name": branch_value(item.get("name")?).ok()?, "protected": protected}));
        }
        let default = match observation.get("default_branch").filter(|v| truthy(v)) {
            Some(value) => Some(branch_value(value).ok()?),
            None => None,
        };
        Some(
            json!({"available": true, "branches": branches, "default_branch": default,
            "observed_at": observed, "source": "worker_github_api"}),
        )
    };
    Ok(valid().unwrap_or_else(unavailable))
}

// --- computer use (COMPUTER-USE-REQUEST-01) ------------------------------------------------------------------------

/// The card key of the sessions' in-session declines: `[{"at", "job_id", "stage", "worker_id", "machine", "kind",
/// "name"}]`, newest last, at most [`MAX_COMPUTER_USE_NOTES`].
pub const COMPUTER_USE_NOTES_KEY: &str = "computer_use_notes";
/// The most notes a card keeps.
pub const MAX_COMPUTER_USE_NOTES: usize = 20;
/// The most notes one worker call records.
pub const MAX_NOTES_PER_CALL: usize = 8;
/// The approval kind of a card's computer-use request a non-owner set or changed.
pub const COMPUTER_USE_REQUEST_APPROVAL: &str = "computer_use_request";
/// The approval kind of one app a card's step may drive on one machine.
pub const COMPUTER_USE_APP_APPROVAL: &str = "computer_use_app";
/// How long a computer-use approval stays pending.
pub const COMPUTER_USE_APPROVAL_TTL_S: i64 = 7 * 86_400;

/// A request read from a stored object that may carry more keys (`set_by`, `requested_by`, ...): only its `level`,
/// `apps` and `sites`; `None` when it is absent or malformed.
pub fn request_from(value: Option<&Value>) -> Option<ComputerUseRequest> {
    let map = value?.as_object()?;
    let core: Map<String, Value> = ["level", "apps", "sites"]
        .iter()
        .filter_map(|k| map.get(*k).map(|v| (k.to_string(), v.clone())))
        .collect();
    ComputerUseRequest::parse(&Value::Object(core)).ok()
}

/// The request in force on a card, when it asks for more than none.
pub fn request_in_force(card: &Doc) -> Option<ComputerUseRequest> {
    request_from(card.get(COMPUTER_USE_REQUEST_KEY)).filter(|r| !r.is_none())
}

/// The owner's word for a level.
pub fn level_label(level: ComputerUseLevel) -> &'static str {
    match level {
        ComputerUseLevel::Desktop => "Desktop",
        ComputerUseLevel::Browser => "Browser",
        ComputerUseLevel::None => "None",
    }
}

/// A request in words: `Desktop, apps Safari, Notes; sites example.com`.
pub fn request_words(request: &ComputerUseRequest) -> String {
    let mut out = level_label(request.level).to_string();
    if !request.apps.is_empty() {
        let _ = write!(out, ", apps {}", request.apps.join(", "));
    }
    if !request.sites.is_empty() {
        let _ = write!(out, "; sites {}", request.sites.join(", "));
    }
    out
}

fn request_fields(request: &ComputerUseRequest) -> Map<String, Value> {
    doc_of(request.to_json())
}

/// `card.computer_use_*` with the request's `level`, `apps` and `sites` and more fields.
fn computer_use_event(kind: &str, request: &ComputerUseRequest, mut data: Map<String, Value>) -> NewEvent {
    data.extend(request_fields(request));
    event(kind, Value::Object(data), None)
}

/// The run of a card and every one of its steps (but merges and deploys) carry the request in force from now on, or
/// none, whatever their status: a failed or blocked run is retried, and a failed, cancelled or running step requeued,
/// in place, from these documents, so a narrowed or revoked request must reach them too, never only the queued steps.
/// A session already running keeps what it started with; anything that runs it again gets the new request.
fn copy_request_to_run(work: &mut Work<'_, '_>, card: &Doc, request: &ComputerUseRequest) {
    let Some(run_id) = text(card, "run_id").filter(|id| !id.is_empty()).map(str::to_string) else {
        return;
    };
    let Some(mut run) = work.run(&run_id) else { return };
    if request.is_none() {
        run.remove(COMPUTER_USE_REQUEST_KEY);
        run.remove(COMPUTER_USE_KEY);
    } else {
        run.insert(COMPUTER_USE_REQUEST_KEY.into(), request.to_json());
    }
    work.put_run(&run);
    for mut step in work.steps_of_run(&run_id) {
        if matches!(text(&step, "stage"), Some("merge" | "deploy")) {
            continue;
        }
        if ComputerUseRequest::of_step(&Value::Object(step.clone())).unwrap_or_default() != *request {
            // These waits and refusals belong to the previous exact request. Keep unrelated backoffs, but remove
            // this request's own hold so an owner's edit takes effect immediately on queued steps.
            if let Some(wait) = crate::failure_routing::own_computer_use_hold(&Value::Object(step.clone())) {
                match wait.get("prior_not_before").filter(|v| v.is_number()) {
                    Some(prior) => {
                        step.insert("recovery_not_before".into(), prior.clone());
                    }
                    None => {
                        step.remove("recovery_not_before");
                    }
                }
            }
            step.remove(crate::failure_routing::COMPUTER_USE_WAIT);
            step.remove(crate::failure_routing::COMPUTER_USE_REFUSED);
        }
        if request.is_none() {
            // A session running with the grant took the screen: a screen stop it reports still goes back to the
            // queue for free. A screen hold an earlier stop left is the old grant's: the next run needs no screen.
            if text(&step, "status") == Some("running") && step.get(COMPUTER_USE_KEY) == Some(&Value::Bool(true)) {
                step.insert(crate::failure_routing::COMPUTER_USE_REVOKED.into(), Value::Bool(true));
            }
            if let Some(wait) = crate::failure_routing::own_screen_hold(&Value::Object(step.clone())) {
                match wait.get("prior_not_before").filter(|v| v.is_number()) {
                    Some(prior) => {
                        step.insert("recovery_not_before".into(), prior.clone());
                    }
                    None => {
                        step.remove("recovery_not_before");
                    }
                }
                step.remove(crate::failure_routing::SCREEN_WAIT);
            }
            step.remove(COMPUTER_USE_REQUEST_KEY);
            step.remove(COMPUTER_USE_KEY);
        } else {
            step.insert(COMPUTER_USE_REQUEST_KEY.into(), request.to_json());
            step.insert(COMPUTER_USE_KEY.into(), Value::Bool(true));
        }
        work.put_step(&step);
    }
}

/// Sets or asks for a card's computer-use request inside a decision being built ([`set_computer_use`] and a new card
/// that carries one).
fn apply_computer_use(
    work: &mut Work<'_, '_>,
    card_id: &str,
    request: &ComputerUseRequest,
    by: &str,
) -> Result<(), Rejection> {
    use crate::command::approval;
    let card = work.raw(card_id)?;
    let in_force = request_in_force(&card).unwrap_or_else(ComputerUseRequest::none);
    let pending = card.get(COMPUTER_USE_PENDING_KEY).filter(|v| v.is_object()).cloned();
    if in_force == *request && pending.is_none() {
        return Ok(());
    }
    let now = work.now();
    if by == crate::command::system::OWNER_ACTOR {
        // The owner's direct edit also closes the old inbox item; it can no longer approve a request the card has
        // stopped asking for. The existing supersession event journals why it disappeared from pending approvals.
        if let Some(id) = pending
            .as_ref()
            .and_then(|p| p.get("approval_id"))
            .and_then(Value::as_str)
            && work
                .view()
                .entity(crate::entities::approval::KIND, id)
                .is_some_and(|a| a.get("status").and_then(Value::as_str) == Some("pending"))
        {
            work.d.events.push(NewEvent {
                stream: format!("approval:{id}"),
                event: kordlet_types::Event::Approval(kordlet_types::events::approval::ApprovalEvent::Superseded {
                    id: id.into(),
                    by_id: format!("owner:{card_id}"),
                }),
                actor: by.into(),
                cause: None,
                corr: None,
            });
        }
        let mut after = card.clone();
        after.remove(COMPUTER_USE_PENDING_KEY);
        if request.is_none() {
            after.remove(COMPUTER_USE_REQUEST_KEY);
        } else {
            let mut doc = request_fields(request);
            doc.insert("set_by".into(), json!(by));
            doc.insert("set_at".into(), json!(now_text(now)));
            after.insert(COMPUTER_USE_REQUEST_KEY.into(), Value::Object(doc));
        }
        work.put_card(after);
        copy_request_to_run(work, &card, request);
        work.d.events.push(computer_use_event(
            "card.computer_use_requested",
            request,
            doc_of(json!({"card_id": card_id, "by": by, "approval_id": null, "in_force": true})),
        ));
        return Ok(());
    }
    let title = text(&card, "title").unwrap_or_default();
    let mut params = request_fields(request);
    params.insert("card_id".into(), json!(card_id));
    params.insert("requested_by".into(), json!(by));
    let args = approval::RequestArgs {
        kind: COMPUTER_USE_REQUEST_APPROVAL.to_string(),
        tier: crate::tier::Tier::T2,
        subject: format!("computer_use:{card_id}"),
        payload: json!({"effect_type": "computer_use.request", "targets": [format!("card:{card_id}")],
            "params": params}),
        preview: format!("Computer use for “{}”: {}", clip(title, 120), request_words(request)),
        targets: vec![format!("card:{card_id}")],
        blast_radius: "card".to_string(),
        requested_by: by.to_string(),
        ttl_s: COMPUTER_USE_APPROVAL_TTL_S,
    };
    let asked = work.seam(|c| approval::handle(c, approval::Cmd::Request(Box::new(args))))?;
    let approval_id = match &asked.reply {
        Reply::Approval(approval::Reply::Requested { id, .. }) => id.clone(),
        _ => return bad("The computer-use approval produced no answer"),
    };
    work.absorb(asked);
    let same = pending
        .as_ref()
        .and_then(|p| p.get("approval_id"))
        .and_then(Value::as_str)
        == Some(approval_id.as_str());
    if !same {
        let mut after = work.raw(card_id)?;
        let mut doc = request_fields(request);
        doc.insert("requested_by".into(), json!(by));
        doc.insert("requested_at".into(), json!(now_text(now)));
        doc.insert("approval_id".into(), json!(approval_id));
        after.insert(COMPUTER_USE_PENDING_KEY.into(), Value::Object(doc));
        work.put_card(after);
        work.d.events.push(computer_use_event(
            "card.computer_use_requested",
            request,
            doc_of(json!({"card_id": card_id, "by": by, "approval_id": approval_id, "in_force": false})),
        ));
    }
    Ok(())
}

/// `card::Cmd::SetComputerUse` (COMPUTER-USE-REQUEST-01): sets what a card asks for. The owner's request is in force
/// at once (a pending one is dropped) and copied to the card's run; anyone else's waits for the owner's approval
/// (`computer_use_request`, T2) and grants nothing until then; the same request as the one in force with nothing
/// pending changes nothing. Refused: an invalid request (with [`ComputerUseRequest::parse`]'s words), a card in Trash,
/// a card that is done. Answers the public card.
pub fn set_computer_use(ctx: &mut Ctx<'_>, card_id: &str, request: &Value, by: &str) -> Result<Decision, Rejection> {
    let request = ComputerUseRequest::parse(request).map_err(Rejection::BadRequest)?;
    let card = raw_in(ctx.view, card_id)?;
    if truthy_at(&card, "deleted_at") {
        return Err(Rejection::Conflict(CARD_IN_TRASH.to_string()));
    }
    if text(&card, "lane") == Some("done") {
        return Err(Rejection::Conflict(
            "This card is done; its computer use no longer changes".to_string(),
        ));
    }
    let mut work = Work::new(ctx);
    apply_computer_use(&mut work, card_id, &request, by)?;
    let card = work.raw(card_id)?;
    let shown = public_pure_on(&work.view(), work.ctx.config, work.ctx.now, card)?;
    work.d.reply = Reply::V1(Value::Object(shown));
    Ok(work.finish())
}

/// An approval document's `payload.params`.
fn approval_params(doc: &Value) -> Map<String, Value> {
    doc.get("payload")
        .and_then(|p| p.get("params"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Whether an approval's status is a decision (or its end) the card follows, and whether it accepted.
fn decided_status(doc: &Value) -> Option<bool> {
    match doc.get("status").and_then(Value::as_str) {
        Some("accepted" | "consumed") => Some(true),
        Some("declined" | "expired") => Some(false),
        _ => None,
    }
}

/// `card::Cmd::ComputerUseDecided` (from `command::card::react`): the owner decided (or let expire) a card's
/// `computer_use_request` approval. It applies only when it is the card's pending request (same approval id) and its
/// level, apps and sites equal the approval's own exactly: accepted, the pending request is in force (`set_by` the
/// requester) and copied to the run; declined or expired, it is dropped. Anything else changes nothing.
pub fn computer_use_decided(ctx: &mut Ctx<'_>, approval_id: &str) -> Result<Decision, Rejection> {
    let Some(doc) = ctx.view.entity(crate::entities::approval::KIND, approval_id) else {
        return Ok(Decision::empty());
    };
    let Some(accepted) = decided_status(&doc) else {
        return Ok(Decision::empty());
    };
    if doc.get("kind").and_then(Value::as_str) != Some(COMPUTER_USE_REQUEST_APPROVAL) {
        return Ok(Decision::empty());
    }
    let params = approval_params(&doc);
    let card_id = params
        .get("card_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let Ok(card) = raw_in(ctx.view, &card_id) else {
        return Ok(Decision::empty());
    };
    let Some(pending) = card.get(COMPUTER_USE_PENDING_KEY).and_then(Value::as_object).cloned() else {
        return Ok(Decision::empty());
    };
    let same = pending.get("approval_id").and_then(Value::as_str) == Some(approval_id)
        && ["level", "apps", "sites"]
            .iter()
            .all(|k| pending.get(*k).is_some() && pending.get(*k) == params.get(*k));
    let Some(request) = request_from(Some(&Value::Object(pending.clone()))).filter(|_| same) else {
        return Ok(Decision::empty());
    };
    let mut work = Work::new(ctx);
    let mut after = card.clone();
    after.remove(COMPUTER_USE_PENDING_KEY);
    if accepted {
        if request.is_none() {
            after.remove(COMPUTER_USE_REQUEST_KEY);
        } else {
            let mut doc = request_fields(&request);
            doc.insert(
                "set_by".into(),
                pending.get("requested_by").cloned().unwrap_or(Value::Null),
            );
            doc.insert("set_at".into(), json!(now_text(work.now())));
            after.insert(COMPUTER_USE_REQUEST_KEY.into(), Value::Object(doc));
        }
    }
    work.put_card(after);
    if accepted {
        copy_request_to_run(&mut work, &card, &request);
    }
    work.d.events.push(computer_use_event(
        "card.computer_use_decided",
        &request,
        doc_of(json!({"card_id": card_id, "approval_id": approval_id, "accepted": accepted})),
    ));
    Ok(work.finish())
}

/// `card::Cmd::ComputerUseAppDecided` (from `command::card::react`): the owner decided (or let expire) an app
/// approval. The card's queued steps held for app approvals on that machine are given back at once; a decline also
/// keeps them (and every queued step whose request lists that app) off that machine.
pub fn computer_use_app_decided(ctx: &mut Ctx<'_>, approval_id: &str) -> Result<Decision, Rejection> {
    let Some(doc) = ctx.view.entity(crate::entities::approval::KIND, approval_id) else {
        return Ok(Decision::empty());
    };
    if doc.get("kind").and_then(Value::as_str) != Some(COMPUTER_USE_APP_APPROVAL) {
        return Ok(Decision::empty());
    }
    let Some(accepted) = decided_status(&doc) else {
        return Ok(Decision::empty());
    };
    let declined = !accepted && doc.get("status").and_then(Value::as_str) == Some("declined");
    let params = approval_params(&doc);
    let field = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let (card_id, worker_id, app) = (field("card_id"), field("worker_id"), field("app"));
    let run_id = ctx
        .view
        .card(&card_id)
        .map(|c| c.to_v1())
        .and_then(|c| c.get("run_id").and_then(Value::as_str).map(str::to_string))
        .filter(|id| !id.is_empty())
        .unwrap_or(card_id);
    let events = crate::failure_routing::release_computer_use_holds(
        ctx.view,
        &run_id,
        &worker_id,
        declined.then_some(app.as_str()),
        ctx.now,
    );
    Ok(Decision::events(events))
}

/// `card::Cmd::NoteComputerUse` (the worker route `POST /api/v2/workers/<id>/computer-use/notes`): what a session
/// declined because the card's request does not list it, recorded on the card (newest last, at most
/// [`MAX_COMPUTER_USE_NOTES`]) and journaled as `card.computer_use_noted` on the run's stream. The step must be running
/// on that worker; each note is `(kind, name)`, `kind` `app` or `site`, the name clipped to 253 characters; at most
/// [`MAX_NOTES_PER_CALL`] per call. Answers `{"ok": true}`.
pub fn note_computer_use(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    job_id: &str,
    notes: &[(String, String)],
) -> Result<Decision, Rejection> {
    if notes.is_empty() || notes.len() > MAX_NOTES_PER_CALL {
        return bad(&format!("A call records 1 to {MAX_NOTES_PER_CALL} notes"));
    }
    let step = ctx.view.step(job_id).ok_or(Rejection::NotFound)?.to_v1();
    if step.get("status").and_then(Value::as_str) != Some("running")
        || step.get("worker_id").and_then(Value::as_str) != Some(worker_id)
    {
        return Err(Rejection::Conflict("The step is not running on this worker".into()));
    }
    let mut cleaned = Vec::new();
    for (kind, name) in notes {
        if kind != "app" && kind != "site" {
            return bad("A note's kind is app or site");
        }
        let plain: String = name.chars().filter(|c| !c.is_control()).collect();
        let name = clip(plain.trim(), kordlet_types::link::MAX_SITE_CHARS);
        if name.is_empty() {
            return bad("A note names an app or a site");
        }
        cleaned.push((kind.clone(), name));
    }
    let run_id = step
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let card_id = ctx
        .view
        .run(&run_id)
        .map(|r| r.to_v1())
        .and_then(|r| r.get("card_id").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let stage = step.get("stage").cloned().unwrap_or(Value::Null);
    let machine = step
        .get("machine")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::failure_routing::machine_label(ctx.view, worker_id));
    let at = now_text(ctx.now);
    let mut work = Work::new(ctx);
    if let Ok(mut card) = work.raw(&card_id) {
        let mut list = card
            .get(COMPUTER_USE_NOTES_KEY)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (kind, name) in &cleaned {
            list.push(
                json!({"at": at, "job_id": job_id, "stage": stage, "worker_id": worker_id,
                "machine": machine, "kind": kind, "name": name}),
            );
        }
        if list.len() > MAX_COMPUTER_USE_NOTES {
            list.drain(..list.len() - MAX_COMPUTER_USE_NOTES);
        }
        card.insert(COMPUTER_USE_NOTES_KEY.into(), Value::Array(list));
        work.put_card(card);
    }
    for (kind, name) in &cleaned {
        work.d.events.push(event(
            "card.computer_use_noted",
            json!({"card_id": card_id, "job_id": job_id, "stage": stage, "worker_id": worker_id, "kind": kind,
                "name": name}),
            Some(&run_id),
        ));
    }
    work.d.reply = Reply::V1(json!({"ok": true}));
    Ok(work.finish())
}

/// The approval subject of one app for one card on one machine.
pub fn app_subject(card_id: &str, worker_id: &str, app: &str) -> String {
    let app = app.trim().to_lowercase();
    let app = app.strip_suffix(".app").unwrap_or(&app);
    format!("computer_use_app:{card_id}:{worker_id}:{app}")
}

/// What an app approval asks the owner: `“<title>” asks to use <App> on <machine>`.
pub fn app_approval_args(
    card_id: &str,
    title: &str,
    worker_id: &str,
    machine: &str,
    app: &str,
    job_id: &str,
) -> crate::command::approval::RequestArgs {
    crate::command::approval::RequestArgs {
        kind: COMPUTER_USE_APP_APPROVAL.to_string(),
        tier: crate::tier::Tier::T2,
        subject: app_subject(card_id, worker_id, app),
        payload: json!({"effect_type": "computer_use.app", "targets": [format!("machine:{worker_id}")],
            "params": {"card_id": card_id, "worker_id": worker_id, "machine": machine, "app": app,
                "job_id": job_id}}),
        preview: format!("“{}” asks to use {app} on {machine}", clip(title, 120)),
        targets: vec![format!("machine:{worker_id}")],
        blast_radius: "machine".to_string(),
        requested_by: format!("worker:{worker_id}"),
        ttl_s: COMPUTER_USE_APPROVAL_TTL_S,
    }
}

/// The app approvals that decide apps: pending, accepted (or consumed) and declined ones, with each one's subject,
/// state (`pending`, `approved` or `declined`), decision time and id, optionally only those of one subject.
fn app_approvals(view: &dyn View, subject: Option<&str>) -> Vec<(String, &'static str, i64, String, Value)> {
    let mut out = Vec::new();
    for (status, state) in [
        ("pending", "pending"),
        ("accepted", "approved"),
        ("consumed", "approved"),
        ("declined", "declined"),
    ] {
        for d in view.query(
            crate::entities::approval::STATUS_INDEX,
            &[kordlet_types::IndexArg::from(status)],
        ) {
            if d.doc.get("kind").and_then(Value::as_str) != Some(COMPUTER_USE_APP_APPROVAL) {
                continue;
            }
            let own = d
                .doc
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if subject.is_some_and(|s| s != own) {
                continue;
            }
            let at = d
                .doc
                .get("decision")
                .and_then(|x| x.get("at_us"))
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            out.push((own, state, at, d.id.clone(), d.doc.clone()));
        }
    }
    out
}

/// Picks what decides one subject: the latest decision, else a pending approval.
fn deciding<'a>(
    candidates: impl Iterator<Item = &'a (String, &'static str, i64, String, Value)>,
) -> Option<&'a (String, &'static str, i64, String, Value)> {
    let all: Vec<_> = candidates.collect();
    all.iter()
        .filter(|c| c.1 != "pending")
        .max_by_key(|c| c.2)
        .or_else(|| all.iter().find(|c| c.1 == "pending"))
        .copied()
}

/// The state of one app for one card on one machine, from the owner's app approvals: `approved` or `declined` by the
/// latest decision, else `pending` while one waits; with the approval's id. `None` when none was asked (or the last
/// one expired or was superseded).
pub fn app_approval_state(view: &dyn View, card_id: &str, worker_id: &str, app: &str) -> Option<(String, String)> {
    let subject = app_subject(card_id, worker_id, app);
    let all = app_approvals(view, Some(&subject));
    deciding(all.iter()).map(|c| (c.1.to_string(), c.3.clone()))
}

/// The app approvals of a card, one per machine and app: `[{"app", "worker_id", "machine", "state", "approval_id"}]`.
fn app_approvals_of(view: &dyn View, card_id: &str) -> Vec<Value> {
    let prefix = format!("computer_use_app:{card_id}:");
    let all: Vec<_> = app_approvals(view, None)
        .into_iter()
        .filter(|c| c.0.starts_with(&prefix))
        .collect();
    let mut subjects: Vec<&String> = all.iter().map(|c| &c.0).collect();
    subjects.sort();
    subjects.dedup();
    subjects
        .into_iter()
        .filter_map(|s| deciding(all.iter().filter(|c| &c.0 == s)))
        .map(|(_, state, _, id, doc)| {
            let params = approval_params(doc);
            json!({"app": params.get("app"), "worker_id": params.get("worker_id"), "machine": params.get("machine"),
                "state": state, "approval_id": id})
        })
        .collect()
}

/// What a card's first queued computer-use step waits for, or `null` (COMPUTER-USE-REQUEST-01): app approvals on the
/// machine that claimed it (`apps_pending`), or no online machine of its project whose checked level for its agent
/// covers it (`no_coverage`, or the reason it was kept off the last machine: `app_declined`, `cannot_settle`).
fn computer_use_waiting(view: &dyn View, coverage: Option<(&Config, TsUs)>, card: &Doc) -> Value {
    let Some(run_id) = text(card, "run_id").filter(|id| !id.is_empty()) else {
        return Value::Null;
    };
    for step in view.steps_of_run(run_id) {
        let doc = step.to_v1();
        if doc.get("status").and_then(Value::as_str) != Some("queued") {
            continue;
        }
        let Some(request) = ComputerUseRequest::of_step(&doc) else {
            continue;
        };
        if let Some(wait) = crate::failure_routing::own_computer_use_hold(&doc) {
            return json!({"reason": "apps_pending", "message": wait.get("message"), "job_id": step.id(),
                "stage": doc.get("stage"), "harness": doc.get("harness"), "level": request.level.as_str(),
                "names": wait.get("names").cloned().unwrap_or_else(|| json!([])), "missing": []});
        }
    }
    let Some((config, now)) = coverage else {
        return Value::Null;
    };
    let Some(waiting) = crate::sched::fallback::computer_use_unserved(view, config, now, run_id) else {
        return Value::Null;
    };
    let step = view.step(&waiting.step_id).map(|s| s.to_v1()).unwrap_or(Value::Null);
    let refused = step
        .get(crate::failure_routing::COMPUTER_USE_REFUSED)
        .and_then(Value::as_array)
        .and_then(|l| l.last())
        .cloned();
    let missing: Vec<Value> = waiting
        .missing
        .iter()
        .map(|m| json!({"worker_id": m.worker_id, "machine": m.machine, "reason": m.reason}))
        .collect();
    let (reason, names, message) = match refused {
        Some(entry) => {
            let reason = entry
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("cannot_settle")
                .to_string();
            let names: Vec<String> = entry
                .get("names")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let worker = entry.get("worker_id").and_then(Value::as_str).unwrap_or_default();
            let machine = crate::failure_routing::machine_label(view, worker);
            let message = crate::failure_routing::computer_use_message(&reason, &names, &machine, &waiting.harness);
            (reason, names, message)
        }
        None => (
            "no_coverage".to_string(),
            Vec::new(),
            format!(
                "No machine has a checked {} level for {}; run Check again on Machines",
                level_label(waiting.level),
                crate::sched::fallback::agent_label(&waiting.harness)
            ),
        ),
    };
    json!({"reason": reason, "message": message, "job_id": waiting.step_id, "stage": waiting.stage,
        "harness": waiting.harness, "level": waiting.level.as_str(), "names": names, "missing": missing})
}

/// The card's `computer_use` object (COMPUTER-USE-REQUEST-01), always present on the public card: `request` (the one in
/// force, or `null`), `state` (`pending` whenever something waits, `in_force` when a request above none is in force,
/// else `none`), `pending` (a request waiting for the owner, or `null`), `app_approvals`, `waiting` and `notes`.
///
/// `coverage` is the configuration and the time the machines are read at; without it (a reader with no clock) a step
/// that no machine covers is not looked for, and only a step held for app approvals shows in `waiting`.
pub fn computer_use_public(view: &dyn View, coverage: Option<(&Config, TsUs)>, card: &Doc) -> Value {
    let id = text(card, "id").unwrap_or_default();
    let in_force = request_in_force(card);
    let request = in_force
        .as_ref()
        .map(|r| {
            let mut doc = request_fields(r);
            for key in ["set_by", "set_at"] {
                doc.insert(
                    key.into(),
                    inner(card, COMPUTER_USE_REQUEST_KEY, key)
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            Value::Object(doc)
        })
        .unwrap_or(Value::Null);
    let pending = card
        .get(COMPUTER_USE_PENDING_KEY)
        .filter(|p| p.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let active = !truthy_at(card, "deleted_at") && !truthy_at(card, "managed_externally");
    let app_approvals = if active && in_force.as_ref().is_some_and(|r| !r.apps.is_empty()) {
        app_approvals_of(view, id)
    } else {
        Vec::new()
    };
    let waiting = if active && in_force.is_some() {
        computer_use_waiting(view, coverage, card)
    } else {
        Value::Null
    };
    let state = if !pending.is_null() || !waiting.is_null() {
        "pending"
    } else if in_force.is_some() {
        "in_force"
    } else {
        "none"
    };
    let notes = card.get(COMPUTER_USE_NOTES_KEY).cloned().unwrap_or_else(|| json!([]));
    json!({"request": request, "state": state, "pending": pending, "app_approvals": app_approvals,
        "waiting": waiting, "notes": notes})
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use super::*;
    use crate::board::completion::fixtures::{BASE, T0, World, obj};

    fn id_of(card: &Doc) -> String {
        text(card, "id").unwrap_or_default().to_string()
    }

    fn refused(message: &str) -> Result<Doc, Rejection> {
        Err(Rejection::BadRequest(message.to_string()))
    }

    #[test]
    fn identifiers_follow_v1() {
        for ok in ["a", "card-1", "A_b.c-9", &"x".repeat(96)] {
            assert!(identifier(ok, "card id").is_ok(), "{ok}");
        }
        for bad in ["", "-a", ".a", "_a", "a b", "a/b", &"x".repeat(97), "é"] {
            assert_eq!(
                identifier(bad, "card id"),
                Err(Rejection::BadRequest("Invalid card id".to_string())),
                "{bad}"
            );
        }
    }

    #[test]
    fn branch_names_follow_the_git_ref_rules() {
        for ok in ["main", "release/1.2", "feature/a-b_c", "v1.0.0"] {
            assert_eq!(branch_name(ok), Ok(ok.to_string()), "{ok}");
        }
        for bad in [
            "",
            "-x",
            "/x",
            ".x",
            "x/",
            "x.",
            "x.lock",
            "a..b",
            "a b",
            "a~b",
            "a^b",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a//b",
            "@",
            "a@{b",
            "a/.b",
            "a/b.lock/c",
            &"x".repeat(241),
            "a\u{7f}b",
            "a\tb",
        ] {
            assert_eq!(
                branch_name(bad),
                Err(Rejection::BadRequest("Invalid target branch".into())),
                "{bad:?}"
            );
        }
        assert!(branch_value(&json!(5)).is_err());
    }

    #[test]
    fn completion_action_comes_from_trusted_policy_only() {
        let action = |v: Value| completion_action(&obj(v));
        assert_eq!(action(json!({})), Ok("merge"));
        assert_eq!(action(json!({"auto_deploy": true})), Ok("deploy"));
        assert_eq!(
            action(json!({"completion_action": "verify", "auto_deploy": true})),
            Ok("verify")
        );
        assert_eq!(
            action(json!({"completion_action": "ship"})),
            Err(Rejection::BadRequest(
                "completion_action must be verify, merge or deploy".into()
            ))
        );
        assert!(action(json!({"completion_action": null})).is_err());
        assert_eq!(action_rank(None), Ok(1));
        assert_eq!(action_rank(Some(&json!("deploy"))), Ok(2));
        assert_eq!(action_rank(Some(&json!("ship"))), Err(Rejection::NotFound));
    }

    #[test]
    fn python_json_dumps_is_reproduced_byte_for_byte() {
        let value = json!({"b": [1, 2.5, {"z": null, "a": "é\u{2603}\u{1F600}\n\t\"\\"}], "a": true, "é": false, "éa": 1, "aa": 0});
        assert_eq!(
            py_dumps(&value),
            "{\"a\": true, \"aa\": 0, \"b\": [1, 2.5, {\"a\": \"\\u00e9\\u2603\\ud83d\\ude00\\n\\t\\\"\\\\\", \"z\": null}], \"\\u00e9\": false, \"\\u00e9a\": 1}"
        );
        assert_eq!(
            py_dumps(&json!({"approved": true, "summary": "x ü"})),
            "{\"approved\": true, \"summary\": \"x \\u00fc\"}"
        );
    }

    proptest! {
        #[test]
        fn dumps_of_any_value_reads_back_equal(text in "\\PC{0,24}", n in any::<i64>(), flag in any::<bool>()) {
            let value = json!({"k": [text.clone(), n, flag, null], text: {"n": n}});
            let parsed: Value = serde_json::from_str(&py_dumps(&value)).unwrap();
            prop_assert_eq!(parsed, value);
        }

        #[test]
        fn a_field_change_turns_before_into_after(
            before in proptest::collection::btree_map("[a-d]", 0i64..4, 0..4),
            after in proptest::collection::btree_map("[a-d]", 0i64..4, 0..4),
        ) {
            let to_doc = |m: &std::collections::BTreeMap<String, i64>| -> Doc {
                m.iter().map(|(k, v)| (k.clone(), json!(v))).collect()
            };
            let (before, after) = (to_doc(&before), to_doc(&after));
            let mut folded = Value::Object(before.clone());
            if let Some(event) = json_put(card_entity::KIND, "c", Some(&before), &after)
                && let kordlet_types::Event::Fields(fields) = event.event
            {
                fields.apply_to(&mut folded);
            }
            prop_assert_eq!(folded, Value::Object(after));
        }
    }

    // --- create ---------------------------------------------------------------------------------------------------

    #[test]
    fn create_validates_the_request_in_v1s_order() {
        let mut w = World::new();
        let mut bad = |body: Value| w.create(body);
        let desc = "Describe the task in 1–20000 characters";
        assert_eq!(
            bad(json!({"project": "nope", "description": "x"})),
            refused("Project is not enrolled")
        );
        assert_eq!(
            bad(json!({"project": 5, "description": "x"})),
            refused("Project is not enrolled")
        );
        assert_eq!(bad(json!({"description": ""})), refused(desc));
        assert_eq!(bad(json!({"description": "   "})), refused(desc));
        assert_eq!(bad(json!({"description": 5})), refused(desc));
        assert_eq!(bad(json!({"description": "x".repeat(20001)})), refused(desc));
        assert_eq!(bad(json!({"description": null})), refused(desc));
        assert_eq!(
            bad(json!({"description": "ok", "title": 5})),
            refused("Card title must contain 1–240 characters")
        );
        assert_eq!(
            bad(json!({"description": "ok", "title": "t".repeat(241)})),
            refused("Card title must contain 1–240 characters")
        );
        assert_eq!(
            bad(json!({"description": "d".repeat(19990), "title": "t".repeat(20)})),
            refused("Combined task title and description exceed 20000 characters")
        );
        assert_eq!(
            bad(json!({"description": "ok", "lane": "done"})),
            refused("New cards start in Backlog or Plan")
        );
        assert_eq!(
            bad(json!({"description": "ok", "autopilot": "yes"})),
            refused("autopilot must be boolean")
        );
        assert_eq!(
            bad(json!({"description": "ok", "start_immediately": 1})),
            refused("start_immediately must be boolean")
        );
        assert_eq!(
            bad(json!({"description": "ok", "ci_autofix": null})),
            refused("ci_autofix must be boolean")
        );
        assert_eq!(
            bad(json!({"description": "ok", "ci_autofix": "true"})),
            refused("ci_autofix must be boolean")
        );
        assert_eq!(
            bad(json!({"description": "ok", "external_plan": {"tasks": []}, "base_commit": "abc"})),
            refused("External card plans require a valid base commit and plan")
        );
        assert_eq!(
            bad(json!({"description": "ok", "external_plan": {"tasks": []}, "base_commit": BASE})),
            refused("Planner must return between 1 and 12 tasks")
        );
        assert_eq!(
            bad(json!({"description": "ok", "target_branch": "a..b"})),
            refused("Invalid target branch")
        );
        assert_eq!(
            bad(json!({"description": "ok", "idempotency_key": ""})),
            refused("Invalid card idempotency key")
        );
        assert_eq!(
            bad(json!({"description": "ok", "idempotency_key": 4})),
            refused("Invalid card idempotency key")
        );
        assert_eq!(
            bad(json!({"description": "ok", "assignee": {"harness": "gemini"}})),
            refused("Card agent is not allowed for this project")
        );
        assert_eq!(
            bad(json!({"description": "ok", "assignee": {"extra": 1}})),
            refused("Invalid card agent assignment")
        );
        assert_eq!(
            bad(json!({"description": "ok", "assignee": "claude"})),
            refused("Invalid card agent assignment")
        );
    }

    #[test]
    fn create_refuses_an_archived_project_and_an_imported_one() {
        let mut w = World::new();
        w.view
            .put_setting(ARCHIVED_PROJECTS, json!({"demo": {"deleted_at": "x"}}));
        assert_eq!(
            w.create(json!({"description": "ok"})),
            refused("This project is deleted; restore it from Trash first")
        );
        let mut w = World::with_policy(json!({"authorization": "x", "history_only": true}));
        assert_eq!(
            w.create(json!({"description": "ok"})),
            refused("Imported projects accept manual To do drafts until source and verification checks are connected")
        );
        // A manual draft in the backlog is accepted.
        let card = w.create(json!({"description": "ok", "autopilot": false})).unwrap();
        assert_eq!(card["lane"], "backlog");
        assert_eq!(card["available_transitions"], json!([]));
        assert!(
            card["transition_blocked"]["plan"]
                .as_str()
                .unwrap()
                .starts_with("Connect source")
        );
    }

    #[test]
    fn the_only_project_and_the_default_project_are_used_when_none_is_named() {
        let mut w = World::new();
        assert_eq!(
            w.create(json!({"description": "ok", "start_immediately": false}))
                .unwrap()["project"],
            "demo"
        );
        let mut w = World::new();
        w.config
            .projects
            .insert("other".to_string(), json!({"authorization": "x"}));
        assert_eq!(
            w.create(json!({"description": "ok"})),
            refused("Project is not enrolled")
        );
        w.config.v1.insert("default_project".to_string(), json!("other"));
        assert_eq!(
            w.create(json!({"description": "ok", "start_immediately": false}))
                .unwrap()["project"],
            "other"
        );
    }

    #[test]
    fn a_new_card_has_the_v1_shape() {
        let mut w = World::new();
        let card = w
            .create(
                json!({"description": "  Add CSV export\nKeep filtering intact  ", "start_immediately": false,
                "assignee": {"harness": "claude"}}),
            )
            .unwrap();
        let raw = obj(w.view.entity(card_entity::KIND, &id_of(&card)).unwrap());
        assert_eq!(raw["title"], "Add CSV export");
        assert_eq!(raw["description"], "Add CSV export\nKeep filtering intact");
        assert_eq!(raw["lane"], "backlog");
        assert_eq!(raw["assignee"], json!({"harness": "claude"}));
        assert_eq!(raw["assignment_explicit"], true);
        assert_eq!(raw["completion_action"], "merge");
        assert_eq!(raw["ci_autofix"], true);
        assert_eq!(raw["revision"], 0);
        assert!(raw["run_id"].is_null() && raw["target_branch"].is_null());
        assert_eq!(raw["created_by"], "operator");
        assert_eq!(raw["terminal_permissions"], json!({"merge": true, "deploy": true}));
        assert_eq!(raw["created_at"], raw["updated_at"]);
        assert!(card["queued_for_auto"] == true && card["status"] == "queued");
        assert!(kordlet_types::ids::is_new_id(&id_of(&card)));
        assert!(id_of(&card).starts_with("card-"));
        // The default target is the project's default branch when merging is enrolled.
        let mut w = World::new();
        w.set_policy("default_branch", json!("main"));
        let card = w
            .create(json!({"description": "ok", "start_immediately": false}))
            .unwrap();
        assert_eq!(card["target_branch"], "main");
    }

    // AUTO-TITLE-01: a card made without a title gets a placeholder from its description's first sentence, at most
    // 70 characters cut at a word with "…", which its plan may rename; one made with a title keeps it as the owner's.
    #[test]
    fn a_card_without_a_title_gets_a_placeholder_from_its_first_sentence() {
        let mut w = World::new();
        let raw = |w: &World, card: &Doc| obj(w.view.entity(card_entity::KIND, &id_of(card)).unwrap());
        let card = w
            .create(
                json!({"description": "Add a CSV export to the reports page. Users ask for it every week.",
                "start_immediately": false}),
            )
            .unwrap();
        let stored = raw(&w, &card);
        assert_eq!(
            (&stored["title"], &stored[TITLE_SOURCE]),
            (&json!("Add a CSV export to the reports page"), &json!("derived"))
        );
        let card = w
            .create(
                json!({"title": "  CSV export ", "description": "Add a CSV export. Soon.",
                "start_immediately": false}),
            )
            .unwrap();
        let stored = raw(&w, &card);
        assert_eq!(
            (&stored["title"], &stored[TITLE_SOURCE]),
            (&json!("CSV export"), &json!("owner"))
        );
        let long = "é".repeat(130);
        let card = w
            .create(json!({"description": format!("{long}\nsecond"), "start_immediately": false}))
            .unwrap();
        assert_eq!(card["title"], json!(format!("{}…", "é".repeat(69))));
        let card = w
            .create(json!({"description": "a\u{2028}b", "start_immediately": false}))
            .unwrap();
        assert_eq!(card["title"], "a");
        // The request's identity keeps v1's title, the first line: retried, it is the same card.
        let body = json!({"description": "Fix the **login** page. It fails.", "start_immediately": false,
            "idempotency_key": "same-request"});
        let first = w.create(body.clone()).unwrap();
        assert_eq!(first["title"], "Fix the login page");
        assert_eq!(id_of(&w.create(body).unwrap()), id_of(&first));
    }

    #[test]
    fn a_placeholder_title_is_the_first_sentence_in_plain_words() {
        for (description, title) in [
            ("Add a CSV export", "Add a CSV export"),
            (
                "## Reports: add a **CSV** export\n\nMore detail",
                "Reports: add a CSV export",
            ),
            (
                "- [ ] Fix `snake_case` names in _the_ parser",
                "Fix snake_case names in the parser",
            ),
            (
                "> See [the export page](https://example.org/x) first. Then fix it",
                "See the export page first",
            ),
            (
                "```\nlet x = 1;\n```\nWhy does the build fail? It used to pass",
                "Why does the build fail?",
            ),
            (
                "Use the cache, e.g. the build one. Then",
                "Use the cache, e.g. the build one",
            ),
            ("Bump to v1.2.3 now", "Bump to v1.2.3 now"),
            ("Do the following:\n1. one", "Do the following"),
            ("1. Rename the exporter", "Rename the exporter"),
            ("修复登录页面。然后部署", "修复登录页面。"),
            ("~~old~~ new name", "old new name"),
            ("**", "**"),
        ] {
            assert_eq!(derived_title(description), title, "{description:?}");
        }
        let long = "Make the reports page export every visible column as a CSV file that opens in spreadsheets";
        let title = derived_title(long);
        assert_eq!(
            title,
            "Make the reports page export every visible column as a CSV file that…"
        );
        assert!(title.chars().count() <= DERIVED_TITLE_MAX);
        assert_eq!(derived_title(&"x".repeat(100)).chars().count(), DERIVED_TITLE_MAX);
    }

    #[test]
    fn a_plans_title_is_plain_words_of_at_most_60_characters() {
        assert_eq!(
            plan_title(Some(&json!("  CSV   export for reports. "))),
            Some("CSV export for reports".into())
        );
        assert_eq!(
            plan_title(Some(&json!("**Retry** `failed` uploads"))),
            Some("Retry failed uploads".into())
        );
        let long = "Export every visible column of the reports page as a CSV file for spreadsheets";
        let title = plan_title(Some(&json!(long))).unwrap();
        assert_eq!(title, "Export every visible column of the reports page as a CSV");
        assert!(title.chars().count() <= PLAN_TITLE_MAX);
        for nothing in [json!(""), json!("  . "), json!(null), json!(5), json!(["CSV"])] {
            assert_eq!(plan_title(Some(&nothing)), None, "{nothing}");
        }
        assert_eq!(plan_title(None), None);
    }

    // AUTO-TITLE-01: a changed title is the owner's, which no plan renames; editing anything else, or sending the title
    // back unchanged, keeps the source.
    #[test]
    fn an_edited_title_is_the_owners() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Add a CSV export. Soon.", "start_immediately": false}))
            .unwrap();
        let id = id_of(&card);
        let source = |w: &World| obj(w.view.entity(card_entity::KIND, &id).unwrap())[TITLE_SOURCE].clone();
        w.update(&id, json!({"description": "Add a CSV and a JSON export"}))
            .unwrap();
        assert_eq!(source(&w), "derived");
        w.update(&id, json!({"title": " Add a CSV export ", "autopilot": false}))
            .unwrap();
        assert_eq!(source(&w), "derived", "the same title sent back is not an edit");
        let edited = w.update(&id, json!({"title": "Exports"})).unwrap();
        assert_eq!(edited["title"], "Exports");
        assert_eq!(source(&w), "owner");
    }

    #[test]
    fn the_request_digest_matches_the_one_v1_stores() {
        let mut w = World::new();
        w.set_policy("default_branch", json!("main"));
        let body = json!({"description": "Add CSV export\nKeep filtering intact", "idempotency_key": "logical-card",
            "start_immediately": true, "title": "Add CSV export"});
        let d = w
            .run(|fake, ctx| {
                crate::board::card::create_with(
                    fake,
                    ctx,
                    &obj(body),
                    "operator",
                    &obj(json!({"merge": true, "deploy": true})),
                )
            })
            .unwrap();
        let receipt = d.idem.expect("a receipt").receipt;
        // sha256(json.dumps([project, title, description, None, "main", True, True, "backlog", None, None], sort_keys=True))
        let hex: String = receipt.digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "e333745194c4e693bcfacdf94f66500d2292f8e50e1e6c43750a2576f83f74fe");
        let mut w = World::new();
        w.set_policy("default_branch", json!("main"));
        let d = w
            .run(|fake, ctx| {
                let body = obj(
                    json!({"description": "Add CSV export\nKeep filtering intact", "idempotency_key": "k",
                    "ci_autofix": false, "title": "Add CSV export"}),
                );
                crate::board::card::create_with(
                    fake,
                    ctx,
                    &body,
                    "operator",
                    &obj(json!({"merge": true, "deploy": true})),
                )
            })
            .unwrap();
        let hex: String = d
            .idem
            .unwrap()
            .receipt
            .digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, "284fba722a98cf6894df7cb7466764310242e792029a1b361a3857f604ac2a57");
    }

    #[test]
    fn a_create_request_is_idempotent_and_a_changed_request_conflicts() {
        let mut w = World::new();
        let body = json!({"description": "One logical request", "idempotency_key": "logical-card"});
        let first = w.create(body.clone()).unwrap();
        let again = w.create(body.clone()).unwrap();
        assert_eq!(again["id"], first["id"]);
        assert_eq!(w.view.docs_of(&card_entity::KIND).count(), 1);
        assert_eq!(w.fake.called("submit"), 1);
        assert_eq!(
            w.create(json!({"description": "A different request", "idempotency_key": "logical-card"})),
            Err(Rejection::Conflict(
                "Card idempotency key was used for a different task".to_string()
            ))
        );
        assert_eq!(w.view.docs_of(&card_entity::KIND).count(), 1);
    }

    // The receipt is also kept as v1's own `board_submissions` row (the key itself, the card, the hex digest of v1's
    // `json.dumps(fields, sort_keys=True)`), which the mirror writes back at handback, and a key known only by such a
    // row (v1 created the card before a flip; this controller created it before a handback and a flip back) is a
    // replay or a conflict, never a second card.
    #[test]
    fn a_card_receipt_is_kept_as_v1s_row_and_a_v1_row_alone_answers_the_key() {
        let mut w = World::new();
        let body = json!({"description": "One logical request", "idempotency_key": "logical-card"});
        let first = w.create(body.clone()).unwrap();
        let row = crate::view::v1_receipt(&w.view, BOARD_SUBMISSIONS, "card_id", "logical-card").expect("v1's row");
        assert_eq!(row.response, first["id"].as_str().unwrap());
        let fields = json!([
            "demo",
            "One logical request",
            "One logical request",
            null,
            null,
            true,
            true,
            "backlog",
            null,
            null
        ]);
        assert_eq!(row.digest_hex, hex::encode(sha256(py_dumps(&fields).as_bytes())));
        let passthrough = w
            .view
            .entity(crate::view::V1_PASSTHROUGH, "board_submissions/[\"logical-card\"]")
            .unwrap();
        assert_eq!(passthrough["key"], json!(["logical-card"]));
        assert_eq!(
            passthrough["row"],
            json!({"id": "logical-card", "card_id": first["id"], "digest": row.digest_hex})
        );
        // Only v1's row: this controller's own receipt is not there.
        w.view.idem.clear();
        assert_eq!(w.create(body.clone()).unwrap()["id"], first["id"]);
        assert_eq!(
            w.create(json!({"description": "A different request", "idempotency_key": "logical-card"})),
            Err(Rejection::Conflict(
                "Card idempotency key was used for a different task".to_string()
            ))
        );
        assert_eq!(w.view.docs_of(&card_entity::KIND).count(), 1);
    }

    // The card digest is v1's `sha256(json.dumps(fields, sort_keys=True))`, so floats are written as Python's
    // `repr(float)`: `1e+16` and `1e-05`, not Rust's `1e16` and `1e-5`. Numbers in an external plan are part of it.
    #[test]
    fn the_card_digest_writes_numbers_as_python_does() {
        assert_eq!(
            py_dumps(&json!([1e16, 1e-5, 0.5, 3, -2.5e-7, 123456789012345680.0])),
            "[1e+16, 1e-05, 0.5, 3, -2.5e-07, 1.2345678901234568e+17]"
        );
        let mut w = World::new();
        let plan = json!({"summary": "S", "budget": 1e16, "ratio": 1e-5, "tasks": [{"id": "a", "title": "A",
            "prompt": "P", "harness": "codex", "depends_on": []}]});
        let body = json!({"description": "Numbers", "idempotency_key": "numbers", "external_plan": plan,
            "base_commit": BASE, "start_immediately": false});
        let card = w.create(body).unwrap();
        let row = crate::view::v1_receipt(&w.view, BOARD_SUBMISSIONS, "card_id", "numbers").expect("v1's row");
        assert_eq!(row.response, card["id"].as_str().unwrap());
        // The text v1 hashes for this request, written out.
        let python = format!(
            "[\"demo\", \"Numbers\", \"Numbers\", null, null, true, false, \"backlog\", {{\"budget\": 1e+16, \"ratio\": \
             1e-05, \"summary\": \"S\", \"tasks\": [{{\"depends_on\": [], \"harness\": \"codex\", \"id\": \"a\", \
             \"prompt\": \"P\", \"title\": \"A\"}}]}}, \"{BASE}\"]"
        );
        assert_eq!(row.digest_hex, hex::encode(sha256(python.as_bytes())));
    }

    #[test]
    fn a_projects_ci_autofix_that_is_not_a_boolean_refuses_a_card_that_does_not_set_its_own() {
        let mut w = World::new();
        let refused = Err(Rejection::BadRequest("ci_autofix must be boolean".to_string()));
        for odd in [json!("yes"), json!(null), json!(0)] {
            w.set_policy("ci_autofix", odd.clone());
            assert_eq!(
                w.create(json!({"description": "x", "start_immediately": false})),
                refused,
                "{odd}: v1 reads the project's value as it is and refuses a value that is not a boolean"
            );
            // The card's own value is the one that counts, and when it is valid the project's is not read.
            let own = w
                .create(json!({"description": "x", "ci_autofix": false, "start_immediately": false}))
                .unwrap();
            assert_eq!(own["ci_autofix"], false);
            assert_eq!(
                w.create(json!({"description": "x", "ci_autofix": "no", "start_immediately": false})),
                refused
            );
        }
        w.set_policy("ci_autofix", json!(false));
        let inherited = w
            .create(json!({"description": "x", "start_immediately": false}))
            .unwrap();
        assert_eq!(inherited["ci_autofix"], false);
    }

    #[test]
    fn the_ci_autofix_default_is_the_projects_and_does_not_invalidate_a_receipt() {
        let mut w = World::new();
        let enabled = w
            .create(json!({"description": "x", "idempotency_key": "flag", "start_immediately": false}))
            .unwrap();
        assert_eq!(enabled["ci_autofix"], true);
        assert!(matches!(
            w.create(
                json!({"description": "x", "ci_autofix": false, "idempotency_key": "flag", "start_immediately": false})
            ),
            Err(Rejection::Conflict(_))
        ));
        w.set_policy("ci_autofix", json!(false));
        let replay = w
            .create(json!({"description": "x", "idempotency_key": "flag", "start_immediately": false}))
            .unwrap();
        assert_eq!(
            replay["ci_autofix"], true,
            "a changed project default is not a new input"
        );
        let disabled = w.create(json!({"description": "y", "lane": "plan"})).unwrap();
        assert_eq!(disabled["ci_autofix"], false);
        let updated = w.update(&id_of(&disabled), json!({"ci_autofix": true})).unwrap();
        assert_eq!(updated["ci_autofix"], true);
        assert_eq!(w.run_doc(text(&disabled, "run_id").unwrap())["ci_autofix"], true);
        for value in [json!("true"), json!(1), json!(null)] {
            assert!(w.create(json!({"description": "z", "ci_autofix": value})).is_err());
        }
    }

    #[test]
    fn creating_a_card_records_it_in_the_journal() {
        let mut w = World::new();
        let d = w
            .run(|fake, ctx| {
                crate::board::card::create_with(
                    fake,
                    ctx,
                    &obj(json!({"description": "x", "start_immediately": false})),
                    "brain:b1",
                    &obj(json!({"merge": false, "deploy": false})),
                )
            })
            .unwrap();
        let kinds: Vec<String> = d.events.iter().map(|e| e.event.kind_name().to_string()).collect();
        assert_eq!(kinds, ["card.fields_set", "card.created"]);
        let id = d
            .events
            .iter()
            .find_map(|e| match &e.event {
                kordlet_types::Event::Fields(f) => Some(f.id.clone()),
                _ => None,
            })
            .unwrap();
        let raw = obj(w.view.entity(card_entity::KIND, &id).unwrap());
        assert_eq!(raw["created_by"], "brain:b1");
        assert_eq!(raw["terminal_permissions"], json!({"merge": false, "deploy": false}));
    }

    #[test]
    fn with_r5_an_internal_card_without_permissions_gets_neither_merge_nor_deploy() {
        let permissions = |flag: bool| {
            let mut w = World::new();
            w.flags.set(kordlet_types::Flag::R5TerminalPermissionDefault, flag);
            let d = w
                .run(|fake, ctx| {
                    crate::board::card::create_with(
                        fake,
                        ctx,
                        &obj(json!({"description": "x", "start_immediately": false})),
                        "internal",
                        &Doc::new(),
                    )
                })
                .unwrap();
            let id = d
                .events
                .iter()
                .find_map(|e| match &e.event {
                    kordlet_types::Event::Fields(f) => Some(f.id.clone()),
                    _ => None,
                })
                .unwrap();
            obj(w.view.entity(card_entity::KIND, &id).unwrap())["terminal_permissions"].clone()
        };
        assert_eq!(
            permissions(false),
            json!({"merge": true, "deploy": true}),
            "v1's default"
        );
        assert_eq!(permissions(true), json!({"merge": false, "deploy": false}));
    }

    // --- assignee -------------------------------------------------------------------------------------------------

    #[test]
    fn an_assigned_machine_must_support_the_project_and_the_agent() {
        let mut w = World::new();
        let ok = |w: &World, v: Value| assignee(&w.view, &w.config, "demo", Some(&v));
        assert_eq!(
            ok(&w, json!({"harness": "claude", "worker_id": "worker"})),
            Ok(json!({"harness": "claude", "worker_id": "worker"}))
        );
        // A machine that has not registered yet is accepted: the pin waits for it.
        assert_eq!(
            ok(&w, json!({"worker_id": "later"})),
            Ok(json!({"harness": "codex", "worker_id": "later"}))
        );
        assert_eq!(
            ok(&w, json!({"worker_id": "bad id"})),
            Err(Rejection::BadRequest("Invalid assigned worker".into()))
        );
        w.patch(crate::entities::worker::KIND, "worker", json!({"harnesses": ["codex"]}));
        assert_eq!(
            ok(&w, json!({"harness": "claude", "worker_id": "worker"})),
            Err(Rejection::BadRequest(
                "Assigned worker does not support this project and agent".into()
            ))
        );
        w.patch(
            crate::entities::worker::KIND,
            "worker",
            json!({"harnesses": ["claude"], "projects": ["other"]}),
        );
        assert!(ok(&w, json!({"harness": "claude", "worker_id": "worker"})).is_err());
        assert_eq!(
            assignee(&w.view, &w.config, "demo", None),
            Ok(json!({"harness": "codex"}))
        );
        assert_eq!(
            assignee(&w.view, &w.config, "demo", Some(&json!({}))),
            Ok(json!({"harness": "codex"}))
        );
    }

    // --- update ---------------------------------------------------------------------------------------------------

    fn backlog_card(w: &mut World) -> String {
        id_of(
            &w.create(json!({"description": "Editable task", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        )
    }

    #[test]
    fn update_rejects_what_v1_rejects() {
        let mut w = World::new();
        let id = backlog_card(&mut w);
        assert_eq!(
            w.update(&id, json!({"lane": "done"})),
            refused("Unsupported card fields")
        );
        assert_eq!(w.update(&id, json!({"title": ""})), refused("Invalid card title"));
        assert_eq!(
            w.update(&id, json!({"description": 5})),
            refused("Invalid card description")
        );
        assert_eq!(
            w.update(&id, json!({"autopilot": "no"})),
            refused("autopilot must be boolean")
        );
        assert_eq!(
            w.update(&id, json!({"assignee": {"harness": "x"}})),
            refused("Card agent is not allowed for this project")
        );
        assert_eq!(
            w.update(&id, json!({"target_branch": "a b"})),
            refused("Invalid target branch")
        );
        assert_eq!(w.update("missing", json!({"title": "t"})), Err(Rejection::NotFound));
        assert_eq!(w.update("bad id", json!({"title": "t"})), refused("Invalid card id"));
        let edited = w
            .update(
                &id,
                json!({"title": "  New title ", "description": "Different scope", "target_branch": "main",
                "assignee": {"harness": "claude"}, "autopilot": true}),
            )
            .unwrap();
        assert_eq!(edited["title"], "New title");
        assert_eq!(edited["target_branch"], "main");
        assert_eq!(edited["assignment_explicit"], true);
        assert_eq!(edited["autopilot"], true);
        assert_eq!(
            w.update(&id, json!({"target_branch": ""})).unwrap()["target_branch"],
            Value::Null
        );
    }

    #[test]
    fn update_protects_work_in_progress_and_finished_cards() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Busy", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        // Scope waits for the backlog once a run exists; the assignment waits for active work.
        assert_eq!(
            w.update(&id, json!({"title": "other"})),
            refused("Wait for active card work before changing its assignment or scope")
        );
        assert_eq!(w.update(&id, json!({"autopilot": true})).unwrap()["autopilot"], true);
        assert_eq!(w.run_doc(text(&card, "run_id").unwrap())["autopilot"], true);
        let job = w.claim().unwrap();
        w.finish(&job, false, "Failed", json!({}));
        assert_eq!(
            w.update(&id, json!({"title": "other"})),
            refused("Move the card to Backlog before changing its task scope")
        );
        w.patch(card_entity::KIND, &id, json!({"lane": "done"}));
        assert_eq!(
            w.update(&id, json!({"title": "other"})),
            refused("Completed cards are immutable; create a follow-up card")
        );
        // Trash and external management refuse every edit.
        let mut w = World::new();
        let id = backlog_card(&mut w);
        w.view.put_setting(
            &crate::board::trash::lifecycle_key(&id),
            json!({"restore_paused": true}),
        );
        assert_eq!(
            w.update(&id, json!({"title": "t"})),
            refused("Restore and explicitly restart the task before editing it")
        );
        let mut w = World::new();
        let id = backlog_card(&mut w);
        w.patch(card_entity::KIND, &id, json!({"managed_externally": true}));
        assert_eq!(w.update(&id, json!({"title": "t"})), refused(EXTERNAL_REASON));
        let mut w = World::with_policy(json!({"authorization": "x", "history_only": true}));
        let id = id_of(&w.create(json!({"description": "x", "autopilot": false})).unwrap());
        assert_eq!(
            w.update(&id, json!({"autopilot": true})),
            refused("Connect source and verification checks before enabling automatic work")
        );
    }

    #[test]
    fn update_clears_the_autopilot_throttle_stamp() {
        let mut w = World::new();
        let id = backlog_card(&mut w);
        let d = w.run(|_, ctx| update(ctx, &id, &obj(json!({"title": "t"})))).unwrap();
        assert_eq!(d.volatile.len(), 1);
        assert_eq!(
            (d.volatile[0].key.as_str(), d.volatile[0].value.clone()),
            (AUTO_CHECKED, None)
        );
    }

    // EMPTY-TARGET-PR-01 (owner, 2026-12-16): a new card still takes the project's default merge branch, but an
    // emptied target stays empty, whatever the project's default: Done then opens a pull request from the card's own
    // branch instead of merging (BRANCH-HONESTY-01 had stored the default merge branch here).
    #[test]
    fn clearing_the_target_branch_leaves_it_empty() {
        let mut w = World::new();
        w.set_policy("default_branch", json!("main"));
        w.set_policy("default_target_branch", json!("releases/v1.7.0"));
        w.set_policy("merge_branches", json!(["releases/v1.7.0", "main"]));
        let id = backlog_card(&mut w);
        assert_eq!(w.card(&id)["target_branch"], "releases/v1.7.0");
        assert_eq!(
            w.update(&id, json!({"target_branch": "main"})).unwrap()["target_branch"],
            "main"
        );
        for cleared in [json!(""), Value::Null] {
            w.update(&id, json!({"target_branch": "main"})).unwrap();
            let edited = w.update(&id, json!({"target_branch": cleared})).unwrap();
            assert_eq!(edited["target_branch"], Value::Null);
        }
        w.unset_policy("default_target_branch");
        assert_eq!(
            w.update(&id, json!({"target_branch": ""})).unwrap()["target_branch"],
            Value::Null
        );
        assert_eq!(
            w.update(&id, json!({"target_branch": "releases/v1.7.0"})).unwrap()["target_branch"],
            "releases/v1.7.0"
        );
        assert!(w.update(&id, json!({"target_branch": "-bad"})).is_err());
    }

    // BRANCH-HONESTY-01: while a step of the run is queued or running the card says what holds it and what it locks,
    // every lane it cannot move to says why, and stopping the run cancels a queued step that never started, keeps the
    // finished ones, restarts nothing and unlocks the target branch and the moves to To do and Plan.
    #[test]
    fn a_queued_or_running_step_locks_the_target_and_the_moves_until_the_run_is_stopped() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Retarget me", "autopilot": true, "lane": "plan", "target_branch": "main"}))
            .unwrap();
        let id = id_of(&card);
        let run_id = text(&card, "run_id").unwrap().to_string();
        let queued = w.card(&id);
        assert_eq!(queued["active_step"]["stage"], "plan");
        assert_eq!(queued["active_step"]["status"], "queued");
        assert_eq!(
            queued["edit_blocked"],
            "Plan is queued; the agent and target branch can change once it finishes or the run is stopped"
        );
        assert_eq!(queued["available_transitions"], json!([]));
        let blocked = queued["transition_blocked"].as_object().unwrap();
        assert_eq!(blocked.len(), 6);
        assert_eq!(blocked["backlog"], "Plan is queued; stop the run to move this task");
        assert_eq!(blocked["plan"], "Plan is queued; stop the run to move this task");
        assert_eq!(blocked["implement"], "Plan is queued; stages run in order");
        assert_eq!(
            w.mv(&id, "backlog"),
            Err(Rejection::Conflict(
                "Plan is queued; stop the run to move this task".into()
            ))
        );
        // Only the mode can change, as the refusal of every other field says.
        assert_eq!(
            w.update(&id, json!({"target_branch": "dev"})),
            refused("Wait for active card work before changing its assignment or scope")
        );
        assert_eq!(w.update(&id, json!({"autopilot": false})).unwrap()["autopilot"], false);
        let job = w.claim().expect("the plan step");
        let running = w.card(&id);
        assert_eq!(running["active_step"]["status"], "running");
        assert_eq!(running["active_step"]["worker_id"], "worker");
        assert_eq!(
            running["transition_blocked"]["backlog"],
            "Plan is running; stop the run to move this task"
        );
        // Plan finishes and Implement is queued when the owner stops the run: the finished plan step is kept, and the
        // queued step, which no worker had started, is cancelled.
        w.finish(&job, true, &World::plan_json("claude"), json!({}));
        assert!(w.card(&id).get("edit_blocked").is_none());
        w.update(&id, json!({"autopilot": true})).unwrap();
        w.mv(&id, "implement").unwrap();
        assert_eq!(
            w.card(&id)["edit_blocked"],
            "Implement is queued; the agent and target branch can change once it finishes or the run is stopped"
        );
        w.run(|_, ctx| {
            let run = ctx.view.run(&run_id).ok_or(Rejection::NotFound)?;
            crate::operator::cancel(ctx, &run)
        })
        .unwrap();
        let steps: Vec<(String, String)> = w
            .steps(&run_id)
            .iter()
            .map(|s| {
                (
                    text(s, "stage").unwrap().to_string(),
                    text(s, "status").unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("plan".into(), "succeeded".into()),
                ("implement".into(), "cancelled".into())
            ]
        );
        let after = w.card(&id);
        assert_eq!(after["status"], "cancelled");
        assert!(after.get("active_step").is_none() && after.get("edit_blocked").is_none());
        assert_eq!(after["available_transitions"], json!(["backlog", "plan"]));
        assert_eq!(
            after["transition_blocked"]["implement"],
            "From here this task can move only to To do or Plan"
        );
        assert!(w.claim().is_none(), "a stopped run restarts nothing, autopilot or not");
        assert_eq!(
            w.update(&id, json!({"target_branch": "dev"})).unwrap()["target_branch"],
            "dev"
        );
        // Plan starts a new run with the new target; the stopped one is kept in the card's history.
        let restarted = w.mv(&id, "plan").unwrap();
        assert_ne!(text(&restarted, "run_id"), Some(run_id.as_str()));
        assert_eq!(restarted["run_history"], json!([run_id]));
        assert_eq!(w.run_doc(text(&restarted, "run_id").unwrap())["target_branch"], "dev");
    }

    #[test]
    fn every_lane_a_card_cannot_move_to_says_why() {
        use crate::entities::run::RunStatus;
        let mut w = World::new();
        let fresh = backlog_card(&mut w);
        let card = w.card(&fresh);
        assert_eq!(card["transition_blocked"]["implement"], "A task starts with Plan");
        assert!(card["transition_blocked"].get("plan").is_none());
        let card = w
            .create(json!({"description": "Status table", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let run_id = text(&card, "run_id").unwrap().to_string();
        let step = text(&w.steps(&run_id)[0], "id").unwrap().to_string();
        for step_status in ["queued", "running", "succeeded"] {
            w.patch(crate::entities::step::KIND, &step, json!({"status": step_status}));
            for status in RunStatus::ALL.map(RunStatus::as_str) {
                for lane in LANES {
                    w.patch(crate::entities::run::KIND, &run_id, json!({"status": status}));
                    w.patch(card_entity::KIND, &id, json!({"lane": lane}));
                    let shown = w.card(&id);
                    for target in LANES {
                        if map_list(&shown, "available_transitions").iter().any(|l| l == target) {
                            continue;
                        }
                        let reason = shown["transition_blocked"][target].as_str().unwrap_or_default();
                        assert!(
                            !reason.is_empty(),
                            "{target} from {lane} at {status}/{step_status}: {shown:?}"
                        );
                    }
                }
            }
        }
        w.patch(crate::entities::step::KIND, &step, json!({"status": "succeeded"}));
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "planned"}));
        w.patch(card_entity::KIND, &id, json!({"lane": "plan"}));
        assert_eq!(
            w.card(&id)["transition_blocked"]["review"],
            "From here this task can move only to To do, Plan or Implement"
        );
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "completed"}));
        w.patch(card_entity::KIND, &id, json!({"lane": "done"}));
        assert_eq!(
            w.card(&id)["transition_blocked"]["plan"],
            "This task is done; create a follow-up task for more work"
        );
        // A step that publishes is waited for, not stopped.
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "merging"}));
        w.patch(card_entity::KIND, &id, json!({"lane": "review"}));
        w.patch(
            crate::entities::step::KIND,
            &step,
            json!({"status": "running", "stage": "merge"}),
        );
        assert_eq!(
            w.card(&id)["transition_blocked"]["backlog"],
            "Merge is running; wait for it to finish"
        );
        // A run with nothing queued or running that still offers no move says what it is waiting on.
        w.patch(crate::entities::step::KIND, &step, json!({"status": "succeeded"}));
        assert_eq!(
            w.card(&id)["transition_blocked"]["plan"],
            "The run is merging; no move is available until it settles"
        );
    }

    // --- the public card ------------------------------------------------------------------------------------------

    fn transitions_at(w: &mut World, id: &str, run: Value, lane: &str) -> Vec<String> {
        let run_id = text(&w.card(id), "run_id").unwrap_or_default().to_string();
        w.patch(crate::entities::run::KIND, &run_id, run);
        w.patch(card_entity::KIND, id, json!({"lane": lane}));
        w.card(id)["available_transitions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    }

    #[test]
    fn available_transitions_follow_the_runs_status() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Status table", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let mut at = |status: &str, lane: &str| transitions_at(&mut w, &id, json!({"status": status}), lane);
        assert_eq!(at("planning", "plan"), Vec::<String>::new());
        assert_eq!(at("failed", "plan"), ["backlog", "plan"]);
        assert_eq!(at("failed", "implement"), ["backlog", "plan", "implement"]);
        assert_eq!(at("failed", "test"), ["backlog", "plan", "test"]);
        assert_eq!(at("failed", "review"), ["backlog", "plan", "review"]);
        assert_eq!(at("blocked", "review"), ["backlog", "plan"]);
        assert_eq!(at("cancelled", "plan"), ["backlog", "plan"]);
        assert_eq!(at("planned", "plan"), ["backlog", "plan", "implement"]);
        assert_eq!(at("implemented", "implement"), ["backlog", "plan", "test"]);
        assert_eq!(at("tested", "test"), ["backlog", "plan", "review"]);
        assert_eq!(at("verified", "review"), ["backlog", "plan"]);
        assert_eq!(at("completed", "done"), Vec::<String>::new());
        // No run: only Plan.
        let fresh = id_of(
            &w.create(json!({"description": "No run", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        assert_eq!(w.card(&fresh)["available_transitions"], json!(["plan"]));
        assert_eq!(
            w.card(&fresh)["retry"],
            json!({"available": false, "reason": "This card has not started"})
        );
    }

    // PARKED-RETRY-01: a card whose run parked (automatic recovery stopped) can be started again from Plan or put
    // back, like a blocked one, instead of offering no lane at all.
    #[test]
    fn a_parked_card_can_be_started_again_from_plan_or_put_back() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Parked", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        assert_eq!(
            transitions_at(&mut w, &id, json!({"status": "parked"}), "implement"),
            ["backlog", "plan"]
        );
    }

    #[test]
    fn a_deleted_or_restored_paused_card_offers_only_what_trash_allows() {
        let mut w = World::new();
        let id = backlog_card(&mut w);
        w.view.put_setting(
            &crate::board::trash::lifecycle_key(&id),
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        let deleted = w.card(&id);
        assert_eq!(deleted["status"], "deleted");
        assert_eq!(deleted["available_transitions"], json!([]));
        assert_eq!(deleted["autopilot"], false);
        assert_eq!(
            deleted["mutation_blocked"],
            "This task is in Trash. Restore it before requesting work."
        );
        assert_eq!(deleted["transition_blocked"].as_object().unwrap().len(), 6);
        assert_eq!(deleted["followup_actions"]["merge"]["available"], false);
        assert_eq!(deleted["deletion"], json!({"status": "hidden", "active_job_ids": []}));
        w.view.put_setting(
            &crate::board::trash::lifecycle_key(&id),
            json!({"deleted_at": null, "restore_paused": true}),
        );
        let paused = w.card(&id);
        assert_eq!(paused["status"], "restored_paused");
        assert_eq!(paused["available_transitions"], json!(["plan"]));
        assert_eq!(paused["transition_blocked"].as_object().unwrap().len(), 5);
        assert!(paused["transition_blocked"].get("plan").is_none());
    }

    #[test]
    fn a_card_managed_elsewhere_is_read_only() {
        let mut w = World::new();
        let id = backlog_card(&mut w);
        w.patch(
            card_entity::KIND,
            &id,
            json!({"managed_externally": true, "origin": {"source": "agent_hub"}}),
        );
        let external = w.card(&id);
        assert_eq!(external["read_only"], true);
        assert_eq!(external["mutation_blocked"], EXTERNAL_REASON);
        assert_eq!(external["available_transitions"], json!([]));
        assert!(external["run_id"].is_null() && external["started_at"].is_null());
        w.patch(card_entity::KIND, &id, json!({"origin": {"source": "session_history"}}));
        assert_eq!(w.card(&id)["mutation_blocked"], HISTORY_REASON);
        // A history discussion is shown only when it is this card's own.
        w.view.put_setting(
            &format!("history_followup:{id}"),
            json!({"run_id": "run-h", "status": "x"}),
        );
        assert!(w.card(&id).get("followup").is_none());
        w.view.put(
            &crate::entities::run::Run::from_v1(
                &json!({"id": "run-h", "project": "demo", "kind": "session_history", "source_card_id": id}),
            )
            .unwrap(),
        );
        assert_eq!(w.card(&id)["followup"]["run_id"], "run-h");
    }

    #[test]
    fn the_current_stage_is_dispatched_and_started_only_by_its_own_lease_and_action() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Signals", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let queued = w.card(&id);
        assert!(queued["current_stage_dispatched_at"].is_null() && queued["current_stage_started_at"].is_null());
        assert_eq!(queued["active_jobs"][0]["status"], "queued");
        let job = w.claim().unwrap();
        let view = |w: &World, actions: Vec<RunAction>| {
            let raw = raw_in(&w.view, &id).unwrap();
            public(
                &w.view,
                &w.config,
                w.now,
                raw,
                &PublicInputs {
                    actions,
                    ..PublicInputs::default()
                },
            )
            .unwrap()
        };
        let dispatched = view(&w, vec![]);
        assert!(dispatched["current_stage_dispatched_at"].as_str().is_some());
        assert!(dispatched["current_stage_started_at"].is_null());
        assert!(dispatched["first_action_at"].is_null());
        let stamp = now_text(w.now.add_us(5 * TsUs::SECOND));
        let action = RunAction {
            created_at: stamp.clone(),
            job_id: text(&job, "id").map(str::to_string),
            worker_id: Some("worker".to_string()),
        };
        let started = view(&w, vec![action.clone()]);
        assert_eq!(started["current_stage_started_at"], stamp);
        assert_eq!(started["first_action_at"], started["started_at"]);
        assert!(
            started["active_jobs"][0].get("lease_token").is_none() && started["active_jobs"][0].get("prompt").is_none()
        );
        // An action from another worker, or from before this attempt began, is not this stage's start.
        let foreign = RunAction {
            worker_id: Some("elsewhere".into()),
            ..action.clone()
        };
        assert!(view(&w, vec![foreign])["current_stage_started_at"].is_null());
        let stale = RunAction {
            created_at: now_text(w.now.add_us(-5 * TsUs::SECOND)),
            ..action
        };
        let shown = view(&w, vec![stale]);
        assert!(shown["current_stage_started_at"].is_null());
        assert!(
            shown["first_action_at"].as_str().is_some(),
            "the first action of the run still counts"
        );
        // A step requeued after losing its lease is not dispatched any more.
        w.patch(
            crate::entities::step::KIND,
            text(&job, "id").unwrap(),
            json!({"status": "queued", "worker_id": null}),
        );
        assert!(view(&w, vec![])["current_stage_dispatched_at"].is_null());
    }

    #[test]
    fn a_step_moved_to_another_agent_by_automatic_recovery_is_still_the_cards_active_step() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Signals", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let run = text(&card, "run_id").unwrap().to_string();
        let job = w.claim().unwrap();
        let job_id = text(&job, "id").unwrap().to_string();
        // An implementation that timed out on Claude: the automatic failover requeues it on Codex and leaves the run
        // in v1's plain `running` (`recovery::wrapper`), with the card still in the Implement lane.
        w.patch(card_entity::KIND, &id, json!({"lane": "implement"}));
        w.patch(crate::entities::run::KIND, &run, json!({"status": "running"}));
        w.patch(
            crate::entities::step::KIND,
            &job_id,
            json!({"stage": "implement", "harness": "codex", "status": "queued", "worker_id": null}),
        );
        let requeued = w.card(&id);
        assert_eq!(requeued["status"], "running");
        assert_eq!(requeued["active_jobs"].as_array().map(Vec::len), Some(1));
        assert_eq!(requeued["active_jobs"][0]["id"], job_id.as_str());
        assert_eq!(requeued["active_jobs"][0]["status"], "queued");
        assert_eq!(requeued["active_jobs"][0]["harness"], "codex");
        assert!(requeued["current_stage_dispatched_at"].is_null());
        // Codex's attempt starts: the card names Codex and the stage is dispatched.
        w.patch(
            crate::entities::step::KIND,
            &job_id,
            json!({"status": "running", "worker_id": "worker", "started_at": now_text(w.now)}),
        );
        let moved = w.card(&id);
        assert_eq!(moved["active_jobs"][0]["status"], "running");
        assert_eq!(moved["active_jobs"][0]["harness"], "codex");
        assert!(moved["current_stage_dispatched_at"].as_str().is_some());
        // A merge retried by recovery runs in the Review lane.
        w.patch(card_entity::KIND, &id, json!({"lane": "review"}));
        w.patch(crate::entities::step::KIND, &job_id, json!({"stage": "merge"}));
        assert_eq!(w.card(&id)["active_jobs"][0]["stage"], "merge");
        // Outside a stage's lane a plain `running` names no stage.
        w.patch(card_entity::KIND, &id, json!({"lane": "backlog"}));
        assert_eq!(w.card(&id)["active_jobs"], json!([]));
    }

    #[test]
    fn the_card_carries_the_runs_recorded_status_as_copies() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Recovering", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let run = text(&card, "run_id").unwrap().to_string();
        let recovery = json!({"status": "waiting", "reason_code": "worker_unavailable", "summary": "Waiting for an eligible worker"});
        w.patch(
            crate::entities::run::KIND,
            &run,
            json!({"recovery": recovery, "ci_recovery": {"status": "running"},
            "publication": {"status": "pending"}, "deployments": [1, 2, 3, 4, 5, 6, 7, 8], "deployment": {"x": 1},
            "approvals": [{"status": "pending", "id": "a"}, {"status": "approved", "id": "b"}]}),
        );
        let shown = w.card(&id_of(&card));
        assert_eq!(shown["recovery"], recovery);
        assert_eq!(shown["ci_recovery"], json!({"status": "running"}));
        assert_eq!(shown["publication"], json!({"status": "pending"}));
        assert_eq!(shown["deployments"], json!([3, 4, 5, 6, 7, 8]));
        assert_eq!(shown["pending_approvals"], json!([{"status": "pending", "id": "a"}]));
        // The run itself is untouched by reading the card.
        assert_eq!(w.run_doc(&run)["recovery"], recovery);
    }

    #[test]
    fn the_owners_computed_parts_are_placed_on_the_card_and_left_out_when_absent() {
        let mut w = World::new();
        let id = backlog_card(&mut w);
        let raw = raw_in(&w.view, &id).unwrap();
        let bare = public(&w.view, &w.config, w.now, raw.clone(), &PublicInputs::default()).unwrap();
        assert!(bare.get("attention").is_none() && bare.get("followup_actions").is_none());
        let extra = PublicInputs {
            attention: Some(json!({"level": "info"})),
            retry: Some(json!({"available": true})),
            ..PublicInputs::default()
        };
        let card = public(&w.view, &w.config, w.now, raw, &extra).unwrap();
        assert_eq!(card["attention"], json!({"level": "info"}));
        assert_eq!(card["queued_for_auto"], false);
    }

    // --- the board ------------------------------------------------------------------------------------------------

    fn history_card(w: &mut World, id: &str, at: &str, title: &str, extra: Value) {
        let mut card = json!({"id": id, "project": "demo", "title": title, "description": "Imported conversation", "lane": "done",
            "assignee": {"harness": "codex"}, "created_at": at, "updated_at": at, "managed_externally": true,
            "origin": {"source": "session_history", "provider": "codex", "project_path": "/home/user/demo"}});
        if let (Some(base), Some(more)) = (card.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        w.view.put(&crate::entities::card::Card::from_v1(&card).unwrap());
    }

    fn listing(w: &World, query: &BoardQuery) -> Result<Value, Rejection> {
        board_listing(&w.view, &w.config, w.now, query, &[], &|_| PublicInputs::default())
    }

    #[test]
    fn the_board_validates_its_query() {
        let w = World::new();
        let bad = |q: BoardQuery| listing(&w, &q).unwrap_err();
        let msg = |m: &str| Rejection::BadRequest(m.to_string());
        assert_eq!(
            bad(BoardQuery {
                limit: json!(0),
                ..BoardQuery::default()
            }),
            msg("Board page limit must be 1–100")
        );
        assert_eq!(
            bad(BoardQuery {
                limit: json!(101),
                ..BoardQuery::default()
            }),
            msg("Board page limit must be 1–100")
        );
        assert_eq!(
            bad(BoardQuery {
                limit: json!(true),
                ..BoardQuery::default()
            }),
            msg("Board page limit must be 1–100")
        );
        assert_eq!(
            bad(BoardQuery {
                limit: json!("1000"),
                ..BoardQuery::default()
            }),
            msg("Board page limit must be 1–100")
        );
        assert_eq!(
            bad(BoardQuery {
                cursor: Some(json!("-1")),
                ..BoardQuery::default()
            }),
            msg("Invalid board history cursor")
        );
        assert_eq!(
            bad(BoardQuery {
                cursor: Some(json!(5)),
                ..BoardQuery::default()
            }),
            msg("Invalid board history cursor")
        );
        assert_eq!(
            bad(BoardQuery {
                cursor: Some(json!("1000001")),
                ..BoardQuery::default()
            }),
            msg("Invalid board history cursor")
        );
        assert_eq!(
            bad(BoardQuery {
                include_history: json!("yes"),
                ..BoardQuery::default()
            }),
            msg("History visibility must be boolean")
        );
        assert_eq!(
            bad(BoardQuery {
                search: Some(json!("a\nb")),
                ..BoardQuery::default()
            }),
            msg("Board search must contain at most 200 printable characters")
        );
        assert_eq!(
            bad(BoardQuery {
                search: Some(json!("x".repeat(201))),
                ..BoardQuery::default()
            }),
            msg("Board search must contain at most 200 printable characters")
        );
        assert_eq!(
            bad(BoardQuery {
                project: Some("nope".into()),
                ..BoardQuery::default()
            }),
            msg("Project is not enrolled")
        );
        assert!(
            listing(
                &w,
                &BoardQuery {
                    limit: json!("100"),
                    cursor: Some(json!("0")),
                    ..BoardQuery::default()
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn the_board_lists_current_cards_then_a_page_of_history() {
        let mut w = World::new();
        let current = id_of(
            &w.create(json!({"description": "Current task", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        for n in 0..5 {
            history_card(
                &mut w,
                &format!("hist-{n}"),
                &format!("2026-01-0{}T00:00:00Z", n + 1),
                &format!("Talk {n}"),
                json!({}),
            );
        }
        let board = listing(
            &w,
            &BoardQuery {
                limit: json!(2),
                ..BoardQuery::default()
            },
        )
        .unwrap();
        let ids: Vec<&str> = board["cards"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["id"].as_str())
            .collect();
        assert_eq!(ids, [current.as_str(), "hist-4", "hist-3"]);
        assert_eq!(
            (
                board["total"].clone(),
                board["history_total"].clone(),
                board["next_cursor"].clone()
            ),
            (json!(6), json!(5), json!("2"))
        );
        assert_eq!(board["lanes"], json!(LANES));
        let next = listing(
            &w,
            &BoardQuery {
                limit: json!(2),
                cursor: Some(json!("2")),
                ..BoardQuery::default()
            },
        )
        .unwrap();
        let ids: Vec<&str> = next["cards"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["id"].as_str())
            .collect();
        assert_eq!(ids, [current.as_str(), "hist-2", "hist-1"]);
        let last = listing(
            &w,
            &BoardQuery {
                limit: json!(2),
                cursor: Some(json!("4")),
                ..BoardQuery::default()
            },
        )
        .unwrap();
        assert_eq!(last["cards"].as_array().unwrap().len(), 2);
        assert!(last["next_cursor"].is_null());
        let without = listing(
            &w,
            &BoardQuery {
                include_history: json!(false),
                ..BoardQuery::default()
            },
        )
        .unwrap();
        assert_eq!(without["cards"].as_array().unwrap().len(), 1);
        assert_eq!(without["next_cursor"], "0");
    }

    #[test]
    fn the_board_hides_trash_archived_projects_workspaces_and_other_projects() {
        let mut w = World::new();
        w.config
            .projects
            .insert("other".to_string(), json!({"authorization": "x"}));
        let kept = id_of(
            &w.create(
                json!({"project": "demo", "description": "Kept", "autopilot": false, "start_immediately": false}),
            )
            .unwrap(),
        );
        let gone = id_of(
            &w.create(
                json!({"project": "demo", "description": "Trashed", "autopilot": false, "start_immediately": false}),
            )
            .unwrap(),
        );
        w.view.put_setting(
            &crate::board::trash::lifecycle_key(&gone),
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        history_card(
            &mut w,
            "hist-ws",
            "2026-01-01T00:00:00Z",
            "Worker state",
            json!({"origin": {"source": "session_history", "project_path": "/x/KordletWorktrees/y"}}),
        );
        history_card(&mut w, "hist-ok", "2026-01-02T00:00:00Z", "Owner folder", json!({}));
        history_card(
            &mut w,
            "other-card",
            "2026-01-03T00:00:00Z",
            "Other",
            json!({"project": "other"}),
        );
        fn ids(w: &World, q: &BoardQuery) -> Vec<String> {
            listing(w, q).unwrap()["cards"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| id_of(&doc_of(c.clone())))
                .collect()
        }
        assert_eq!(
            ids(&w, &BoardQuery::default()),
            [kept.clone(), "other-card".to_string(), "hist-ok".to_string()]
        );
        let scoped = BoardQuery {
            project: Some("demo".into()),
            ..BoardQuery::default()
        };
        assert_eq!(ids(&w, &scoped), [kept.clone(), "hist-ok".to_string()]);
        let allowed = BoardQuery {
            allowed_projects: Some(vec!["other".into()]),
            ..BoardQuery::default()
        };
        assert_eq!(ids(&w, &allowed), ["other-card".to_string()]);
        let none = BoardQuery {
            allowed_projects: Some(vec![]),
            ..BoardQuery::default()
        };
        assert!(ids(&w, &none).is_empty());
        w.view.put_setting(ARCHIVED_PROJECTS, json!({"other": {}}));
        assert_eq!(ids(&w, &BoardQuery::default()), [kept, "hist-ok".to_string()]);
    }

    #[test]
    fn board_search_looks_in_titles_descriptions_agents_and_origins_and_filters_drafts() {
        let mut w = World::new();
        let csv = id_of(
            &w.create(json!({"description": "Add CSV export", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        w.create(json!({"description": "Fix login", "autopilot": false, "start_immediately": false}))
            .unwrap();
        history_card(&mut w, "hist-1", "2026-01-01T00:00:00Z", "Talk", json!({}));
        let drafts = [
            json!({"id": "d1", "title": "CSV plan", "messages": [{"text": "first"}], "status": "ready", "plan": {"tasks": [1, 2]}, "extra": 1}),
            json!({"id": "d2", "title": "Other", "messages": [{"text": "csv in the first message"}], "status": "thinking"}),
            json!({"id": "d3", "title": "Done", "messages": [{"text": "csv"}], "status": "committed"}),
            json!({"id": "d4", "title": "Unrelated", "messages": [{"text": "nothing"}], "status": "ready"}),
        ];
        let search = |q: &str| {
            let query = BoardQuery {
                search: Some(json!(q)),
                ..BoardQuery::default()
            };
            board_listing(&w.view, &w.config, w.now, &query, &drafts, &|_| PublicInputs::default()).unwrap()
        };
        let found = search("  CSV ");
        assert_eq!(found["cards"].as_array().unwrap().len(), 1);
        assert_eq!(found["cards"][0]["id"], csv.as_str());
        let draft_ids: Vec<&str> = found["brainstorms"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["id"].as_str())
            .collect();
        assert_eq!(draft_ids, ["d1", "d2"]);
        assert_eq!(found["brainstorms"][0]["task_count"], 2);
        assert!(found["brainstorms"][0].get("extra").is_none());
        assert_eq!(
            search("codex")["cards"].as_array().unwrap().len(),
            3,
            "the agent harness and the origin provider count"
        );
        assert_eq!(search("/home/user")["cards"][0]["id"], "hist-1");
        assert_eq!(search("zzz")["cards"].as_array().unwrap().len(), 0);
    }

    // --- cards from a brainstorm ----------------------------------------------------------------------------------

    fn draft(extra: Value) -> Doc {
        let mut d = obj(
            json!({"id": "draft-1", "project": "demo", "brain_harness": "claude", "autopilot": false,
            "revision": 3}),
        );
        d.extend(obj(extra));
        d
    }

    fn plan() -> Doc {
        obj(json!({"summary": "S", "tasks": [
            {"id": "a", "title": "First", "prompt": "Do the first part", "depends_on": [], "acceptance_criteria": ["It works", "It is fast"]},
            {"id": "b", "title": "Second", "prompt": "Do the second part", "depends_on": ["a"], "acceptance_criteria": []}]}))
    }

    fn approve(
        w: &mut World,
        draft: &Doc,
        context: &crate::command::run::ActionContext,
    ) -> Result<Vec<Doc>, Rejection> {
        let decision = w.run(|_, ctx| commit_brainstorm(ctx, draft, &plan(), context))?;
        let Reply::V1(value) = decision.reply else {
            panic!("a reply")
        };
        Ok(value["cards"].as_array().unwrap().iter().cloned().map(doc_of).collect())
    }

    #[test]
    fn an_approved_plan_becomes_linked_backlog_cards() {
        let mut w = World::new();
        w.set_policy("default_branch", json!("main"));
        let cards = approve(&mut w, &draft(json!({})), &crate::command::run::ActionContext::owner()).unwrap();
        assert_eq!(cards.len(), 2);
        let (first, second) = (&cards[0], &cards[1]);
        assert_eq!(first["title"], "First");
        assert_eq!(
            first["description"],
            "Do the first part\n\nAcceptance criteria:\n- It works\n- It is fast"
        );
        assert_eq!(second["description"], "Do the second part");
        assert_eq!(second["depends_on_cards"], json!([first["id"]]));
        assert_eq!(first["depends_on_cards"], json!([]));
        assert_eq!(
            (
                first["lane"].clone(),
                first["autopilot"].clone(),
                first["revision"].clone()
            ),
            (json!("backlog"), json!(false), json!(0))
        );
        assert_eq!(
            first["origin"],
            json!({"source": "brainstorm", "draft_id": "draft-1", "task_id": "a", "revision": 3})
        );
        assert_eq!(first["approved_plan_task"]["id"], "a");
        assert_eq!(first["assignee"], json!({"harness": "claude"}));
        assert_eq!(first["assignment_explicit"], false);
        assert_eq!(first["target_branch"], "main");
        assert_eq!(first["created_by"], "operator");
        assert_eq!(first["terminal_permissions"], json!({"merge": true, "deploy": true}));
        // They are stored, and no run was made.
        let stored = obj(w.view.entity(card_entity::KIND, first["id"].as_str().unwrap()).unwrap());
        assert!(stored["run_id"].is_null());
        assert_eq!(w.view.docs_of(&card_entity::KIND).count(), 2);
        assert_eq!(w.fake.called("submit"), 0);
    }

    #[test]
    fn plan_dedupe_holds_a_card_that_repeats_an_open_one_records_every_check_and_the_owner_starts_it_anyway() {
        let existing = |w: &mut World| {
            let card = json!({"id": "card-old", "project": "demo", "title": "First", "lane": "implement",
                "target_branch": "main", "description": "x"});
            w.view.put(&card_entity::Card::from_v1(&card).unwrap());
        };
        // Flag off: v1's cards, no record.
        let mut off = World::new();
        off.set_policy("default_branch", json!("main"));
        existing(&mut off);
        let cards = approve(
            &mut off,
            &draft(json!({"autopilot": true})),
            &crate::command::run::ActionContext::owner(),
        )
        .unwrap();
        assert_eq!(
            (cards[0]["lane"].clone(), cards[0].get(crate::dedupe::RECORD)),
            (json!("backlog"), None)
        );

        let mut w = World::new();
        w.flags.set(kordlet_types::Flag::PlanDedupe, true);
        w.set_policy("default_branch", json!("main"));
        existing(&mut w);
        let said = json!([{"role": "assistant", "text": "Searched git log on main and rg First"}]);
        let cards = approve(
            &mut w,
            &draft(json!({"autopilot": true, "messages": said})),
            &crate::command::run::ActionContext::owner(),
        )
        .unwrap();
        let (held, fresh) = (&cards[0], &cards[1]);
        assert_eq!(held["lane"], crate::dedupe::HELD_LANE);
        assert_eq!(held["autopilot"], false, "the board tick never starts it");
        let record = &held[crate::dedupe::RECORD];
        assert_eq!(record["verdict"], "hold");
        assert_eq!(record["overlaps"][0]["card_id"], "card-old");
        assert_eq!(record["owner_actions"], json!(["start_anyway", "discard"]));
        assert_eq!(record["autopilot_requested"], true);
        assert!(record["searched"][0].as_str().unwrap().contains("rg First"));
        assert_eq!(fresh["lane"], "backlog");
        assert_eq!(fresh["autopilot"], true);
        assert_eq!(
            fresh[crate::dedupe::RECORD]["verdict"],
            "start",
            "the record is written either way"
        );
        // Start anyway: the owner moves it to Plan; it gets its autopilot back.
        let id = held["id"].as_str().unwrap().to_string();
        let moved = w.mv(&id, "plan").unwrap();
        assert_eq!(moved["lane"], "plan");
        let stored = obj(w.view.entity(card_entity::KIND, &id).unwrap());
        assert_eq!(stored["autopilot"], true);
        assert!(stored[crate::dedupe::RECORD]["started_anyway_at"].is_string());
    }

    #[test]
    fn plan_dedupe_checks_a_commits_cards_against_each_other_redacts_its_record_and_shows_the_held_lane() {
        let mut w = World::new();
        w.flags.set(kordlet_types::Flag::PlanDedupe, true);
        w.set_policy("default_branch", json!("main"));
        assert_eq!(
            listing(&w, &BoardQuery::default()).unwrap()["lanes"],
            json!(LANES),
            "no held card, v1's lanes"
        );
        let twice = obj(json!({"summary": "S", "tasks": [
            {"id": "a", "title": "Add CSV export to reports", "prompt": "Do it", "depends_on": [], "acceptance_criteria": []},
            {"id": "b", "title": "Add CSV export to the reports", "prompt": "Do it again", "depends_on": [], "acceptance_criteria": []}]}));
        // A provider-key-shaped canary, assembled here so the repository holds no such literal.
        let canary = format!("{}-{}-{}", "sk", "ant-api03", "abcdefghijklmnopqrstuvwxyz0123456789");
        let said = json!([{"role": "assistant", "text": format!("Searched with token={canary} and git log")}]);
        // No brainstorm run is recorded for this draft: the head is unknown, and the record says why.
        let draft = draft(json!({"autopilot": true, "messages": said}));
        let decision = w
            .run(|_, ctx| commit_brainstorm(ctx, &draft, &twice, &crate::command::run::ActionContext::owner()))
            .unwrap();
        let Reply::V1(value) = decision.reply else {
            panic!("a reply")
        };
        let cards: Vec<Doc> = value["cards"].as_array().unwrap().iter().cloned().map(doc_of).collect();
        assert_eq!(cards[0]["lane"], "backlog", "the first has nothing to repeat");
        assert_eq!(
            cards[1]["lane"],
            crate::dedupe::HELD_LANE,
            "the second repeats the first of the same commit"
        );
        assert_eq!(
            cards[1][crate::dedupe::RECORD]["overlaps"][0]["card_id"],
            cards[0]["id"]
        );
        let record = &cards[0][crate::dedupe::RECORD];
        assert!(record["checked_head"].is_null());
        assert!(
            record["checked_head_reason"]
                .as_str()
                .unwrap()
                .contains("run is missing")
        );
        let searched = record["searched"].as_array().unwrap();
        assert!(searched.len() <= crate::dedupe::SEARCHED_ITEMS);
        assert!(
            searched
                .iter()
                .all(|s| s.as_str().unwrap().chars().count() <= crate::dedupe::SEARCHED_CHARS)
        );
        let said = searched[0].as_str().unwrap();
        assert!(!said.contains(&canary) && said.contains("[redacted]"), "{said}");
        // The board shows the held lane while it holds a card.
        let board = listing(&w, &BoardQuery::default()).unwrap();
        assert_eq!(board["lanes"], json!(crate::dedupe::BOARD_LANES));
    }

    #[test]
    fn an_approved_card_never_gains_a_terminal_action_the_approver_may_not_use() {
        let policy = |action: &str| {
            let mut policy = crate::board::completion::fixtures::demo_policy();
            policy["completion_action"] = json!(action);
            policy["auto_deploy"] = json!(true);
            policy
        };
        let acts = |merge: bool, deploy: bool| crate::command::run::ActionContext {
            task: true,
            merge,
            deploy,
            owner: false,
            actor: "brain:b1".to_string(),
        };
        for (project, merge, deploy, expected) in [
            ("deploy", true, true, "deploy"),
            ("deploy", true, false, "merge"),
            ("deploy", false, false, "verify"),
            ("merge", true, false, "merge"),
            ("merge", false, false, "verify"),
            ("verify", true, true, "verify"),
        ] {
            let mut w = World::with_policy(policy(project));
            let cards = approve(&mut w, &draft(json!({})), &acts(merge, deploy)).unwrap();
            assert_eq!(
                cards[0]["completion_action"], expected,
                "{project} merge={merge} deploy={deploy}"
            );
            assert_eq!(cards[0]["created_by"], "brain:b1");
            assert_eq!(
                cards[0]["terminal_permissions"],
                json!({"merge": merge, "deploy": deploy})
            );
        }
    }

    #[test]
    fn approving_refuses_automatic_work_on_an_imported_project_and_a_bad_target() {
        let owner = crate::command::run::ActionContext::owner();
        let mut w = World::with_policy(json!({"authorization": "x", "history_only": true}));
        assert_eq!(
            approve(&mut w, &draft(json!({"autopilot": true})), &owner),
            Err(Rejection::BadRequest(
                "Connect source and checks before automatic work".to_string()
            ))
        );
        let mut w = World::new();
        assert_eq!(
            approve(&mut w, &draft(json!({"target_branch": "a..b"})), &owner),
            Err(Rejection::BadRequest("Invalid target branch".to_string()))
        );
        let cards = approve(
            &mut w,
            &draft(json!({"target_branch": "dev", "ci_autofix": false})),
            &owner,
        )
        .unwrap();
        assert_eq!(
            (cards[0]["target_branch"].clone(), cards[0]["ci_autofix"].clone()),
            (json!("dev"), json!(false))
        );
        // The draft's agent must be one the project allows.
        let mut w = World::new();
        assert_eq!(
            approve(&mut w, &draft(json!({"brain_harness": "gemini"})), &owner),
            Err(Rejection::BadRequest(
                "Card agent is not allowed for this project".to_string()
            ))
        );
    }

    // --- branch observations --------------------------------------------------------------------------------------

    #[test]
    fn a_workers_branch_list_is_used_only_for_its_repository_and_only_while_fresh() {
        let mut w = World::new();
        let get = |w: &World| branches(&w.view, &w.config, "demo", w.now).unwrap();
        assert_eq!(get(&w)["available"], false);
        assert_eq!(get(&w)["branches"], json!([]));
        w.observe_branches(&["main", "dev"]);
        let fresh = get(&w);
        assert_eq!(fresh["source"], "worker_github_api");
        assert_eq!(fresh["default_branch"], "main");
        assert_eq!(fresh["branches"].as_array().unwrap().len(), 2);
        w.advance(301);
        assert_eq!(get(&w)["available"], false, "older than five minutes");
        w.advance(-302 - 61);
        assert_eq!(get(&w)["available"], false, "more than a minute ahead");
        w.now = T0;
        let observed = now_text(T0);
        w.view.put_setting(
            "github:demo",
            json!({"repo": "other/repo", "branches": [], "observed_at": observed}),
        );
        assert_eq!(get(&w)["available"], false, "another repository");
        w.view.put_setting(
            "github:demo",
            json!({"repo": "owner/repo", "branches": [{"name": "main", "protected": "yes"}], "observed_at": observed}),
        );
        assert_eq!(get(&w)["available"], false, "invalid metadata");
        w.view.put_setting(
            "github:demo",
            json!({"repo": "owner/repo", "branches": [{"name": "a..b", "protected": true}], "observed_at": observed}),
        );
        assert_eq!(get(&w)["available"], false, "an invalid branch name");
        // Without a configured repository nothing is invented.
        w.observe_branches(&["main"]);
        w.unset_policy("github_repo");
        assert_eq!(get(&w)["available"], false);
        assert_eq!(
            branches(&w.view, &w.config, "nope", w.now),
            Err(Rejection::BadRequest("Project is not enrolled".into()))
        );
    }

    #[test]
    fn a_stored_card_without_a_project_fails_closed() {
        let mut w = World::new();
        let id = backlog_card(&mut w);
        w.patch(card_entity::KIND, &id, json!({"project": "gone"}));
        let raw = raw_in(&w.view, &id).unwrap();
        assert_eq!(
            public(&w.view, &w.config, w.now, raw, &PublicInputs::default()),
            refused("Project is not enrolled")
        );
    }

    // --- attachments --------------------------------------------------------------------------------------------

    const SHA_A: &str = "ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12";
    const SHA_B: &str = "cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34";

    fn upload_facts(extra: Value) -> Doc {
        let mut facts = obj(
            json!({"name": "shot.png", "type": "image/png", "size": 1234, "sha256": SHA_A,
            "uploader": "operator"}),
        );
        facts.extend(obj(extra));
        facts
    }

    fn card_attach(w: &mut World, card_id: &str, extra: Value) -> Result<Value, Rejection> {
        let facts = upload_facts(extra);
        let decision = w.run(|_, ctx| attach(ctx, card_id, &facts))?;
        let Reply::V1(value) = decision.reply else {
            panic!("a reply")
        };
        Ok(value)
    }

    fn pin(w: &mut World, card_id: &str, attachment: &str, pinned: bool, key: &str) -> Result<Decision, Rejection> {
        let body = obj(json!({"pinned": pinned, "idempotency_key": key}));
        w.run(|_, ctx| pin_attachment(ctx, card_id, attachment, &body))
    }

    fn unattach(w: &mut World, card_id: &str, attachment: &str, key: &str) -> Result<Decision, Rejection> {
        let body = obj(json!({"idempotency_key": key}));
        w.run(|_, ctx| remove_attachment(ctx, card_id, attachment, &body))
    }

    fn a_card(w: &mut World) -> String {
        id_of(
            &w.create(json!({"project": "demo", "title": "Card", "description": "Do it"}))
                .unwrap(),
        )
    }

    #[test]
    fn every_card_of_a_committed_plan_inherits_the_drafts_files_by_reference() {
        let mut w = World::new();
        let shot = json!({"id": "attachment-00000000000000000000000000000001", "name": "shot.png", "type": "image/png",
            "kind": "image", "size": 1234, "sha256": SHA_A});
        let spec = json!({"id": "attachment-00000000000000000000000000000002", "name": "spec.pdf",
            "type": "application/pdf", "kind": "pdf", "size": 99, "sha256": SHA_B});
        // Two messages; the second sends the screenshot again: each file is inherited once, in the order sent.
        let with_files = draft(json!({"messages": [
            {"id": "m1", "role": "user", "text": "Look", "attachments": [shot]},
            {"id": "m2", "role": "assistant", "text": "Seen"},
            {"id": "m3", "role": "user", "text": "And", "attachments": [spec, shot]}]}));
        let decision = w
            .run(|_, ctx| commit_brainstorm(ctx, &with_files, &plan(), &crate::command::run::ActionContext::owner()))
            .unwrap();
        // No attachment record or blob is made: the cards hold the draft's own references.
        assert!(
            !decision
                .events
                .iter()
                .any(|e| format!("{:?}", e.event).contains("\"attachment\"")),
            "no attachment record is written"
        );
        let Reply::V1(reply) = decision.reply else {
            panic!("a reply")
        };
        let added = now_text(w.now);
        for card in reply["cards"].as_array().unwrap() {
            let stored = w.card(card["id"].as_str().unwrap());
            let list = stored["attachments"].as_array().unwrap();
            assert_eq!(list.len(), 2, "{list:?}");
            for (entry, reference) in list.iter().zip([&shot, &spec]) {
                for key in ["id", "name", "type", "kind", "size", "sha256"] {
                    assert_eq!(entry[key], reference[key], "{key}");
                }
                assert_eq!(entry["pinned"], true);
                assert_eq!(entry["source"], "brainstorm");
                assert_eq!(entry["draft_id"], "draft-1");
                assert_eq!(entry["added_at"], json!(added));
            }
            // A later job of the card receives both, newest first.
            let (carried, omitted) = crate::brainstorm::card_job_attachments(&stored);
            let ids: Vec<&str> = carried.iter().map(|a| a["id"].as_str().unwrap()).collect();
            assert_eq!(ids, [spec["id"].as_str().unwrap(), shot["id"].as_str().unwrap()]);
            assert_eq!(omitted, 0);
        }
        // A draft without files makes cards without the field.
        let mut w = World::new();
        let plain = approve(&mut w, &draft(json!({})), &crate::command::run::ActionContext::owner()).unwrap();
        assert!(plain.iter().all(|c| !c.contains_key("attachments")));
    }

    /// A card of project `project` with a run whose implement step `job-s` is running and can be steered.
    fn a_steered_card(w: &mut World, project: &str, run: &str, step: &str) -> String {
        use crate::entities::run::Run;
        use crate::entities::step::Step;
        let card = id_of(
            &w.create(json!({"project": "demo", "title": "Card", "description": "Do it"}))
                .unwrap(),
        );
        if project != "demo" {
            w.patch(card_entity::KIND, &card, json!({"project": project}));
        }
        w.view.put(
            &Run::from_v1(
                &json!({"id": run, "project": project, "card_id": card, "status": "implementing",
                "cycle": 0, "created_at": "2023-11-14T22:00:00+00:00", "summary": "s"}),
            )
            .unwrap(),
        );
        w.view.put(
            &Step::from_v1(
                &json!({"id": step, "run_id": run, "project": project, "stage": "implement",
                "status": "running", "attempt": 1, "max_attempts": 2, "worker_id": "worker-1", "harness": "codex",
                "started_at": "2023-11-14T22:10:00+00:00", "depends_on": [], "result": {}}),
            )
            .unwrap(),
        );
        card
    }

    fn steer_with(w: &mut World, step: &str, body: Value) -> Result<Decision, Rejection> {
        let body = obj(body);
        w.run(|_, ctx| crate::lease::steer(ctx, step, &body))
    }

    fn steering_of(w: &World, step: &str) -> Vec<Value> {
        let job = doc_of(w.view.step(step).unwrap().to_v1());
        job.get("steering")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn a_steer_carries_up_to_four_files_of_its_card_and_refuses_any_other_with_a_clear_reason() {
        let mut w = World::new();
        let card = a_steered_card(&mut w, "demo", "run-s", "job-s");
        let other = a_steered_card(&mut w, "demo", "run-o", "job-o");
        let foreign = a_steered_card(&mut w, "elsewhere", "run-f", "job-f");
        let mut ids = Vec::new();
        for n in 0..5 {
            let answer = card_attach(&mut w, &card, json!({"pinned": false, "name": format!("shot-{n}.png")})).unwrap();
            assert_eq!(answer["pinned"], false);
            ids.push(answer["id"].as_str().unwrap().to_string());
        }
        let not_ours = card_attach(&mut w, &other, json!({})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let other_project = card_attach(&mut w, &foreign, json!({})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let unknown = "attachment-0000000000000000000000000000beef".to_string();
        // A record of another project on this card (it can only be forged) is not this card's either.
        let forged = card_attach(&mut w, &card, json!({})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        w.patch(
            crate::brainstorm::ATTACHMENT_KIND,
            &forged,
            json!({"project": "elsewhere"}),
        );
        let bad = |m: String| Err(Rejection::BadRequest(m));
        let refusal = |w: &mut World, files: Value| {
            steer_with(w, "job-s", json!({"text": "like this", "attachments": files})).map(|_| ())
        };
        assert_eq!(
            refusal(&mut w, json!(ids.clone())),
            bad("A steer can carry at most 4 attachments".into())
        );
        for id in [&not_ours, &other_project, &unknown, &forged] {
            assert_eq!(
                refusal(&mut w, json!([ids[0], id])),
                bad(format!("Attachment {id} is not a file of this card")),
                "{id}"
            );
        }
        assert_eq!(
            refusal(&mut w, json!([ids[0], ids[0]])),
            bad(format!("Attachment {} is listed twice", ids[0]))
        );
        for shape in [json!("attachment-1"), json!([1]), json!({"id": ids[0]})] {
            assert_eq!(
                refusal(&mut w, shape.clone()),
                bad("Steer attachments must be a list of attachment ids".into()),
                "{shape}"
            );
        }
        assert_eq!(
            refusal(&mut w, json!(["../x"])),
            bad("Attachment ../x is not a file of this card".into())
        );
        // The text still holds 1-8000 characters, files or not.
        for text in [json!(""), json!(" "), json!("x".repeat(8001))] {
            assert_eq!(
                steer_with(&mut w, "job-s", json!({"text": text, "attachments": [ids[0]]})).map(|_| ()),
                bad("Steering text must contain 1\u{2013}8000 characters".into())
            );
        }
        assert!(steering_of(&w, "job-s").is_empty(), "nothing refused was kept");
        // Four of the card's own files are taken, as references bound to their checksums.
        let decision = steer_with(
            &mut w,
            "job-s",
            json!({"text": "x".repeat(8000), "attachments": &ids[..4]}),
        )
        .unwrap();
        let Reply::V1(reply) = &decision.reply else {
            panic!("a reply")
        };
        let shown = reply["steer"]["attachments"].as_array().unwrap();
        assert_eq!(shown.len(), 4);
        for (file, id) in shown.iter().zip(&ids) {
            assert_eq!(file["id"], json!(id));
            assert_eq!(file["sha256"], json!(SHA_A));
            assert_eq!(file["type"], "image/png");
            assert_eq!(file["kind"], "image");
            assert_eq!(file["size"], 1234);
            assert!(file["name"].as_str().unwrap().starts_with("shot-"));
            assert!(file.get("pinned").is_none(), "{file}");
        }
        // The steering item, the steer's message and its transcript entry carry them too.
        let item = &steering_of(&w, "job-s")[0];
        assert_eq!(item["attachments"], reply["steer"]["attachments"]);
        let message = decision
            .events
            .iter()
            .map(|e| format!("{:?}", e.event))
            .find(|e| e.contains("\"kind\": String(\"steer\")") || e.contains("role"))
            .unwrap_or_default();
        assert!(message.contains(&ids[0]), "{message}");
        let crate::engine::Outbound::Service { payload, .. } = &decision.outbox[0] else {
            panic!("a transcript entry")
        };
        assert_eq!(payload["entries"][0]["attachments"], reply["steer"]["attachments"]);
    }

    #[test]
    fn a_steers_files_reach_the_pending_steer_and_the_transcript_and_a_steer_without_files_is_as_before() {
        let mut w = World::new();
        let card = a_steered_card(&mut w, "demo", "run-s", "job-s");
        let file = card_attach(&mut w, &card, json!({"pinned": false})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let plain = steer_with(&mut w, "job-s", json!({"text": "go on"})).unwrap();
        let Reply::V1(plain_reply) = &plain.reply else {
            panic!("a reply")
        };
        let keys: Vec<&String> = plain_reply["steer"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["created_at", "id", "mode", "status", "text"]);
        let crate::engine::Outbound::Service { payload, .. } = &plain.outbox[0] else {
            panic!("a transcript entry")
        };
        assert!(payload["entries"][0].get("attachments").is_none());
        for empty in [json!([]), Value::Null] {
            steer_with(&mut w, "job-s", json!({"text": "again", "attachments": empty})).unwrap();
        }
        steer_with(&mut w, "job-s", json!({"text": "like this", "attachments": [file]})).unwrap();
        let job = doc_of(w.view.step("job-s").unwrap().to_v1());
        let pending = crate::lease::pending_steer(&job);
        let pending = pending.as_array().unwrap();
        assert_eq!(pending.len(), 4);
        for plain in &pending[..3] {
            let keys: Vec<&String> = plain.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["created_at", "id", "mode", "text"], "{plain}");
        }
        assert_eq!(pending[3]["attachments"][0]["id"], json!(file));
        assert_eq!(pending[3]["attachments"][0]["sha256"], json!(SHA_A));
        // The worker's acknowledgement of the steer keeps the files on the owner's bubble.
        let steer_id = pending[3]["id"].as_str().unwrap().to_string();
        let mut stepped = job.clone();
        stepped.insert(
            "lease_token_sha256".into(),
            json!(hex::encode(kordlet_types::sha256(b"tok"))),
        );
        stepped.insert("lease_until".into(), json!(w.now.0 as f64 / 1e6 + 90.0));
        w.view
            .put(&crate::entities::step::Step::from_v1(&Value::Object(stepped)).unwrap());
        w.view.leases.insert(
            "job-s".into(),
            kordlet_types::LeaseState {
                step: "job-s".into(),
                attempt: 1,
                token_hash: kordlet_types::sha256(b"tok").to_vec(),
                lease_until_us: (w.now.0 + 90_000_000) as u64,
                last_beat_us: w.now.0 as u64,
            },
        );
        let batch = obj(json!({"job_id": "job-s", "lease_token": "tok", "entries": [
            {"id": format!("steer-{steer_id}"), "kind": "user", "steer_id": steer_id, "text": "like this", "ts": 1.0}]}));
        let decision = w
            .run(|_, ctx| crate::lease::transcript(ctx, "worker-1", &batch))
            .unwrap();
        let crate::engine::Outbound::Service { payload, .. } = &decision.outbox[0] else {
            panic!("a transcript entry")
        };
        let entry = &payload["entries"][0];
        assert_eq!(entry["status"], "applied");
        assert_eq!(entry["attachments"][0]["id"], json!(file));
        let shown = steering_of(&w, "job-s");
        assert_eq!(shown[3]["status"], "applied");
        assert_eq!(shown[3]["attachments"][0]["id"], json!(file));
    }

    #[test]
    fn a_steers_file_stays_unpinned_in_the_cards_history_and_reaches_a_later_stage_only_once_pinned() {
        let mut w = World::new();
        let card = a_steered_card(&mut w, "demo", "run-s", "job-s");
        let pinned = card_attach(&mut w, &card, json!({"name": "kept.png"})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let file = card_attach(
            &mut w,
            &card,
            json!({"pinned": false, "name": "steer.png", "idempotency_key": "s-1"}),
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        // The same upload again under its key answers the same unpinned file.
        let again = card_attach(
            &mut w,
            &card,
            json!({"pinned": false, "name": "steer.png", "idempotency_key": "s-1"}),
        )
        .unwrap();
        assert_eq!(
            (again["id"].as_str(), again["pinned"].as_bool()),
            (Some(file.as_str()), Some(false))
        );
        steer_with(&mut w, "job-s", json!({"text": "like this", "attachments": [file]})).unwrap();
        // The card's history holds it, unpinned; steering changes no pin.
        let shown = w.card(&card);
        let history: Vec<(String, bool)> = shown["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["id"].as_str().unwrap().to_string(), e["pinned"].as_bool().unwrap()))
            .collect();
        assert_eq!(history, [(pinned.clone(), true), (file.clone(), false)]);
        // A later stage's job gets the pinned file only.
        let raw = raw_in(&w.view, &card).unwrap();
        let (carried, _) = crate::brainstorm::card_job_attachments(&raw);
        let carried: Vec<&str> = carried.iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(carried, [pinned.as_str()]);
        // Once the owner pins it, later stages receive it too.
        pin(&mut w, &card, &file, true, "pin-s").unwrap();
        let raw = raw_in(&w.view, &card).unwrap();
        let (carried, _) = crate::brainstorm::card_job_attachments(&raw);
        let carried: Vec<&str> = carried.iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(carried, [file.as_str(), pinned.as_str()]);
    }

    #[test]
    fn the_owner_attaches_pins_unpins_and_removes_a_file_and_the_record_stays() {
        let mut w = World::new();
        let card = a_card(&mut w);
        let answer = card_attach(&mut w, &card, json!({"idempotency_key": "up-1"})).unwrap();
        let aid = answer["id"].as_str().unwrap().to_string();
        assert!(kordlet_types::api::common::attachment::is_attachment_id(&aid), "{aid}");
        for (key, value) in [
            ("card_id", json!(card)),
            ("project", json!("demo")),
            ("pinned", json!(true)),
            ("source", json!("card")),
            ("sha256", json!(SHA_A)),
            ("uploaded_by", json!("operator")),
            ("pdf_metadata_kept", json!(false)),
        ] {
            assert_eq!(answer[key], value, "{key}");
        }
        let record = w.doc(&crate::brainstorm::ATTACHMENT_KIND, &aid);
        assert_eq!(record["card_id"], json!(card));
        assert!(!record.contains_key("draft_id"));
        assert_eq!(w.card(&card)["attachments"][0]["pinned"], true);
        // The same upload again under its key answers the same file and records nothing.
        let facts = upload_facts(json!({"idempotency_key": "up-1"}));
        let replay = w.run(|_, ctx| attach(ctx, &card, &facts)).unwrap();
        assert!(replay.events.is_empty(), "a replay records nothing");
        let Reply::V1(replayed) = replay.reply else {
            panic!("a reply")
        };
        assert_eq!(replayed["id"], json!(aid));
        assert_eq!(w.card(&card)["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(
            card_attach(&mut w, &card, json!({"idempotency_key": "up-1", "sha256": SHA_B})).unwrap_err(),
            Rejection::Conflict("Attachment key was used for another request".into())
        );
        // Unpin, then the same key again is a replay; the same key for pinning is another request.
        let unpinned = pin(&mut w, &card, &aid, false, "pin-1").unwrap();
        let Reply::V1(shown) = &unpinned.reply else {
            panic!("a reply")
        };
        assert_eq!(shown["id"], json!(card));
        assert_eq!(shown["attachments"][0]["pinned"], false);
        let replay = pin(&mut w, &card, &aid, false, "pin-1").unwrap();
        assert!(replay.events.is_empty(), "a replay records nothing");
        assert_eq!(
            pin(&mut w, &card, &aid, true, "pin-1").unwrap_err(),
            Rejection::Conflict("Attachment key was used for another request".into())
        );
        pin(&mut w, &card, &aid, true, "pin-2").unwrap();
        assert_eq!(w.card(&card)["attachments"][0]["pinned"], true);
        // Remove: the card no longer holds it; its record (and so its history) stays.
        let removed = unattach(&mut w, &card, &aid, "rm-1").unwrap();
        let Reply::V1(shown) = &removed.reply else {
            panic!("a reply")
        };
        assert_eq!(shown["attachments"], json!([]));
        assert!(unattach(&mut w, &card, &aid, "rm-1").unwrap().events.is_empty());
        assert_eq!(unattach(&mut w, &card, &aid, "rm-2").unwrap_err(), Rejection::NotFound);
        assert_eq!(w.doc(&crate::brainstorm::ATTACHMENT_KIND, &aid)["sha256"], json!(SHA_A));
    }

    #[test]
    fn attachment_actions_refuse_bad_requests_unknown_files_and_a_card_in_trash() {
        let mut w = World::new();
        let card = a_card(&mut w);
        let bad = |m: &str| Rejection::BadRequest(m.to_string());
        for (extra, message) in [
            (json!({"name": ""}), "Invalid attachment name"),
            (json!({"type": "image/svg+xml"}), "Unsupported attachment type"),
            (json!({"size": 0}), "Attachment size is out of range"),
            (json!({"size": 10 * 1024 * 1024 + 1}), "Attachment size is out of range"),
            (json!({"sha256": "XYZ"}), "Invalid attachment checksum"),
            (json!({"idempotency_key": ""}), "Invalid attachment idempotency key"),
        ] {
            assert_eq!(
                card_attach(&mut w, &card, extra.clone()).unwrap_err(),
                bad(message),
                "{extra}"
            );
        }
        assert_eq!(
            card_attach(&mut w, "card-missing", json!({})).unwrap_err(),
            Rejection::NotFound
        );
        let aid = card_attach(&mut w, &card, json!({})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        for body in [
            json!({"pinned": true}),
            json!({"pinned": "yes", "idempotency_key": "k"}),
            json!({"pinned": true, "idempotency_key": "k", "x": 1}),
        ] {
            let body = obj(body);
            assert_eq!(
                w.run(|_, ctx| pin_attachment(ctx, &card, &aid, &body)).unwrap_err(),
                bad("Pinning requires pinned (true or false) and idempotency_key")
            );
        }
        let extra = obj(json!({"idempotency_key": "k", "purge": true}));
        assert_eq!(
            w.run(|_, ctx| remove_attachment(ctx, &card, &aid, &extra)).unwrap_err(),
            bad("Removing an attachment requires only an idempotency_key")
        );
        let other = "attachment-0000000000000000000000000000ffff";
        assert_eq!(pin(&mut w, &card, other, false, "k1").unwrap_err(), Rejection::NotFound);
        assert_eq!(
            pin(&mut w, &card, "artifact-1", false, "k2").unwrap_err(),
            Rejection::NotFound
        );
        // In Trash: no upload, pin or removal until the owner restores the card.
        w.view.apply_events(&[crate::entities::settings::put(
            &trash::lifecycle_key(&card),
            json!({"deleted_at": "2026-12-15T00:00:00Z"}),
        )]);
        let in_trash = Rejection::Conflict(CARD_IN_TRASH.to_string());
        assert_eq!(card_attach(&mut w, &card, json!({})).unwrap_err(), in_trash);
        assert_eq!(pin(&mut w, &card, &aid, false, "k3").unwrap_err(), in_trash);
        assert_eq!(unattach(&mut w, &card, &aid, "k4").unwrap_err(), in_trash);
    }

    // --- computer use (COMPUTER-USE-REQUEST-01) -------------------------------------------------------------------

    use crate::board::completion::fixtures::reply_card;

    fn ask(w: &mut World, card: &str, request: Value, by: &str) -> Result<Decision, Rejection> {
        let by = by.to_string();
        w.run(|_, ctx| set_computer_use(ctx, card, &request, &by))
    }

    fn cu_kinds(d: &Decision) -> Vec<String> {
        d.events.iter().map(|e| e.event.kind_name().to_string()).collect()
    }

    fn approval_doc(w: &World, id: &str) -> Value {
        w.view.entity(crate::entities::approval::KIND, id).expect("approval")
    }

    /// The owner decides `id` on the approvals inbox, then the card family's reaction to it runs.
    fn owner_decides(w: &mut World, id: &str, accepted: bool) -> Decision {
        use crate::command::approval::{Cmd, handle};
        let id = id.to_string();
        w.run(|_, ctx| {
            handle(
                ctx,
                Cmd::Decide {
                    id: id.clone(),
                    accepted,
                    principal: crate::approval::Principal::Owner(crate::approval::Channel::Web),
                    assertion: None,
                },
            )
        })
        .expect("decided");
        w.run(|_, ctx| computer_use_decided(ctx, &id)).expect("reaction")
    }

    // A card's computer-use request is validated with the owner's words, and the owner's own request is in force at
    // once, journaled and shown on the card; the same request again changes nothing; a card in Trash or done is
    // refused. A card that asks for nothing shows `state: none`.
    #[test]
    fn a_computer_use_request_is_validated_and_the_owners_is_in_force_at_once() {
        let mut w = World::new();
        let id = id_of(
            &w.create(json!({"description": "Click through the settings", "autopilot": false}))
                .unwrap(),
        );
        assert_eq!(
            w.card(&id)["computer_use"],
            json!({"request": null, "state": "none", "pending": null, "app_approvals": [], "waiting": null,
                   "notes": []})
        );
        for (request, words) in [
            (
                json!({"level": "full"}),
                "The computer-use level is none, browser or desktop",
            ),
            (
                json!({"level": "browser", "apps": ["Safari"]}),
                "Apps are only for a desktop request",
            ),
            (
                json!({"level": "none", "sites": ["example.com"]}),
                "A request with level none lists no sites",
            ),
            (
                json!({"level": "desktop", "apps": vec!["a"; 13]}),
                "A request lists at most 12 apps",
            ),
            (
                json!({"level": "desktop", "why": "x"}),
                "A computer-use request has no field why",
            ),
            (
                json!("desktop"),
                "A computer-use request is an object with level, apps and sites",
            ),
        ] {
            assert_eq!(
                ask(&mut w, &id, request.clone(), "owner").unwrap_err(),
                Rejection::BadRequest(words.to_string()),
                "{request}"
            );
            let created = w.create(json!({"description": "x", "computer_use": request}));
            assert_eq!(created.unwrap_err(), Rejection::BadRequest(words.to_string()));
        }

        let request = json!({"level": "desktop", "apps": ["Safari", "safari", " Notes "], "sites": []});
        let d = ask(&mut w, &id, request, "owner").unwrap();
        assert_eq!(cu_kinds(&d).iter().filter(|k| k.starts_with("approval.")).count(), 0);
        let event = d
            .events
            .iter()
            .find(|e| e.event.kind_name() == "card.computer_use_requested")
            .expect("journaled");
        assert_eq!(event.event.payload()["data"]["in_force"], json!(true));
        let shown = reply_card(&d).unwrap();
        let cu = &shown["computer_use"];
        assert_eq!(
            (
                &cu["state"],
                &cu["request"]["level"],
                &cu["request"]["apps"],
                &cu["request"]["set_by"],
                &cu["pending"]
            ),
            (
                &json!("in_force"),
                &json!("desktop"),
                &json!(["Safari", "Notes"]),
                &json!("owner"),
                &Value::Null
            )
        );
        let again = ask(
            &mut w,
            &id,
            json!({"level": "desktop", "apps": ["Safari", "Notes"]}),
            "owner",
        )
        .unwrap();
        assert!(again.events.is_empty(), "{:?}", cu_kinds(&again));

        w.patch(card_entity::KIND, &id, json!({"lane": "done"}));
        assert!(matches!(
            ask(&mut w, &id, json!({"level": "none"}), "owner"),
            Err(Rejection::Conflict(_))
        ));
        w.patch(
            card_entity::KIND,
            &id,
            json!({"lane": "backlog", "deleted_at": "2023-11-14T22:13:20+00:00"}),
        );
        assert_eq!(
            ask(&mut w, &id, json!({"level": "none"}), "owner").unwrap_err(),
            Rejection::Conflict(CARD_IN_TRASH.to_string())
        );
    }

    // Anyone but the owner asks: the request waits for the owner's approval of exactly that request (kind
    // `computer_use_request`, subject per card) and grants nothing until then. A later change supersedes the waiting
    // approval; a decision on the superseded one, or on an approval whose request is not the card's pending one,
    // changes nothing. Accepted, the request is in force as its requester's; a later change asks again and leaves the
    // one in force until the owner decides; declined, the pending request is dropped.
    #[test]
    fn a_request_from_anyone_but_the_owner_waits_for_the_owners_approval_of_exactly_that_request() {
        let mut w = World::new();
        let made = w
            .create(
                json!({"description": "Use the browser", "autopilot": false, "computer_use": {"level": "browser",
                "sites": ["https://Example.com"]}}),
            )
            .unwrap();
        let id = id_of(&made);
        let pending = made["computer_use"]["pending"].clone();
        assert_eq!(
            (
                &made["computer_use"]["state"],
                &made["computer_use"]["request"],
                &pending["level"],
                &pending["sites"]
            ),
            (
                &json!("pending"),
                &Value::Null,
                &json!("browser"),
                &json!(["https://example.com"])
            )
        );
        let first = pending["approval_id"].as_str().unwrap().to_string();
        let doc = approval_doc(&w, &first);
        assert_eq!(
            (
                &doc["kind"],
                &doc["subject"],
                &doc["status"],
                &doc["payload"]["params"]["requested_by"]
            ),
            (
                &json!("computer_use_request"),
                &json!(format!("computer_use:{id}")),
                &json!("pending"),
                &json!("operator")
            )
        );
        assert!(
            doc["preview"]
                .as_str()
                .unwrap()
                .contains("Browser; sites https://example.com"),
            "{doc}"
        );

        // A brain changes it: the first approval is superseded, and a decision on it changes nothing.
        let d = ask(&mut w, &id, json!({"level": "desktop", "apps": ["Notes"]}), "brain:b").unwrap();
        let second = reply_card(&d).unwrap()["computer_use"]["pending"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(second, first);
        assert_eq!(approval_doc(&w, &first)["status"], json!("superseded"));
        assert!(
            w.run(|_, ctx| computer_use_decided(ctx, &first))
                .unwrap()
                .events
                .is_empty()
        );

        // The pending request no longer matches its approval (it was changed under it): accepting changes nothing.
        let raw = w.view.entity(card_entity::KIND, &id).unwrap();
        let mut tampered = raw[COMPUTER_USE_PENDING_KEY].clone();
        tampered["apps"] = json!(["Terminal"]);
        w.patch(card_entity::KIND, &id, json!({COMPUTER_USE_PENDING_KEY: tampered}));
        let d = owner_decides(&mut w, &second, true);
        assert!(d.events.is_empty(), "{:?}", cu_kinds(&d));
        assert_eq!(w.card(&id)["computer_use"]["request"], Value::Null, "nothing granted");

        // Asked again, then accepted: in force as the brain's.
        let d = ask(&mut w, &id, json!({"level": "desktop", "apps": ["Notes"]}), "brain:b").unwrap();
        let third = reply_card(&d).unwrap()["computer_use"]["pending"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        let d = owner_decides(&mut w, &third, true);
        assert!(cu_kinds(&d).contains(&"card.computer_use_decided".to_string()));
        let cu = w.card(&id)["computer_use"].clone();
        assert_eq!(
            (
                &cu["state"],
                &cu["request"]["apps"],
                &cu["request"]["set_by"],
                &cu["pending"]
            ),
            (&json!("in_force"), &json!(["Notes"]), &json!("brain:b"), &Value::Null)
        );

        // A later change asks again; the one in force stays until the owner decides; declined, it is dropped.
        let d = ask(
            &mut w,
            &id,
            json!({"level": "desktop", "apps": ["Notes", "Mail"]}),
            "participant:p",
        )
        .unwrap();
        let fourth = reply_card(&d).unwrap()["computer_use"]["pending"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(w.card(&id)["computer_use"]["request"]["apps"], json!(["Notes"]));
        owner_decides(&mut w, &fourth, false);
        let cu = w.card(&id)["computer_use"].clone();
        assert_eq!(
            (&cu["request"]["apps"], &cu["pending"]),
            (&json!(["Notes"]), &Value::Null)
        );
        assert!(
            w.run(|_, ctx| computer_use_decided(ctx, &fourth))
                .unwrap()
                .events
                .is_empty(),
            "decided once"
        );

        // Through the engine a request is set only as its submitter: a brain cannot pass the owner's word.
        let submit = |w: &mut World, by: &str, actor: &str| {
            let cmd = crate::command::card::Cmd::SetComputerUse {
                card_id: id.clone(),
                request: json!({"level": "browser"}),
                by: by.to_string(),
            };
            let actor = crate::engine::Actor::new(actor);
            w.run(|_, ctx| {
                crate::engine::decide(
                    ctx,
                    crate::engine::Submission::new(crate::engine::Command::Card(cmd), actor),
                )
            })
        };
        assert!(matches!(
            submit(&mut w, "owner", "brain:b"),
            Err(Rejection::Forbidden(_))
        ));
        assert!(matches!(
            submit(&mut w, "brain:a", "brain:b"),
            Err(Rejection::Forbidden(_))
        ));
        let forged_create = crate::command::card::Cmd::Create {
            body: doc_of(json!({"project": "demo", "description": "x", "computer_use": {"level": "desktop"}})),
            actor: "owner".into(),
            terminal_permissions: Map::new(),
        };
        assert!(
            matches!(
                w.run(|_, ctx| crate::engine::decide(
                    ctx,
                    crate::engine::Submission::new(
                        crate::engine::Command::Card(forged_create),
                        crate::engine::Actor::new("brain:b")
                    )
                )),
                Err(Rejection::Forbidden(_))
            ),
            "a create cannot smuggle an owner's request either"
        );
        submit(&mut w, "brain:b", "brain:b").unwrap();
        assert_eq!(w.card(&id)["computer_use"]["pending"]["level"], json!("browser"));

        // The owner's own change drops a pending one.
        let asked = ask(&mut w, &id, json!({"level": "browser"}), "brain:b").unwrap();
        let pending_id = reply_card(&asked).unwrap()["computer_use"]["pending"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        ask(&mut w, &id, json!({"level": "none"}), "owner").unwrap();
        assert_eq!(
            approval_doc(&w, &pending_id)["status"],
            "superseded",
            "no obsolete inbox item remains"
        );
        let cu = w.card(&id)["computer_use"].clone();
        assert_eq!(
            (&cu["state"], &cu["request"], &cu["pending"]),
            (&json!("none"), &Value::Null, &Value::Null)
        );
    }

    // The request in force goes to the run a card starts and, when it changes, to the run and every one of its steps
    // but merges and deploys, whatever their status: a running, failed or cancelled step and a failed run are run
    // again in place, so a narrowed or revoked request must reach them too. None takes it and the screen guard's grant
    // away again.
    #[test]
    fn the_request_in_force_reaches_the_cards_run_and_its_steps() {
        let mut w = World::new();
        let id = id_of(&w.create(json!({"description": "x", "autopilot": false})).unwrap());
        let request = json!({"level": "desktop", "apps": ["Safari"], "sites": []});
        ask(&mut w, &id, request.clone(), "owner").unwrap();
        w.mv(&id, "plan").unwrap();
        let run_id = text(&w.card(&id), "run_id").unwrap().to_string();
        assert_eq!(
            w.run_doc(&run_id)["computer_use_request"],
            request,
            "the lane context carries it"
        );

        for (step, stage, status) in [
            ("s-impl", "implement", "queued"),
            ("s-merge", "merge", "queued"),
            ("s-deploy", "deploy", "queued"),
            ("s-run", "implement", "running"),
            ("s-failed", "implement", "failed"),
        ] {
            w.patch(
                crate::entities::step::KIND,
                step,
                json!({"id": step, "run_id": run_id, "project": "demo", "stage": stage, "status": status,
                    "harness": "codex", "depends_on": [], "result": {}, "attempt": 0}),
            );
        }
        w.patch(
            crate::entities::step::KIND,
            "s-impl",
            json!({
                "computer_use_request": request, "computer_use": true, "recovery_not_before": 1234,
                "computer_use_wait": {"until": 1234, "prior_not_before": 1000},
                "computer_use_refused": [{"worker_id": "w", "reason": "app_declined", "names": ["Safari"]}]
            }),
        );
        let browser = json!({"level": "browser", "apps": [], "sites": ["example.com"]});
        ask(&mut w, &id, browser.clone(), "owner").unwrap();
        assert_eq!(w.run_doc(&run_id)["computer_use_request"], browser);
        let step = |w: &World, id: &str| w.doc(&crate::entities::step::KIND, id);
        let s = step(&w, "s-impl");
        assert_eq!(
            s.get("recovery_not_before"),
            Some(&json!(1000)),
            "unrelated backoff remains"
        );
        assert!(
            s.get("computer_use_wait").is_none() && s.get("computer_use_refused").is_none(),
            "the old request's app wait and refusals do not block the owner's new request"
        );
        assert_eq!(
            (&s["computer_use_request"], &s["computer_use"]),
            (&browser, &json!(true))
        );
        for other in ["s-merge", "s-deploy"] {
            assert!(step(&w, other).get("computer_use_request").is_none(), "{other}");
        }
        for again in ["s-run", "s-failed"] {
            assert_eq!(step(&w, again)["computer_use_request"], browser, "{again}");
        }
        // The run failed with its implement step; the owner revokes computer use before retrying it.
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "failed"}));
        ask(&mut w, &id, json!({"level": "none"}), "owner").unwrap();
        let run = w.run_doc(&run_id);
        assert!(
            run.get("computer_use_request").is_none() && run.get("computer_use").is_none(),
            "{run:?}"
        );
        for revoked in ["s-impl", "s-run", "s-failed"] {
            let s = step(&w, revoked);
            assert!(
                s.get("computer_use_request").is_none() && s.get("computer_use").is_none(),
                "{revoked}: {s:?}"
            );
        }
        assert_eq!(
            step(&w, "s-run")[crate::failure_routing::COMPUTER_USE_REVOKED],
            json!(true),
            "the running session took the screen with the old grant"
        );
        assert!(
            step(&w, "s-failed")
                .get(crate::failure_routing::COMPUTER_USE_REVOKED)
                .is_none()
        );
    }

    // A card whose request no online machine covers shows why on the card (`waiting`, `no_coverage`, naming each
    // machine and its reason) and reads `pending`; a covering machine clears it. What a session declined is recorded
    // on the card by the worker that runs its step, at most 8 per call and 20 per card, its words cleaned.
    #[test]
    fn a_card_shows_what_its_computer_use_waits_for_and_the_notes_its_sessions_made() {
        let mut w = World::new();
        let id = id_of(&w.create(json!({"description": "x", "autopilot": false})).unwrap());
        ask(&mut w, &id, json!({"level": "desktop"}), "owner").unwrap();
        w.mv(&id, "plan").unwrap();
        let run_id = text(&w.card(&id), "run_id").unwrap().to_string();
        let plan = w.steps(&run_id)[0].clone();
        let plan_id = text(&plan, "id").unwrap().to_string();
        w.patch(
            crate::entities::step::KIND,
            &plan_id,
            json!({"harness": "codex", "computer_use_request": {"level": "desktop", "apps": [], "sites": []},
                "computer_use": true}),
        );
        let cu = w.card(&id)["computer_use"].clone();
        assert_eq!(cu["state"], json!("pending"));
        let waiting = &cu["waiting"];
        assert_eq!(
            (
                &waiting["reason"],
                &waiting["message"],
                &waiting["job_id"],
                &waiting["level"]
            ),
            (
                &json!("no_coverage"),
                &json!("No machine has a checked Desktop level for Codex; run Check again on Machines"),
                &json!(plan_id),
                &json!("desktop")
            )
        );
        assert_eq!(waiting["missing"][0]["worker_id"], json!("worker"));
        assert!(
            waiting["missing"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("does not settle")
        );

        let mut doc = w.view.worker("worker").unwrap().to_v1();
        doc["computer_use"] = json!({"codex": {"level": "desktop", "verified_at": T0.0 / 1_000_000 - 60,
            "checked_at": T0.0 / 1_000_000 - 60, "reason": null}});
        doc["computer_use_settle"] = json!({"codex": {"apps": false, "sites": false}});
        w.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
        let cu = w.card(&id)["computer_use"].clone();
        assert_eq!((&cu["state"], &cu["waiting"]), (&json!("in_force"), &Value::Null));

        // Notes from the session running the step.
        let job = w.claim().expect("claimed");
        let job_id = text(&job, "id").unwrap().to_string();
        let note = |w: &mut World, worker: &str, notes: Vec<(&str, String)>| {
            let notes: Vec<(String, String)> = notes.into_iter().map(|(k, n)| (k.to_string(), n)).collect();
            let worker = worker.to_string();
            let job_id = job_id.clone();
            w.run(move |_, ctx| note_computer_use(ctx, &worker, &job_id, &notes))
        };
        assert!(matches!(
            note(&mut w, "other", vec![("app", "Mail".into())]),
            Err(Rejection::Conflict(_))
        ));
        assert!(matches!(note(&mut w, "worker", vec![]), Err(Rejection::BadRequest(_))));
        assert!(matches!(
            note(&mut w, "worker", vec![("file", "x".into())]),
            Err(Rejection::BadRequest(_))
        ));
        assert!(matches!(
            note(&mut w, "worker", vec![("app", "\u{7}".into())]),
            Err(Rejection::BadRequest(_))
        ));
        let nine: Vec<(&str, String)> = (0..9).map(|i| ("app", format!("App {i}"))).collect();
        assert!(matches!(note(&mut w, "worker", nine), Err(Rejection::BadRequest(_))));
        let d = note(
            &mut w,
            "worker",
            vec![("app", "Mail\u{7}".into()), ("site", "x".repeat(300))],
        )
        .unwrap();
        assert_eq!(
            cu_kinds(&d).iter().filter(|k| *k == "card.computer_use_noted").count(),
            2
        );
        let notes = w.card(&id)["computer_use"]["notes"].clone();
        assert_eq!(
            (
                &notes[0]["kind"],
                &notes[0]["name"],
                &notes[0]["machine"],
                &notes[0]["job_id"]
            ),
            (&json!("app"), &json!("Mail"), &json!("local"), &json!(job_id))
        );
        assert_eq!(notes[1]["name"].as_str().unwrap().chars().count(), 253);
        for round in 0..3 {
            let eight: Vec<(&str, String)> = (0..8).map(|i| ("app", format!("App {round}-{i}"))).collect();
            note(&mut w, "worker", eight).unwrap();
        }
        let notes = w.card(&id)["computer_use"]["notes"].as_array().unwrap().clone();
        assert_eq!(notes.len(), MAX_COMPUTER_USE_NOTES);
        assert_eq!(notes.last().unwrap()["name"], json!("App 2-7"), "the newest are kept");
    }

    // --- a card made on its own in the idea mode (IDEAS-01) ---------------------------------------------------------

    use crate::entities::brainstorm::KIND as DRAFT;

    /// A project that publishes in the idea mode and whose per-card merges would be automatic.
    fn idea_project() -> World {
        let mut w = World::new();
        w.set_policy("publication", json!({"mode": "idea_branch"}));
        w.set_policy("default_branch", json!("main"));
        w.set_policy("auto_merge", json!(true));
        w.observe_branches(&["main"]);
        w
    }

    fn create_as(w: &mut World, body: Value, actor: &str, merge: bool) -> Result<Doc, Rejection> {
        let body = obj(body);
        let actor = actor.to_string();
        let d =
            w.run(|fake, ctx| create_with(fake, ctx, &body, &actor, &obj(json!({"merge": merge, "deploy": false}))))?;
        reply_card(&d)
    }

    fn idea_draft(w: &World, card: &Doc) -> Doc {
        w.doc(&DRAFT, text(card, crate::ideas::IDEA_ID_KEY).expect("an idea of one"))
    }

    // A card made on its own in an idea_branch project is an idea of one: a committed draft with the card as its one
    // planned task holds the idea, and the card lands in the idea's branch like a card of a plan. The draft has no
    // conversation and is hidden from the brainstorm list.
    #[test]
    fn a_card_in_an_idea_branch_project_is_an_idea_of_one() {
        let mut w = idea_project();
        let card = w
            .create(json!({"title": "Add login", "description": "Add a login form", "autopilot": false}))
            .unwrap();
        let id = id_of(&card);
        let draft = idea_draft(&w, &card);
        let draft_id = text(&draft, "id").unwrap().to_string();
        let idea = draft["idea"].clone();
        assert_eq!(
            (&idea["branch"], &idea["target_branch"], &idea["status"]),
            (&json!("kordlet/add-login"), &json!("main"), &json!("active"))
        );
        assert_eq!(idea["card_ids"], json!([id]));
        assert_eq!(
            (&card["target_branch"], &card["completion_action"]),
            (&json!("kordlet/add-login"), &json!("merge"))
        );
        assert_eq!(card["idea"]["draft_id"], json!(draft_id));
        assert_eq!(
            (&draft["status"], &draft["origin"], &draft["created_cards"]),
            (
                &json!("committed"),
                &json!({"source": "card", "card_id": id}),
                &json!([id])
            )
        );
        assert_eq!(draft["plan"]["tasks"][0]["prompt"], json!("Add a login form"));
        assert!(draft["brain_run_id"].is_null());
        assert!(crate::brainstorm::made_for_card(&draft));
        let shown = crate::brainstorm::public(&crate::evidence_q::Live, &w.view, &w.config, w.now, &draft).unwrap();
        assert_eq!(shown["origin"]["source"], json!("card"));
        assert_eq!(shown["idea"]["total"], json!(1));
        assert_eq!(shown["created_tasks"][0]["id"], json!(id));
        assert_eq!(
            shown["committed_followup"],
            json!({"available": false, "reason": crate::brainstorm::CARD_IDEA_NO_CONVERSATION})
        );
        // A second card of the same title takes the next free branch.
        let again = w
            .create(json!({"title": "Add login", "description": "Again", "autopilot": false}))
            .unwrap();
        assert_eq!(again["target_branch"], json!("kordlet/add-login-2"));
    }

    // The body's publish_mode decides how a card publishes: verify publishes nothing, idea_branch makes an idea of one
    // in any project that merges, and per_card keeps a card of its own, which in an idea_branch project merges into
    // its target by its own auto-merge and otherwise waits for the owner's merge. Bad values and an idea the card
    // cannot be are refused.
    #[test]
    fn a_cards_publish_mode_decides_how_it_publishes() {
        let mut w = idea_project();
        let verify = w
            .create(json!({"description": "Check it", "publish_mode": "verify", "autopilot": false}))
            .unwrap();
        assert_eq!(
            (&verify["completion_action"], verify.get(crate::ideas::IDEA_ID_KEY)),
            (&json!("verify"), None)
        );
        // per_card is a card of its own that merges into its target, by itself only when its own auto-merge says so
        // (else the project's ideas' `pr_auto_merge`, off here); only the owner turns that on.
        let card = w
            .create(
                json!({"description": "One card", "publish_mode": "per_card", "target_branch": "main",
                "autopilot": false}),
            )
            .unwrap();
        assert_eq!(
            (
                &card["target_branch"],
                card.get("source_branch"),
                &card["completion_action"]
            ),
            (&json!("main"), None, &json!("merge"))
        );
        assert!(card.get(crate::ideas::IDEA_ID_KEY).is_none());
        let policy = w.config.projects.get("demo").cloned().expect("demo");
        let auto = |w: &World, card: &Doc| {
            let raw = raw_in(&w.view, text(card, "id").expect("id")).expect("card");
            crate::ideas::card_auto_merge(&w.view, &policy, &raw)
        };
        assert!(!auto(&w, &card), "waits for the owner's merge");
        let owner_auto = w
            .create(
                json!({"description": "One card", "publish_mode": "per_card", "target_branch": "main",
                "pr_auto_merge": true, "autopilot": false}),
            )
            .unwrap();
        assert!(auto(&w, &owner_auto));
        let refused = create_as(
            &mut w,
            json!({"description": "x", "publish_mode": "per_card", "pr_auto_merge": true}),
            "mcp:someone",
            true,
        );
        assert!(matches!(refused, Err(Rejection::BadRequest(m)) if m.contains("Only the owner")));
        // A creator who may not merge keeps a card of its own, which it may not merge; asking for an idea is
        // refused.
        let brain = create_as(
            &mut w,
            json!({"description": "From a brain", "autopilot": false}),
            "brain:b",
            false,
        )
        .unwrap();
        assert!(brain.get(crate::ideas::IDEA_ID_KEY).is_none());
        assert_eq!(brain["terminal_permissions"]["merge"], json!(false));
        let refused = create_as(
            &mut w,
            json!({"description": "x", "publish_mode": "idea_branch"}),
            "brain:b",
            false,
        );
        assert!(matches!(refused, Err(Rejection::BadRequest(m)) if m.contains("may not merge")));

        // A project that merges card by card: per_card is today's card, idea_branch an idea of one.
        let mut w = World::new();
        let card = w
            .create(
                json!({"description": "One card", "publish_mode": "per_card", "target_branch": "main",
                "autopilot": false}),
            )
            .unwrap();
        assert_eq!(
            (
                &card["target_branch"],
                card.get("source_branch"),
                &card["completion_action"]
            ),
            (&json!("main"), None, &json!("merge"))
        );
        let idea = w
            .create(
                json!({"title": "Ship it", "description": "x", "publish_mode": "idea_branch",
                "target_branch": "main", "autopilot": false}),
            )
            .unwrap();
        assert_eq!(idea["target_branch"], json!("kordlet/ship-it"));
        assert_eq!(idea_draft(&w, &idea)["idea"]["target_branch"], json!("main"));
        for (body, words) in [
            (
                json!({"publish_mode": "merge"}),
                "publish_mode must be idea_branch, per_card or verify",
            ),
            (json!({"subagents": "no"}), "subagents must be boolean"),
            (json!({"pr_auto_merge": 1}), "pr_auto_merge must be boolean"),
        ] {
            let mut body = obj(body);
            body.insert("description".into(), json!("x"));
            assert_eq!(
                w.create(Value::Object(body)).unwrap_err(),
                Rejection::BadRequest(words.to_string())
            );
        }
        w.set_policy("merge_enabled", json!(false));
        assert_eq!(
            w.create(json!({"description": "x", "publish_mode": "idea_branch"}))
                .unwrap_err(),
            Rejection::BadRequest("An idea needs a project that merges; choose per_card or verify".to_string())
        );
    }

    // A card's subagents reach its run: the card keeps what it was made with and its run's steps follow it.
    #[test]
    fn a_cards_subagents_reach_its_run() {
        let mut w = World::new();
        let off = id_of(
            &w.create(json!({"description": "No helpers", "subagents": false, "lane": "plan", "autopilot": false}))
                .unwrap(),
        );
        let on = id_of(
            &w.create(json!({"description": "Helpers", "lane": "plan", "autopilot": false}))
                .unwrap(),
        );
        assert_eq!(w.card(&off)["subagents"], json!(false));
        let project = json!({});
        let allowed = |w: &World, card: &str| {
            let run = w.run_doc(text(&w.card(card), "run_id").expect("a run"));
            crate::pipeline::subagents_allowed(&w.view, &run, &project)
        };
        assert!(!allowed(&w, &off));
        assert!(allowed(&w, &on));
    }

    // pr_auto_merge on a new card: the owner's is set on the idea at once; anyone else's waits for the owner's
    // approval (kind idea_pr_auto_merge) and is set when the owner accepts it. Through the engine it is asked for only
    // as its submitter.
    #[test]
    fn pr_auto_merge_on_a_new_card_waits_for_the_owner_unless_the_owner_sends_it() {
        let mut w = idea_project();
        let owners = w
            .create(json!({"title": "Owner", "description": "x", "pr_auto_merge": true, "autopilot": false}))
            .unwrap();
        let draft = idea_draft(&w, &owners);
        assert_eq!(
            (&draft["idea"]["pr_auto_merge"], draft.get(crate::ideas::PENDING_KEY)),
            (&json!(true), None)
        );
        let brains = create_as(
            &mut w,
            json!({"title": "Brain", "description": "x", "pr_auto_merge": true, "autopilot": false}),
            "brain:b",
            true,
        )
        .unwrap();
        let draft = idea_draft(&w, &brains);
        assert_eq!(draft["idea"]["pr_auto_merge"], json!(false));
        let approval_id = draft[crate::ideas::PENDING_KEY]["approval_id"]
            .as_str()
            .expect("pending")
            .to_string();
        let approval = approval_doc(&w, &approval_id);
        assert_eq!(
            (&approval["kind"], &approval["status"]),
            (&json!(crate::ideas::PR_AUTO_MERGE_APPROVAL), &json!("pending"))
        );
        {
            use crate::command::approval::{Cmd, handle};
            let id = approval_id.clone();
            w.run(|_, ctx| {
                handle(
                    ctx,
                    Cmd::Decide {
                        id,
                        accepted: true,
                        principal: crate::approval::Principal::Owner(crate::approval::Channel::Web),
                        assertion: None,
                    },
                )
            })
            .unwrap();
        }
        w.run(|_, ctx| crate::brainstorm::pr_auto_merge_decided(ctx, &approval_id))
            .unwrap();
        let draft = idea_draft(&w, &brains);
        assert_eq!(
            (&draft["idea"]["pr_auto_merge"], draft.get(crate::ideas::PENDING_KEY)),
            (&json!(true), None)
        );
        let forged = crate::command::card::Cmd::Create {
            body: obj(json!({"project": "demo", "description": "x", "pr_auto_merge": true})),
            actor: "owner".into(),
            terminal_permissions: Map::new(),
        };
        let submitted = w.run(|_, ctx| {
            crate::engine::decide(
                ctx,
                crate::engine::Submission::new(
                    crate::engine::Command::Card(forged),
                    crate::engine::Actor::new("brain:b"),
                ),
            )
        });
        assert!(matches!(submitted, Err(Rejection::Forbidden(_))));
    }

    // An idea of one lands its card in the idea branch, and that landing makes the idea's finish card, which opens
    // the idea's one pull request into the target.
    #[test]
    fn an_idea_of_one_lands_in_its_branch_and_gets_its_finish_card() {
        let mut w = idea_project();
        let card = w
            .create(
                json!({"title": "Add login", "description": "Add a login form", "autopilot": false,
                "lane": "plan"}),
            )
            .unwrap();
        let id = id_of(&card);
        let draft_id = text(&card, crate::ideas::IDEA_ID_KEY).unwrap().to_string();
        let branch = "kordlet/add-login";
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let job = w.claim().unwrap();
        w.finish(
            &job,
            true,
            "Finished",
            json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
        );
        w.mv(&id, "review").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "{\"approved\":true,\"summary\":\"Reviewed\"}", json!({}));
        w.mv(&id, "done").unwrap();
        let merge = w.claim().expect("merge step");
        assert_eq!(
            (&merge["publish_mode"], &merge["target_branch"]),
            (&json!("idea_branch"), &json!(branch))
        );
        w.finish(
            &merge,
            true,
            "Finished",
            json!({"merge": {"merged": true, "method": "direct_push", "created": true,
            "target_branch": branch, "head": BASE, "merge_commit": BASE, "verified_via": "github_api"}}),
        );
        assert_eq!(w.card(&id)["lane"], "done");
        let idea = w.doc(&DRAFT, &draft_id)["idea"].clone();
        assert_eq!((&idea["head"], &idea["status"]), (&json!(BASE), &json!("finishing")));
        let finish = w.card(idea["finish_card_id"].as_str().expect("a finish card"));
        assert_eq!(finish["origin"], json!({"source": "idea_finish", "draft_id": draft_id}));
        assert_eq!(
            (&finish["target_branch"], &finish["source_branch"]),
            (&json!("main"), &json!(branch))
        );
    }

    // The idea of one card has no plan to re-plan; finishing it without its stopped card closes it.
    #[test]
    fn an_idea_of_one_closes_without_its_card_and_cannot_be_replanned() {
        let mut w = idea_project();
        let card = w
            .create(json!({"title": "Add login", "description": "x", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let draft_id = text(&card, crate::ideas::IDEA_ID_KEY).unwrap().to_string();
        let run_id = text(&w.card(&id), "run_id").unwrap().to_string();
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "cancelled"}));
        w.tick();
        let draft = w.doc(&DRAFT, &draft_id);
        assert_eq!(draft["idea"]["status"], json!("needs_owner"));
        let shown = crate::brainstorm::public(&crate::evidence_q::Live, &w.view, &w.config, w.now, &draft).unwrap();
        let actions: Vec<&str> = shown["attention"]["actions"]
            .as_array()
            .expect("attention")
            .iter()
            .filter_map(|a| a["id"].as_str())
            .collect();
        assert_eq!(actions, ["retry", "finish_without"]);
        let owner = crate::command::run::ActionContext::owner();
        let act = |w: &mut World, action: &str| {
            let body = obj(json!({"action": action}));
            w.run(|_, ctx| crate::brainstorm::idea(ctx, &draft_id, &body, &owner))
        };
        assert_eq!(
            act(&mut w, "replan").unwrap_err(),
            Rejection::Conflict(crate::brainstorm::CARD_IDEA_NO_REPLAN.to_string())
        );
        act(&mut w, "finish_without").unwrap();
        let idea = w.doc(&DRAFT, &draft_id)["idea"].clone();
        assert_eq!(
            (&idea["status"], &idea["dropped_card_ids"]),
            (&json!("closed"), &json!([id]))
        );
    }
}
