//! Plan extraction and validation (`controller.py:50-154`), and the few Python text and JSON rules the run
//! pipeline must reproduce byte for byte (`plan::py`).
//!
//! `structured` reads the JSON object an agent's answer carries: the typed `data` object when it has `tasks` or
//! `approved`, else the summary text, unfenced, as JSON, else the last object that ends the text after some prose.
//! `validate_plan` admits a bounded task DAG (1 to 12 tasks, unique identifier ids, bounded titles and prompts, an
//! allowed harness, bounded requirements, known acyclic dependencies). `single_step` folds a plan into one step
//! unless the project wants parallel steps or the tasks need different machines. `resolve_machines` holds the
//! machines a plan names to the machines that can take the project's work (PLAN-MACHINES-01).

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::engine::Rejection;

/// v1's bound on plan tasks (`controller.py:89`).
pub const MAX_PLAN_TASKS: usize = 12;
/// v1's bound on a task title, in characters (`controller.py:99`).
pub const MAX_TASK_TITLE: usize = 240;
/// v1's bound on a task prompt, in characters (`controller.py:101`).
pub const MAX_TASK_PROMPT: usize = 12_000;
/// v1's bound on `machines` and `capabilities` (`controller.py:110`).
pub const MAX_REQUIREMENT_VALUES: usize = 12;
/// How many `{` positions `_trailing_object` tries before giving up (`controller.py:74`).
pub const TRAILING_OBJECT_TRIES: usize = 64;
/// The prompt budget `single_step` shares among the parts (`controller.py:146`): `(11000 - 400 n) // n` each.
pub const SINGLE_STEP_BUDGET: i64 = 11_000;
/// What `single_step` subtracts per part from [`SINGLE_STEP_BUDGET`].
pub const SINGLE_STEP_PART_OVERHEAD: i64 = 400;

const NOT_AN_OBJECT: &str = "Expected a JSON object from the agent";

fn bad(message: &str) -> Rejection {
    Rejection::BadRequest(message.to_string())
}

/// v1 `structured` (`controller.py:50-66`): the JSON object a result carries.
///
/// A `summary` that is not text is v1's `AttributeError` on `.strip()`; it is refused here with
/// [`py::NOT_TEXT`], which callers treat like any other invalid result.
///
/// Known divergence from v1's `json.loads`: parsing goes through serde_json, which rejects the `NaN`, `Infinity`
/// and out-of-range (`1e400`) literals Python accepts, refuses nesting deeper than 128 levels (Python allows
/// about 990), and turns integers beyond 64 bits into floats. Such an answer falls to "Expected a JSON object
/// from the agent" here where v1 would accept it. No well-formed plan or review verdict uses these forms.
pub fn structured(result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
    if let Some(Value::Object(data)) = result.get("data")
        && (data.contains_key("tasks") || data.contains_key("approved"))
    {
        return Ok(data.clone());
    }
    let raw = match result.get("summary") {
        None => "",
        Some(Value::String(text)) => text.as_str(),
        Some(_) => return Err(bad(py::NOT_TEXT)),
    };
    let mut raw = py::strip(raw).to_string();
    if raw.starts_with("```") {
        let lines = py::splitlines(&raw);
        let inner = if lines.len() > 2 {
            lines[1..lines.len() - 1].join("\n")
        } else {
            String::new()
        };
        raw = py::strip(&inner).to_string();
    }
    let value = match serde_json::from_str::<Value>(&raw) {
        Ok(value) => value,
        Err(_) => match trailing_object(&raw) {
            Some(object) => Value::Object(object),
            None => return Err(bad(NOT_AN_OBJECT)),
        },
    };
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(bad(NOT_AN_OBJECT)),
    }
}

/// v1 `_trailing_object` (`controller.py:69-84`): a plan or verdict object that ends the answer after some prose.
pub fn trailing_object(raw: &str) -> Option<Map<String, Value>> {
    let mut text = py::rstrip(raw);
    // `re.sub(r"\n?```\s*$", "", text)` on rstripped text: a closing fence at the very end, with its newline.
    if let Some(head) = text.strip_suffix("```") {
        text = head.strip_suffix('\n').unwrap_or(head);
    }
    let text = py::rstrip(text);
    let mut position = text.len();
    for _ in 0..TRAILING_OBJECT_TRIES {
        position = text[..position].rfind('{')?;
        let mut stream = serde_json::Deserializer::from_str(&text[position..]).into_iter::<Value>();
        let Some(Ok(value)) = stream.next() else {
            continue;
        };
        if position + stream.byte_offset() != text.len() {
            continue;
        }
        if let Value::Object(object) = value
            && (object.contains_key("approved") || object.contains_key("tasks"))
        {
            return Some(object);
        }
    }
    None
}

/// v1 `validate_plan` (`controller.py:87-130`): the plan's tasks, or v1's error text.
///
/// The texts of v1's `identifier` (`ConfigError`) start with `Invalid ` and name the field: `plan task id`,
/// `required worker`, `machines` or `capabilities`.
///
/// Unlike v1, a `null` in `requirements`, one of its fields or `depends_on` counts as left out, and the returned tasks
/// leave it out (PLAN-NULLS-01): an agent that fills every field writes `null` where it requires nothing.
pub fn validate_plan(
    plan: &Map<String, Value>,
    allowed_harnesses: &[String],
) -> Result<Vec<Map<String, Value>>, Rejection> {
    let tasks = match plan.get("tasks") {
        Some(Value::Array(tasks)) if (1..=MAX_PLAN_TASKS).contains(&tasks.len()) => tasks,
        _ => return Err(bad("Planner must return between 1 and 12 tasks")),
    };
    let mut ids: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for task in tasks {
        let Value::Object(task) = task else {
            return Err(bad("Invalid plan task"));
        };
        let task = &without_nulls(task);
        let task_id = py::identifier(task.get("id"), "plan task id")?;
        if ids.contains(&task_id) {
            return Err(bad("Duplicate plan task"));
        }
        ids.push(task_id);
        match task.get("title") {
            Some(Value::String(t)) if (1..=MAX_TASK_TITLE).contains(&py::len(t)) => {}
            _ => return Err(bad("Invalid plan title")),
        }
        match task.get("prompt") {
            Some(Value::String(p)) if (1..=MAX_TASK_PROMPT).contains(&py::len(p)) => {}
            _ => return Err(bad("Invalid plan prompt")),
        }
        let harness_allowed = match task.get("harness") {
            Some(Value::String(h)) => allowed_harnesses.iter().any(|a| a == h),
            _ => false,
        };
        if !harness_allowed {
            return Err(bad("Planner chose a disallowed harness"));
        }
        let empty = Map::new();
        let requirements = match task.get("requirements") {
            None => &empty,
            Some(Value::Object(r))
                if r.keys()
                    .all(|k| ["worker_id", "machines", "capabilities"].contains(&k.as_str())) =>
            {
                r
            }
            Some(_) => return Err(bad("Invalid task requirements")),
        };
        if let Some(worker) = requirements.get("worker_id")
            && py::truthy(worker)
        {
            py::identifier(Some(worker), "required worker")?;
        }
        for field in ["machines", "capabilities"] {
            let values = match requirements.get(field) {
                None => &[][..],
                Some(Value::Array(values)) if values.len() <= MAX_REQUIREMENT_VALUES => values.as_slice(),
                Some(_) => return Err(bad("Invalid task requirements")),
            };
            for value in values {
                py::identifier(Some(value), field)?;
            }
        }
        match task.get("depends_on") {
            None => {}
            Some(Value::Array(deps)) => {
                let mut seen: Vec<&str> = Vec::new();
                for dep in deps {
                    let Value::String(dep) = dep else {
                        return Err(bad("Invalid task dependencies"));
                    };
                    if seen.contains(&dep.as_str()) {
                        return Err(bad("Invalid task dependencies"));
                    }
                    seen.push(dep);
                }
            }
            Some(_) => return Err(bad("Invalid task dependencies")),
        }
        out.push(task.clone());
    }
    let mut remaining: Vec<(String, Vec<String>)> = out
        .iter()
        .map(|t| (t["id"].as_str().unwrap_or_default().to_string(), depends_on(t)))
        .collect();
    if remaining
        .iter()
        .any(|(id, deps)| deps.iter().any(|d| !ids.contains(d)) || deps.contains(id))
    {
        return Err(bad("Unknown or self dependency"));
    }
    let mut complete: Vec<String> = Vec::new();
    while !remaining.is_empty() {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|(_, deps)| deps.iter().all(|d| complete.contains(d)))
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            return Err(bad("Cyclic task plan"));
        }
        remaining.retain(|(id, _)| !ready.contains(id));
        complete.extend(ready);
    }
    Ok(out)
}

/// `task` without a `null` `requirements` or `depends_on`, and without the `null` fields of its `requirements`.
fn without_nulls(task: &Map<String, Value>) -> Map<String, Value> {
    let mut task = task.clone();
    task.retain(|key, value| !(value.is_null() && ["requirements", "depends_on"].contains(&key.as_str())));
    if let Some(Value::Object(requirements)) = task.get_mut("requirements") {
        requirements.retain(|_, value| !value.is_null());
    }
    task
}

/// A validated task's `depends_on`, or nothing.
pub fn depends_on(task: &Map<String, Value>) -> Vec<String> {
    match task.get("depends_on") {
        Some(Value::Array(deps)) => deps.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

/// A project's `allowed_harnesses` as v1 reads it, `["codex", "claude"]` when absent. A value that is not a list
/// of strings allows nothing (v1's `in` would only match equal values).
pub fn allowed_harnesses(project: &Value) -> Vec<String> {
    match project.get("allowed_harnesses") {
        None => vec!["codex".to_string(), "claude".to_string()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        Some(_) => Vec::new(),
    }
}

/// PLAN-MACHINES-01: a machine that can take a project's work, an enabled node enrolled for the project as its worker
/// registered (`nodes::project_machines`). The planner is told of these, and a plan's `requirements.machines` must
/// name them: a step matches a worker's machine name exactly, so any other word keeps it queued forever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// The machine name the worker registered.
    pub name: String,
    /// The worker (node) id.
    pub worker_id: String,
    /// The system it runs on (`windows`, `macos`, `linux`), from the worker's `os:<system>` capability; `None` when
    /// it does not say.
    pub os: Option<String>,
    /// The harnesses the worker offers.
    pub harnesses: Vec<String>,
    /// DESKTOP-AGENTS-01: those of `harnesses` that can see and drive the machine's desktop
    /// (`nodes::desktop_agents`); filled by `nodes::planning_machines` only.
    pub desktop: Vec<String>,
}

/// DESKTOP-AGENTS-01: the capability a plan task requires (`requirements.capabilities`) when it must see and drive a
/// desktop app. No worker registers it: the controller turns it into the agents that can ([`desktop_choice`]) and takes
/// it off the step ([`without_computer_use`]).
pub const COMPUTER_USE_CAPABILITY: &str = "computer_use";

/// DESKTOP-AGENTS-01: `requirements` without [`COMPUTER_USE_CAPABILITY`], which no worker offers.
pub fn without_computer_use(mut requirements: Map<String, Value>) -> Map<String, Value> {
    if let Some(Value::Array(wanted)) = requirements.get_mut("capabilities") {
        wanted.retain(|c| c.as_str() != Some(COMPUTER_USE_CAPABILITY));
    }
    requirements
}

/// DESKTOP-AGENTS-01: for a task that requires [`COMPUTER_USE_CAPABILITY`], the machines that can take it, each with its
/// agents of `allowed` that can drive its desktop: those the task names (by machine or `worker_id`), else any of
/// `machines`. `None` for any other task, and when no such machine has one: the task then goes where any task would.
pub fn desktop_choice(
    task: &Map<String, Value>,
    machines: &[Machine],
    allowed: &[String],
) -> Option<BTreeMap<String, Vec<String>>> {
    let required = task.get("requirements")?;
    let listed = |key: &str| -> Vec<&str> {
        required
            .get(key)
            .and_then(Value::as_array)
            .map(|m| m.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    if !listed("capabilities").contains(&COMPUTER_USE_CAPABILITY) {
        return None;
    }
    let named = listed("machines");
    let worker = required
        .get("worker_id")
        .and_then(Value::as_str)
        .filter(|w| !w.is_empty());
    let mut choice: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in machines {
        if !(named.is_empty() || named.contains(&m.name.as_str())) || worker.is_some_and(|w| w != m.worker_id) {
            continue;
        }
        for agent in m.desktop.iter().filter(|a| allowed.contains(a)) {
            let agents = choice.entry(m.name.clone()).or_default();
            if !agents.contains(agent) {
                agents.push(agent.clone());
            }
        }
    }
    (!choice.is_empty()).then_some(choice)
}

/// Every agent of a [`desktop_choice`], once.
pub fn desktop_agents_of(choice: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut agents: Vec<String> = choice.values().flatten().cloned().collect();
    agents.sort();
    agents.dedup();
    agents
}

/// PLAN-MACHINES-01: the system words a plan may use instead of machine names, and the system (a worker's
/// `os:<system>` capability) each stands for. A machine with that very name wins.
pub const OS_WORDS: [(&str, &str); 6] = [
    ("windows", "windows"),
    ("win", "windows"),
    ("macos", "macos"),
    ("mac", "macos"),
    ("linux", "linux"),
    ("ubuntu", "linux"),
];

/// The system an OS word stands for, case ignored ([`OS_WORDS`]).
pub fn os_word(name: &str) -> Option<&'static str> {
    OS_WORDS
        .iter()
        .find(|(word, _)| word.eq_ignore_ascii_case(name))
        .map(|(_, os)| *os)
}

/// The machines as a refusal or a queue explanation lists them: `win-box (windows), mac-mini (macos)`, or `none`.
pub fn machine_list(machines: &[Machine]) -> String {
    let mut listed: Vec<String> = Vec::new();
    for machine in machines {
        let entry = match &machine.os {
            Some(os) => format!("{} ({os})", machine.name),
            None => machine.name.clone(),
        };
        if !listed.contains(&entry) {
            listed.push(entry);
        }
    }
    if listed.is_empty() {
        "none".to_string()
    } else {
        listed.join(", ")
    }
}

/// The machine names one requested name stands for: itself when a machine has that name; the machines whose name
/// is the same but for case; else, for an OS word, every machine of that system. Empty when none.
fn machines_named(name: &str, machines: &[Machine]) -> Vec<String> {
    let names = |keep: &dyn Fn(&Machine) -> bool| {
        let mut found: Vec<String> = Vec::new();
        for machine in machines.iter().filter(|m| keep(m)) {
            if !found.contains(&machine.name) {
                found.push(machine.name.clone());
            }
        }
        found
    };
    let exact = names(&|m| m.name == name);
    if !exact.is_empty() {
        return exact;
    }
    let cased = names(&|m| m.name.eq_ignore_ascii_case(name));
    if !cased.is_empty() {
        return cased;
    }
    match os_word(name) {
        Some(os) => names(&|m| m.os.as_deref() == Some(os)),
        None => Vec::new(),
    }
}

/// PLAN-MACHINES-01: the plan with every task's `requirements.machines` naming machines that can take the project's
/// work, or why it cannot. A known machine name is kept; one that differs only in case becomes the machine's name; an
/// OS word ([`OS_WORDS`]) that no machine is named becomes the machines of that system, when their workers report it.
/// Any other name refuses the plan, naming it and listing the machines, so the planner can be asked again. A task
/// whose requirements are malformed is left as it is for [`validate_plan`] to refuse.
pub fn resolve_machines(plan: &Map<String, Value>, machines: &[Machine]) -> Result<Map<String, Value>, String> {
    let mut out = plan.clone();
    let Some(Value::Array(tasks)) = out.get_mut("tasks") else {
        return Ok(out);
    };
    for task in tasks.iter_mut() {
        let Value::Object(task) = task else {
            continue;
        };
        let id = task.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        let Some(Value::Object(requirements)) = task.get_mut("requirements") else {
            continue;
        };
        let Some(Value::Array(wanted)) = requirements.get("machines") else {
            continue;
        };
        if !wanted.iter().all(Value::is_string) {
            continue;
        }
        let mut resolved: Vec<String> = Vec::new();
        for name in wanted.iter().filter_map(Value::as_str) {
            let found = machines_named(name, machines);
            if found.is_empty() {
                let system = match os_word(name) {
                    Some(os) if machines.iter().any(|m| m.os.is_some()) => format!(" or runs {os}"),
                    Some(_) if !machines.is_empty() => " (their workers do not report a system)".to_string(),
                    _ => String::new(),
                };
                return Err(format!(
                    "Plan task {id} needs machine '{name}', and no machine enrolled for this project has that \
                     name{system}. Machines: {}. Set requirements.machines to names from that list, or leave \
                     requirements out.",
                    machine_list(machines)
                ));
            }
            for name in found {
                if !resolved.contains(&name) {
                    resolved.push(name);
                }
            }
        }
        resolved.truncate(MAX_REQUIREMENT_VALUES);
        requirements.insert(
            "machines".to_string(),
            Value::Array(resolved.into_iter().map(Value::String).collect()),
        );
    }
    Ok(out)
}

/// PLAN-MACHINES-01: why a step that requires the machines `wanted` can never be placed, when none of them is the name
/// of a machine that can take its project's work: `it needs machine 'windows', and no enrolled machine has that
/// name (machines: …)`. `None` when it names no machine or names one that exists.
pub fn unknown_machines(wanted: &[String], machines: &[Machine]) -> Option<String> {
    if wanted.is_empty() || wanted.iter().any(|w| machines.iter().any(|m| &m.name == w)) {
        return None;
    }
    let quoted: Vec<String> = wanted.iter().map(|w| format!("'{w}'")).collect();
    let (needs, has) = if quoted.len() == 1 {
        (format!("machine {}", quoted[0]), "that name")
    } else {
        (
            format!("one of the machines {}", quoted.join(", ")),
            "any of these names",
        )
    };
    Some(format!(
        "it needs {needs}, and no enrolled machine has {has} (machines: {})",
        machine_list(machines)
    ))
}

/// v1 `single_step` (`controller.py:132-154`) with the shape P1-01 fixed: the folded plan, or the plan unchanged
/// when it does not validate (as [`crate::pipeline::advance`] returns no events on error). Callers that must
/// surface the refusal use [`try_single_step`].
pub fn single_step(plan: Map<String, Value>, project: &Value) -> Map<String, Value> {
    match try_single_step(plan.clone(), project) {
        Ok(folded) => folded,
        Err(_) => plan,
    }
}

/// v1 `single_step` (`controller.py:132-154`): one task that implements the whole plan, unless the plan has one
/// task, the project has `parallel_steps: true`, or the tasks need different machines. A plan that fails
/// `validate_plan` is refused with v1's `ValueError` text.
pub fn try_single_step(plan: Map<String, Value>, project: &Value) -> Result<Map<String, Value>, Rejection> {
    let tasks = validate_plan(&plan, &allowed_harnesses(project))?;
    let requirement_shapes: Vec<String> = {
        let mut shapes: Vec<String> = tasks
            .iter()
            .map(|t| py::dumps(t.get("requirements").unwrap_or(&Value::Object(Map::new())), true))
            .collect();
        shapes.sort();
        shapes.dedup();
        shapes
    };
    if tasks.len() == 1 || project.get("parallel_steps") == Some(&Value::Bool(true)) || requirement_shapes.len() > 1 {
        return Ok(plan);
    }
    let mut ordered: Vec<&Map<String, Value>> = Vec::new();
    let mut done: Vec<String> = Vec::new();
    while ordered.len() < tasks.len() {
        let ready: Vec<&Map<String, Value>> = tasks
            .iter()
            .filter(|t| {
                let id = t["id"].as_str().unwrap_or_default();
                !done.iter().any(|d| d == id) && depends_on(t).iter().all(|d| done.contains(d))
            })
            .collect();
        for task in &ready {
            done.push(task["id"].as_str().unwrap_or_default().to_string());
        }
        ordered.extend(ready);
    }
    let n = tasks.len() as i64;
    let share = (SINGLE_STEP_BUDGET - SINGLE_STEP_PART_OVERHEAD * n).div_euclid(n);
    let parts: Vec<String> = ordered
        .iter()
        .enumerate()
        .map(|(index, task)| {
            format!(
                "Part {}: {}\n{}",
                index + 1,
                task["title"].as_str().unwrap_or_default(),
                py::slice(task["prompt"].as_str().unwrap_or_default(), 0, share)
            )
        })
        .collect();
    let prompt = format!(
        "Implement every part of this plan in this one step. Run your own subagents in parallel for parts that do not \
         depend on each other, then make sure the parts fit together.\n\n{}",
        parts.join("\n\n")
    );
    let summary = match plan.get("summary") {
        Some(value) if py::truthy(value) => py::str(value),
        _ => String::new(),
    };
    let first = ordered[0];
    let title = if py::strip(&summary).is_empty() {
        first["title"].as_str().unwrap_or_default().to_string()
    } else {
        let line = py::splitlines(py::strip(&summary)).first().copied().unwrap_or_default();
        py::slice(line, 0, MAX_TASK_TITLE as i64).to_string()
    };
    let mut task = Map::new();
    task.insert("id".to_string(), first["id"].clone());
    task.insert("title".to_string(), Value::String(title));
    task.insert("prompt".to_string(), Value::String(prompt));
    task.insert("harness".to_string(), first["harness"].clone());
    task.insert("depends_on".to_string(), Value::Array(Vec::new()));
    if let Some(requirements) = first.get("requirements")
        && py::truthy(requirements)
    {
        task.insert("requirements".to_string(), requirements.clone());
    }
    let mut out = plan;
    out.insert("tasks".to_string(), Value::Array(vec![Value::Object(task)]));
    out.insert(
        "planned_parts".to_string(),
        Value::Array(ordered.iter().map(|t| t["title"].clone()).collect()),
    );
    Ok(out)
}

/// The Python behaviour the pipeline reproduces: `str.strip`, `str.splitlines`, `str.capitalize`, slicing by code
/// point, truthiness, `str()`, `json.dumps` with its default separators and `ensure_ascii`, and v1's `identifier`.
pub mod py {
    use serde_json::{Map, Number, Value};

    use crate::engine::Rejection;

    /// v1 raises `AttributeError` when a text field is not text; the port refuses with this text.
    pub const NOT_TEXT: &str = "Expected text from the agent";

    /// Python's `str.isspace` for one character: Unicode white space plus the four separators `\x1c`-`\x1f`.
    pub fn isspace(c: char) -> bool {
        c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
    }

    /// `str.strip()`.
    pub fn strip(s: &str) -> &str {
        s.trim_matches(isspace)
    }

    /// `str.rstrip()`.
    pub fn rstrip(s: &str) -> &str {
        s.trim_end_matches(isspace)
    }

    /// `len(str)`: code points.
    pub fn len(s: &str) -> usize {
        s.chars().count()
    }

    /// `s[start:end]` by code point, for non-negative `start` and a non-negative `end`.
    pub fn slice(s: &str, start: usize, end: i64) -> &str {
        let end = usize::try_from(end.max(0)).unwrap_or(usize::MAX);
        if start >= end {
            return "";
        }
        let byte = |n: usize| s.char_indices().nth(n).map_or(s.len(), |(i, _)| i);
        &s[byte(start)..byte(end)]
    }

    /// `s[:n]` by code point.
    pub fn clip(s: &str, n: usize) -> &str {
        slice(s, 0, n as i64)
    }

    /// `str.splitlines()`: every Python line boundary, `\r\n` as one.
    pub fn splitlines(s: &str) -> Vec<&str> {
        let mut lines = Vec::new();
        let mut start = 0;
        let mut chars = s.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            let boundary = matches!(
                c,
                '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
            );
            if !boundary {
                continue;
            }
            lines.push(&s[start..i]);
            let mut next = i + c.len_utf8();
            if c == '\r'
                && let Some(&(j, '\n')) = chars.peek()
            {
                chars.next();
                next = j + 1;
            }
            start = next;
        }
        if start < s.len() {
            lines.push(&s[start..]);
        }
        lines
    }

    /// `str.capitalize()`: the first character upper case, the rest lower case.
    pub fn capitalize(s: &str) -> String {
        let mut chars = s.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
            None => String::new(),
        }
    }

    /// Python truthiness of a JSON value.
    pub fn truthy(value: &Value) -> bool {
        crate::entities::run::truthy(value)
    }

    /// v1 `identifier`: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`, else `Invalid <name>`.
    pub fn identifier(value: Option<&Value>, name: &str) -> Result<String, Rejection> {
        match value {
            Some(Value::String(s)) if is_identifier(s) => Ok(s.clone()),
            _ => Err(Rejection::BadRequest(format!("Invalid {name}"))),
        }
    }

    /// Whether a text matches v1's identifier pattern.
    pub fn is_identifier(s: &str) -> bool {
        let bytes = s.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 96
            && bytes[0].is_ascii_alphanumeric()
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    }

    /// Whether a text is 40 lower-case hex digits, v1's `re.fullmatch(r"[a-f0-9]{40}", ...)`.
    pub fn is_sha(value: Option<&Value>) -> bool {
        matches!(value, Some(Value::String(s)) if s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    }

    /// `str(value)` for a JSON value: text as is, `None`, `True`, `False`, numbers as Python prints them, and lists
    /// and objects as Python's `repr` (keys in the stored order).
    pub fn str(value: &Value) -> String {
        match value {
            Value::String(s) => s.clone(),
            other => repr(other),
        }
    }

    /// Python's `repr` of a JSON value.
    pub fn repr(value: &Value) -> String {
        match value {
            Value::Null => "None".to_string(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            Value::Number(n) => number(n),
            Value::String(s) => repr_str(s),
            Value::Array(items) => format!("[{}]", items.iter().map(repr).collect::<Vec<_>>().join(", ")),
            Value::Object(map) => format!(
                "{{{}}}",
                map.iter()
                    .map(|(k, v)| format!("{}: {}", repr_str(k), repr(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    fn repr_str(s: &str) -> String {
        let quote = if s.contains('\'') && !s.contains('"') {
            '"'
        } else {
            '\''
        };
        let mut out = String::with_capacity(s.len() + 2);
        out.push(quote);
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c == quote => {
                    out.push('\\');
                    out.push(c);
                }
                c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push(quote);
        out
    }

    /// A JSON number as Python's `json.dumps` and `repr` print it: integers as digits, floats as `repr(float)`.
    pub fn number(n: &Number) -> String {
        if n.is_i64() || n.is_u64() {
            return n.to_string();
        }
        float(n.as_f64().unwrap_or(0.0))
    }

    /// `repr(float)`: the shortest round-trip digits, positional for decimal exponents -4..16, else `d.ddde+XX`.
    pub fn float(f: f64) -> String {
        if f.is_nan() {
            return "NaN".to_string();
        }
        if f.is_infinite() {
            return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
        }
        let sci = format!("{f:e}");
        let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
        let exponent: i32 = exponent.parse().unwrap_or(0);
        let negative = mantissa.starts_with('-');
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        let sign = if negative { "-" } else { "" };
        if (-4..16).contains(&exponent) {
            let point = exponent + 1;
            let body = if point <= 0 {
                format!("0.{}{}", "0".repeat(point.unsigned_abs() as usize), digits)
            } else if point as usize >= digits.len() {
                format!("{}{}.0", digits, "0".repeat(point as usize - digits.len()))
            } else {
                format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
            };
            format!("{sign}{body}")
        } else {
            let mantissa = if digits.len() > 1 {
                format!("{}.{}", &digits[..1], &digits[1..])
            } else {
                digits
            };
            let esign = if exponent < 0 { '-' } else { '+' };
            format!("{sign}{mantissa}e{esign}{:02}", exponent.unsigned_abs())
        }
    }

    /// `json.dumps(value)` with Python's default separators `", "` and `": "` and `ensure_ascii=True`. Keys are
    /// written in the map's (sorted) order, which is `sort_keys=True`; `sort_keys` only documents the call site.
    /// This holds only while no workspace crate enables serde_json's `preserve_order`; the test
    /// `dumps_sorts_keys_and_map_iteration_stays_sorted` guards it.
    pub fn dumps(value: &Value, sort_keys: bool) -> String {
        let _ = sort_keys;
        let mut out = String::new();
        write(&mut out, value, true);
        out
    }

    /// `json.dumps(value, ensure_ascii=False)`.
    pub fn dumps_unicode(value: &Value) -> String {
        let mut out = String::new();
        write(&mut out, value, false);
        out
    }

    fn write(out: &mut String, value: &Value, ascii: bool) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&number(n)),
            Value::String(s) => write_str(out, s, ascii),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write(out, item, ascii);
                }
                out.push(']');
            }
            Value::Object(map) => write_map(out, map, ascii),
        }
    }

    fn write_map(out: &mut String, map: &Map<String, Value>, ascii: bool) {
        out.push('{');
        for (i, (key, value)) in map.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            write_str(out, key, ascii);
            out.push_str(": ");
            write(out, value, ascii);
        }
        out.push('}');
    }

    fn write_str(out: &mut String, s: &str, ascii: bool) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c if ascii && !(' '..='~').contains(&c) => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }

    /// The lower-hex SHA-256 of a text, as `hashlib.sha256(text.encode()).hexdigest()`.
    pub fn sha256_hex(text: &str) -> String {
        hex::encode(kordlet_types::sha256(text.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn task(id: &str, deps: &[&str]) -> Value {
        json!({"id": id, "title": id, "prompt": "Task", "harness": "codex", "depends_on": deps})
    }

    fn both() -> Vec<String> {
        vec!["codex".into(), "claude".into()]
    }

    fn err(text: &str) -> Rejection {
        Rejection::BadRequest(text.into())
    }

    #[test]
    fn structured_prefers_typed_data_then_the_summary_then_a_trailing_object() {
        let typed = obj(json!({"summary": "x", "data": {"tasks": [], "other": 1}}));
        assert_eq!(structured(&typed), Ok(obj(json!({"tasks": [], "other": 1}))));
        let verdict = obj(json!({"summary": "{\"approved\": true, \"summary\": \"ok\"}"}));
        assert_eq!(structured(&verdict).map(|m| m["approved"].clone()), Ok(json!(true)));
        let fenced = obj(json!({"summary": "  ```json\n{\"tasks\": [1]}\n```  "}));
        assert_eq!(structured(&fenced), Ok(obj(json!({"tasks": [1]}))));
        let prose = obj(json!({"summary": "Here is the plan.\n{\"summary\": \"s\", \"tasks\": []}\n```"}));
        assert_eq!(structured(&prose), Ok(obj(json!({"summary": "s", "tasks": []}))));
        // Data without a plan or verdict key is ignored and the summary is read.
        let plain = obj(json!({"summary": "{\"a\": 1}", "data": {"git": {}}}));
        assert_eq!(structured(&plain), Ok(obj(json!({"a": 1}))));
        for summary in [
            "",
            "[1, 2]",
            "not json",
            "prose then {\"a\": 1}",
            "{\"tasks\": []} and an outro",
        ] {
            assert_eq!(
                structured(&obj(json!({"summary": summary}))),
                Err(err(NOT_AN_OBJECT)),
                "{summary}"
            );
        }
        assert_eq!(structured(&obj(json!({}))), Err(err(NOT_AN_OBJECT)));
        assert_eq!(structured(&obj(json!({"summary": 3}))), Err(err(py::NOT_TEXT)));
    }

    #[test]
    fn a_trailing_object_is_found_within_sixty_four_tries_and_must_end_the_text() {
        let nested = "Answer: {\"approved\": false, \"summary\": \"x {y}\", \"n\": {\"m\": {}}}";
        assert_eq!(
            trailing_object(nested).map(|m| m["approved"].clone()),
            Some(json!(false))
        );
        // Sixty-four braces after the object push it out of reach.
        let far = format!("{{\"tasks\": []}} {}", "{".repeat(64));
        assert_eq!(trailing_object(&far), None);
        let near = format!("{}{{\"tasks\": []}}", "{ ".repeat(10));
        assert!(trailing_object(&near).is_some());
        assert_eq!(
            trailing_object("{\"approved\": true}\n```"),
            Some(obj(json!({"approved": true})))
        );
        assert_eq!(trailing_object("{\"other\": true}"), None);
    }

    // DESKTOP-AGENTS-01
    #[test]
    fn a_task_that_needs_computer_use_goes_to_the_agents_that_have_it() {
        let machine = |name: &str, desktop: &[&str]| Machine {
            name: name.into(),
            worker_id: format!("w-{name}"),
            os: None,
            harnesses: vec!["claude".into(), "codex".into()],
            desktop: desktop.iter().map(|d| d.to_string()).collect(),
        };
        let machines = [
            machine("mac", &["claude"]),
            machine("win", &["codex"]),
            machine("box", &[]),
        ];
        let task = |requirements: Value| obj(json!({"id": "a", "requirements": requirements}));
        let allowed = ["claude".to_string(), "codex".to_string()];
        let choice = |requirements: Value| json!(desktop_choice(&task(requirements), &machines, &allowed));
        assert_eq!(
            choice(json!({"machines": ["win"], "capabilities": ["computer_use"]})),
            json!({"win": ["codex"]})
        );
        assert_eq!(
            choice(json!({"capabilities": ["computer_use"]})),
            json!({"mac": ["claude"], "win": ["codex"]})
        );
        assert_eq!(
            choice(json!({"capabilities": ["computer_use"], "worker_id": "w-win"})),
            json!({"win": ["codex"]})
        );
        assert_eq!(
            choice(json!({"machines": ["box"], "capabilities": ["computer_use"]})),
            Value::Null
        );
        assert_eq!(choice(json!({"machines": ["win"]})), Value::Null);
        let only_codex = desktop_choice(
            &task(json!({"capabilities": ["computer_use"]})),
            &machines,
            &allowed[1..],
        );
        assert_eq!(
            json!(only_codex),
            json!({"win": ["codex"]}),
            "a machine without an allowed agent is left out"
        );
        assert_eq!(
            without_computer_use(obj(
                json!({"machines": ["win"], "capabilities": ["computer_use", "gpu"]})
            )),
            obj(json!({"machines": ["win"], "capabilities": ["gpu"]}))
        );
    }

    // PLAN-NULLS-01: a planner that fills every field writes `null` where a task requires nothing.
    #[test]
    fn a_null_requirement_counts_as_left_out() {
        let plan = obj(json!({"summary": "s", "tasks": [
            {"id": "a", "title": "t", "prompt": "p", "harness": "codex", "depends_on": null,
             "requirements": {"capabilities": null, "machines": ["host-a"], "worker_id": null}},
            {"id": "b", "title": "t", "prompt": "p", "harness": "codex", "depends_on": ["a"], "requirements": null}]}));
        let tasks = validate_plan(&plan, &["codex".to_string()]).expect("valid");
        assert_eq!(tasks[0]["requirements"], json!({"machines": ["host-a"]}));
        assert!(!tasks[0].contains_key("depends_on") && !tasks[1].contains_key("requirements"));
        assert_eq!(depends_on(&tasks[1]), ["a"]);
        let machines = [Machine {
            name: "host-a".into(),
            worker_id: "w".into(),
            os: None,
            harnesses: vec![],
            desktop: vec![],
        }];
        assert!(resolve_machines(&plan, &machines).is_ok());
        let wrong = obj(
            json!({"tasks": [{"id": "a", "title": "t", "prompt": "p", "harness": "codex",
            "requirements": {"machines": "host-a"}}]}),
        );
        assert!(validate_plan(&wrong, &["codex".to_string()]).is_err());
    }

    #[test]
    fn plans_are_bounded_unique_allowed_and_acyclic() {
        let plan = |tasks: Vec<Value>| obj(json!({"tasks": tasks}));
        assert_eq!(
            validate_plan(&plan(vec![task("a", &[]), task("b", &["a"])]), &["codex".into()]).map(|t| t.len()),
            Ok(2)
        );
        let cases: Vec<(Vec<Value>, &str)> = vec![
            (vec![task("a", &["b"]), task("b", &["a"])], "Cyclic task plan"),
            (vec![task("a", &["missing"])], "Unknown or self dependency"),
            (vec![task("a", &["a"])], "Unknown or self dependency"),
            (vec![task("a", &[]), task("a", &[])], "Duplicate plan task"),
            (vec![], "Planner must return between 1 and 12 tasks"),
            (
                (0..13).map(|i| task(&format!("t{i}"), &[])).collect(),
                "Planner must return between 1 and 12 tasks",
            ),
            (vec![json!("a")], "Invalid plan task"),
            (vec![json!({"id": "-a"})], "Invalid plan task id"),
            (
                vec![json!({"id": "a", "title": "", "prompt": "p", "harness": "codex"})],
                "Invalid plan title",
            ),
            (
                vec![json!({"id": "a", "title": "t".repeat(241), "prompt": "p", "harness": "codex"})],
                "Invalid plan title",
            ),
            (
                vec![json!({"id": "a", "title": "t", "prompt": "p".repeat(12_001), "harness": "codex"})],
                "Invalid plan prompt",
            ),
            (
                vec![json!({"id": "a", "title": "t", "prompt": "p", "harness": "other"})],
                "Planner chose a disallowed harness",
            ),
            (
                vec![json!({"id": "a", "title": "t", "prompt": "p", "harness": "codex", "requirements": {"os": "x"}})],
                "Invalid task requirements",
            ),
            (
                vec![
                    json!({"id": "a", "title": "t", "prompt": "p", "harness": "codex", "requirements": {"worker_id": "bad id"}}),
                ],
                "Invalid required worker",
            ),
            (
                vec![
                    json!({"id": "a", "title": "t", "prompt": "p", "harness": "codex", "requirements": {"machines": vec!["x"; 13]}}),
                ],
                "Invalid task requirements",
            ),
            (
                vec![
                    json!({"id": "a", "title": "t", "prompt": "p", "harness": "codex", "requirements": {"capabilities": ["no space"]}}),
                ],
                "Invalid capabilities",
            ),
            (
                vec![json!({"id": "a", "title": "t", "prompt": "p", "harness": "codex", "depends_on": ["b", "b"]})],
                "Invalid task dependencies",
            ),
            (
                vec![json!({"id": "a", "title": "t", "prompt": "p", "harness": "codex", "depends_on": [1]})],
                "Invalid task dependencies",
            ),
        ];
        for (tasks, text) in cases {
            assert_eq!(
                validate_plan(&plan(tasks.clone()), &both()),
                Err(err(text)),
                "{tasks:?}"
            );
        }
        // Twelve tasks, a title of 240 characters and a falsy worker id are fine.
        let twelve: Vec<Value> = (0..12).map(|i| task(&format!("t{i}"), &[])).collect();
        assert!(validate_plan(&plan(twelve), &both()).is_ok());
        let edge = json!({"id": "a", "title": "é".repeat(240), "prompt": "p", "harness": "claude",
            "requirements": {"worker_id": "", "machines": ["host-a"]}});
        assert!(validate_plan(&plan(vec![edge]), &both()).is_ok());
    }

    #[test]
    fn single_step_folds_a_serial_plan_into_one_bounded_task() {
        let project = json!({});
        let plan = obj(json!({"summary": "  CSV export\nmore", "tasks": [
            {"id": "b", "title": "Second", "prompt": "B".repeat(6000), "harness": "claude", "depends_on": ["a"]},
            {"id": "a", "title": "First", "prompt": "A".repeat(10), "harness": "codex", "depends_on": [],
             "requirements": {"machines": ["host-a"]}},
        ]}));
        // Different requirements keep the parts separate.
        assert_eq!(
            try_single_step(plan.clone(), &project).map(|p| p["tasks"].as_array().unwrap().len()),
            Ok(2)
        );
        let mut same = plan.clone();
        same["tasks"][1].as_object_mut().unwrap().remove("requirements");
        let folded = try_single_step(same, &project).unwrap();
        let tasks = folded["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        let one = &tasks[0];
        assert_eq!(one["id"], json!("a"));
        assert_eq!(one["title"], json!("CSV export"));
        assert_eq!(one["harness"], json!("codex"));
        assert_eq!(one["depends_on"], json!([]));
        assert!(one.get("requirements").is_none());
        assert_eq!(folded["planned_parts"], json!(["First", "Second"]));
        let share = (11_000 - 400 * 2) / 2;
        let prompt = one["prompt"].as_str().unwrap();
        assert!(prompt.starts_with("Implement every part of this plan in this one step."));
        assert!(prompt.contains(&format!("Part 1: First\n{}\n\nPart 2: Second\n", "A".repeat(10))));
        assert!(prompt.ends_with(&"B".repeat(share as usize)));
        assert!(!prompt.contains(&"B".repeat(share as usize + 1)));
        assert_eq!(folded["summary"], json!("  CSV export\nmore"));
        // Parallel steps and one-task plans stay as they are; no summary takes the first part's title.
        let parallel = try_single_step(plan.clone(), &json!({"parallel_steps": true})).unwrap();
        assert_eq!(parallel, plan);
        let untitled = obj(json!({"tasks": [task("x", &[]), task("y", &["x"])]}));
        assert_eq!(
            try_single_step(untitled, &project).unwrap()["tasks"][0]["title"],
            json!("x")
        );
        // The project's allowed harnesses apply.
        assert_eq!(
            try_single_step(
                obj(json!({"tasks": [task("x", &[])]})),
                &json!({"allowed_harnesses": ["claude"]})
            ),
            Err(err("Planner chose a disallowed harness"))
        );
        // The P1-01 shape: an invalid plan comes back unchanged instead of refused.
        let refused = obj(json!({"tasks": [task("x", &[]), task("y", &["x"])]}));
        assert_eq!(
            single_step(refused.clone(), &json!({"allowed_harnesses": ["claude"]})),
            refused
        );
        let folded = single_step(refused.clone(), &json!({}));
        assert_eq!(folded["tasks"].as_array().map(Vec::len), Some(1));
    }

    fn machine(name: &str, worker: &str, os: Option<&str>) -> Machine {
        Machine {
            name: name.into(),
            worker_id: worker.into(),
            os: os.map(str::to_string),
            harnesses: vec!["codex".into()],
            desktop: vec![],
        }
    }

    fn fleet() -> Vec<Machine> {
        vec![
            machine("mac-mini", "mac-worker", Some("macos")),
            machine("win-box", "win-worker", Some("windows")),
            machine("win-laptop", "laptop-worker", Some("windows")),
        ]
    }

    fn wanting(machines: Value) -> Map<String, Value> {
        obj(json!({"summary": "s", "tasks": [
            {"id": "check", "title": "t", "prompt": "p", "harness": "codex", "depends_on": [],
             "requirements": {"machines": machines}},
            task("other", &[]),
        ]}))
    }

    fn resolved(plan: &Map<String, Value>) -> Value {
        plan["tasks"][0]["requirements"]["machines"].clone()
    }

    // PLAN-MACHINES-01: a machine a plan names by its exact name is kept as it is, and so is a task that names none.
    #[test]
    fn a_plan_naming_an_enrolled_machine_is_kept() {
        let plan = wanting(json!(["win-box"]));
        assert_eq!(resolve_machines(&plan, &fleet()), Ok(plan.clone()));
        let none = obj(json!({"tasks": [task("a", &[])]}));
        assert_eq!(resolve_machines(&none, &[]), Ok(none.clone()));
        // A name that differs only in case is the machine's own name.
        let cased = resolve_machines(&wanting(json!(["WIN-BOX", "win-box"])), &fleet()).unwrap();
        assert_eq!(resolved(&cased), json!(["win-box"]));
        // A malformed list is left for `validate_plan` to refuse.
        let malformed = wanting(json!([5]));
        assert_eq!(resolve_machines(&malformed, &fleet()), Ok(malformed.clone()));
    }

    // PLAN-MACHINES-01: an OS word no machine is named becomes every machine of that system, and a machine named
    // like the word keeps the word.
    #[test]
    fn an_os_word_is_resolved_to_the_machines_of_that_system() {
        for word in ["windows", "win", "Windows"] {
            let plan = resolve_machines(&wanting(json!([word])), &fleet()).unwrap();
            assert_eq!(resolved(&plan), json!(["win-box", "win-laptop"]), "{word}");
        }
        let plan = resolve_machines(&wanting(json!(["mac", "mac-mini"])), &fleet()).unwrap();
        assert_eq!(resolved(&plan), json!(["mac-mini"]));
        let mut named = fleet();
        named.push(machine("windows", "odd-worker", Some("linux")));
        let plan = resolve_machines(&wanting(json!(["windows"])), &named).unwrap();
        assert_eq!(resolved(&plan), json!(["windows"]));
        assert_eq!(os_word("Ubuntu"), Some("linux"));
        assert_eq!(os_word("win-box"), None);
    }

    // PLAN-MACHINES-01: any other name refuses the plan with a reason that names it and lists the machines.
    #[test]
    fn an_unknown_machine_refuses_the_plan_with_the_machines_it_could_name() {
        let refused = resolve_machines(&wanting(json!(["win-box", "gpu-rig"])), &fleet()).unwrap_err();
        assert_eq!(
            refused,
            "Plan task check needs machine 'gpu-rig', and no machine enrolled for this project has that name. Machines: \
             mac-mini (macos), win-box (windows), win-laptop (windows). Set requirements.machines to names from that \
             list, or leave requirements out."
        );
        // An OS word no machine runs, or machines that do not report their system.
        let linux = resolve_machines(&wanting(json!(["linux"])), &fleet()).unwrap_err();
        assert!(linux.contains("'linux', and no machine enrolled for this project has that name or runs linux."));
        let silent = vec![machine("host-a", "w1", None)];
        let windows = resolve_machines(&wanting(json!(["windows"])), &silent).unwrap_err();
        assert!(windows.contains("has that name (their workers do not report a system). Machines: host-a."));
        let alone = resolve_machines(&wanting(json!(["windows"])), &[]).unwrap_err();
        assert!(alone.contains("has that name. Machines: none."), "{alone}");
    }

    // PLAN-MACHINES-01: the queue says which machine a step waits for when none of its machines exists.
    #[test]
    fn a_step_naming_no_enrolled_machine_is_explained_by_its_names() {
        let wanted = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            unknown_machines(&wanted(&["windows"]), &fleet()).as_deref(),
            Some(
                "it needs machine 'windows', and no enrolled machine has that name (machines: mac-mini (macos), \
                 win-box (windows), win-laptop (windows))"
            )
        );
        assert_eq!(
            unknown_machines(&wanted(&["a", "b"]), &[]).as_deref(),
            Some(
                "it needs one of the machines 'a', 'b', and no enrolled machine has any of these names (machines: none)"
            )
        );
        assert_eq!(unknown_machines(&wanted(&["windows", "win-box"]), &fleet()), None);
        assert_eq!(unknown_machines(&[], &fleet()), None);
    }

    #[test]
    fn dumps_sorts_keys_and_map_iteration_stays_sorted() {
        // `py::dumps` relies on serde_json's sorted Map: enabling `preserve_order` anywhere in the workspace
        // would change the submit and receipt digests, so this fails loudly if feature unification turns it on.
        assert_eq!(py::dumps(&json!({"b": 1, "a": 2}), true), "{\"a\": 2, \"b\": 1}");
        let mut map = Map::new();
        map.insert("b".to_string(), json!(1));
        map.insert("a".to_string(), json!(2));
        assert_eq!(map.keys().map(String::as_str).collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn python_text_rules() {
        assert_eq!(py::strip("\u{1c} a \u{a0}\n"), "a");
        assert_eq!(
            py::splitlines("a\r\nb\rc\n\nd\u{2028}e\n"),
            vec!["a", "b", "c", "", "d", "e"]
        );
        assert_eq!(py::splitlines(""), Vec::<&str>::new());
        assert_eq!(py::capitalize("iMPLEMENT"), "Implement");
        assert_eq!(py::slice("héllo", 0, 2), "hé");
        assert_eq!(py::slice("abc", 0, -3), "");
        assert_eq!(py::clip("abc", 10), "abc");
        assert!(py::is_identifier("job-1.a_b") && !py::is_identifier("") && !py::is_identifier(&"a".repeat(97)));
        assert!(py::is_sha(Some(&json!("a".repeat(40)))) && !py::is_sha(Some(&json!("A".repeat(40)))));
        assert_eq!(py::str(&json!(null)), "None");
        assert_eq!(py::str(&json!({"a": [true, "it's"]})), "{'a': [True, \"it's\"]}");
        assert_eq!(py::float(1e16), "1e+16");
        assert_eq!(py::float(1.5e-5), "1.5e-05");
        assert_eq!(py::float(0.0001), "0.0001");
        assert_eq!(py::float(123.0), "123.0");
        assert_eq!(py::float(-2.5), "-2.5");
        assert_eq!(py::float(1234.5678), "1234.5678");
        assert_eq!(
            py::dumps(&json!(["a", {"b": 1.0, "a": "é😀\n\u{7f}"}, null]), true),
            "[\"a\", {\"a\": \"\\u00e9\\ud83d\\ude00\\n\\u007f\", \"b\": 1.0}, null]"
        );
        assert_eq!(py::dumps_unicode(&json!({"k": "é\u{1}"})), "{\"k\": \"é\\u0001\"}");
        assert_eq!(
            py::sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    proptest! {
        #[test]
        fn structured_never_panics_on_any_summary(summary in ".{0,200}", fenced in any::<bool>()) {
            let text = if fenced { format!("```\n{summary}\n```") } else { summary };
            let _ = structured(&obj(json!({"summary": text})));
            let _ = trailing_object(&text);
        }

        #[test]
        fn structured_never_panics_on_brace_soup(parts in prop::collection::vec(
            prop_oneof![Just("{"), Just("}"), Just("\"tasks\""), Just(":"), Just("[]"), Just(","), Just("\"approved\""),
                Just("true"), Just(" "), Just("\n"), Just("```"), Just("é")], 0..60)) {
            let text: String = parts.concat();
            let _ = structured(&obj(json!({"summary": text})));
        }
    }
}
