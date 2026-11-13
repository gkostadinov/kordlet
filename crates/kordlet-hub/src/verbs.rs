//! The 16 hub-v1 verbs and their flags, parsed the way the reference's `argparse` parser does (R:agent-hub
//! section 3): the same defaults, choices and required flags; `--flag value` and `--flag=value`; a unique prefix of
//! a flag stands for it; a value that looks like a flag is refused unless it is a negative number or has a space;
//! `--capability` repeats. A parse error is exit 2 with a usage line on stderr, as `argparse` does.

/// A task change by its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Update,
    Complete,
    Release,
}

/// One verb with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verb {
    Protocol,
    Register {
        agent: Option<String>,
        tool: String,
        project: String,
        thread: String,
        capability: Vec<String>,
    },
    Agents,
    Heartbeat {
        agent: String,
        status: String,
    },
    Send {
        agent: String,
        to: String,
        topic: String,
        task: Option<String>,
        text: String,
    },
    Inbox {
        agent: String,
        all: bool,
        limit: i64,
    },
    Ack {
        agent: String,
        message: String,
    },
    Tasks {
        status: Option<String>,
    },
    TaskShow {
        task: String,
    },
    TaskCreate {
        agent: String,
        title: String,
        description: String,
        project: String,
        assign: Option<String>,
        capability: Vec<String>,
        authorization: String,
    },
    Claim {
        agent: String,
        task: String,
    },
    Change {
        change: Change,
        agent: String,
        task: String,
        text: String,
        status: String,
    },
    Resource {
        acquire: bool,
        agent: String,
        resource: String,
        task: Option<String>,
    },
}

/// The verbs, in the reference's order.
pub const VERBS: &[&str] = &[
    "protocol",
    "register",
    "agents",
    "heartbeat",
    "send",
    "inbox",
    "ack",
    "tasks",
    "task-show",
    "task-create",
    "claim",
    "task-update",
    "complete",
    "release",
    "resource-acquire",
    "resource-release",
];

impl Verb {
    /// The verb's name as typed.
    pub fn name(&self) -> &'static str {
        match self {
            Verb::Protocol => "protocol",
            Verb::Register { .. } => "register",
            Verb::Agents => "agents",
            Verb::Heartbeat { .. } => "heartbeat",
            Verb::Send { .. } => "send",
            Verb::Inbox { .. } => "inbox",
            Verb::Ack { .. } => "ack",
            Verb::Tasks { .. } => "tasks",
            Verb::TaskShow { .. } => "task-show",
            Verb::TaskCreate { .. } => "task-create",
            Verb::Claim { .. } => "claim",
            Verb::Change {
                change: Change::Update, ..
            } => "task-update",
            Verb::Change {
                change: Change::Complete,
                ..
            } => "complete",
            Verb::Change {
                change: Change::Release,
                ..
            } => "release",
            Verb::Resource { acquire: true, .. } => "resource-acquire",
            Verb::Resource { acquire: false, .. } => "resource-release",
        }
    }

    /// The `--agent` of an agent-scoped verb.
    pub fn agent(&self) -> Option<&str> {
        match self {
            Verb::Heartbeat { agent, .. }
            | Verb::Send { agent, .. }
            | Verb::Inbox { agent, .. }
            | Verb::Ack { agent, .. }
            | Verb::TaskCreate { agent, .. }
            | Verb::Claim { agent, .. }
            | Verb::Change { agent, .. }
            | Verb::Resource { agent, .. } => Some(agent),
            _ => None,
        }
    }
}

/// A parse error: exit 2 with `usage` and `message` on stderr; `help` is a `-h` (exit 0 with the usage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub usage: String,
    pub message: String,
    pub help: bool,
}

impl ParseError {
    /// The stderr text (or stdout text for help).
    pub fn text(&self) -> String {
        if self.help {
            format!("{}\n", self.usage)
        } else {
            format!("{}\nkordlet hub: error: {}\n", self.usage, self.message)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Value,
    Flag,
    Append,
    Int,
    Choice(&'static [&'static str]),
}

struct Opt {
    name: &'static str,
    kind: Kind,
    required: bool,
}

const fn opt(name: &'static str, kind: Kind, required: bool) -> Opt {
    Opt { name, kind, required }
}

const STATUS: &[&str] = &["active", "idle", "offline"];
const UPDATE: &[&str] = &["active", "blocked"];

fn options(verb: &str) -> Vec<Opt> {
    use Kind::*;
    let agent = || opt("--agent", Value, true);
    match verb {
        "protocol" | "agents" => vec![],
        "register" => vec![
            opt("--agent", Value, false),
            opt("--tool", Value, false),
            opt("--project", Value, false),
            opt("--thread", Value, false),
            opt("--capability", Append, false),
        ],
        "heartbeat" => vec![agent(), opt("--status", Choice(STATUS), false)],
        "send" => vec![
            agent(),
            opt("--to", Value, true),
            opt("--topic", Value, false),
            opt("--task", Value, false),
            opt("--text", Value, true),
        ],
        "inbox" => vec![agent(), opt("--all", Flag, false), opt("--limit", Int, false)],
        "ack" => vec![agent(), opt("--message", Value, true)],
        "tasks" => vec![opt("--status", Value, false)],
        "task-show" => vec![opt("--task", Value, true)],
        "task-create" => vec![
            agent(),
            opt("--title", Value, true),
            opt("--description", Value, false),
            opt("--project", Value, true),
            opt("--assign", Value, false),
            opt("--capability", Append, false),
            opt("--authorization", Value, true),
        ],
        "claim" => vec![agent(), opt("--task", Value, true)],
        "task-update" => vec![
            agent(),
            opt("--task", Value, true),
            opt("--text", Value, true),
            opt("--status", Choice(UPDATE), false),
        ],
        "complete" | "release" => vec![agent(), opt("--task", Value, true), opt("--text", Value, true)],
        "resource-acquire" | "resource-release" => {
            vec![agent(), opt("--resource", Value, true), opt("--task", Value, false)]
        }
        _ => vec![],
    }
}

fn usage(verb: &str, opts: &[Opt]) -> String {
    let mut parts = vec![format!("usage: kordlet hub {verb} [-h]")];
    for o in opts {
        let meta = o.name.trim_start_matches('-').to_uppercase();
        let shown = match o.kind {
            Kind::Flag => o.name.to_string(),
            Kind::Choice(c) => format!("{} {{{}}}", o.name, c.join(",")),
            _ => format!("{} {meta}", o.name),
        };
        parts.push(if o.required { shown } else { format!("[{shown}]") });
    }
    parts.join(" ")
}

fn negative_number(s: &str) -> bool {
    let rest = &s[1..];
    !rest.is_empty()
        && (rest.chars().all(|c| c.is_ascii_digit())
            || rest.split_once('.').is_some_and(|(a, b)| {
                a.chars().all(|c| c.is_ascii_digit()) && !b.is_empty() && b.chars().all(|c| c.is_ascii_digit())
            }))
}

/// Whether `argparse` reads `s` as a flag rather than a value.
fn flag_like(s: &str) -> bool {
    s.starts_with('-') && s != "-" && !negative_number(s) && !s.contains(' ')
}

/// Python's `int(text)`: surrounding whitespace, a sign and digit-separating underscores.
fn py_int(text: &str) -> Option<i64> {
    let t = text.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(d) => (-1, d),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let clean: String = digits.chars().filter(|c| *c != '_').collect();
    if !clean.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // Python's integers have no limit; past i64 the slice is the whole list either way.
    Some(
        clean
            .parse::<i64>()
            .map_or(if sign < 0 { i64::MIN } else { i64::MAX }, |n| sign * n),
    )
}

/// Parses `<verb> [flags]`.
pub fn parse(argv: &[String]) -> Result<Verb, ParseError> {
    let top = format!("usage: kordlet hub [-h] {{{}}} ...", VERBS.join(","));
    let Some(verb) = argv.first() else {
        return Err(ParseError {
            usage: top,
            message: "the following arguments are required: command".into(),
            help: false,
        });
    };
    if verb == "-h" || verb == "--help" {
        return Err(ParseError {
            usage: top,
            message: String::new(),
            help: true,
        });
    }
    if !VERBS.contains(&verb.as_str()) {
        let choices: Vec<String> = VERBS.iter().map(|v| format!("'{v}'")).collect();
        return Err(ParseError {
            usage: top,
            message: format!(
                "argument command: invalid choice: '{verb}' (choose from {})",
                choices.join(", ")
            ),
            help: false,
        });
    }
    let opts = options(verb);
    let usage = usage(verb, &opts);
    let fail = |message: String| ParseError {
        usage: usage.clone(),
        message,
        help: false,
    };
    let mut values: std::collections::BTreeMap<&str, Vec<String>> = std::collections::BTreeMap::new();
    let mut extra: Vec<String> = Vec::new();
    let mut i = 1;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;
        // `--h` and `--he` are prefixes of `--help` alone, as argparse reads them.
        let help = arg == "-h"
            || (arg.len() >= 3
                && "--help".starts_with(arg.as_str())
                && !opts.iter().any(|o| o.name.starts_with(arg.as_str())));
        if help {
            return Err(ParseError {
                usage,
                message: String::new(),
                help: true,
            });
        }
        if arg == "--" {
            extra.extend(argv[i..].iter().cloned());
            break;
        }
        if !flag_like(arg) {
            extra.push(arg.clone());
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let exact = opts.iter().find(|o| o.name == name);
        let matched: Vec<&Opt> = match exact {
            Some(o) => vec![o],
            None if name.starts_with("--") && name.len() > 2 => {
                opts.iter().filter(|o| o.name.starts_with(name)).collect()
            }
            None => vec![],
        };
        let o = match matched.as_slice() {
            [o] => *o,
            [] => {
                extra.push(arg.clone());
                continue;
            }
            many => {
                let names: Vec<&str> = many.iter().map(|o| o.name).collect();
                return Err(fail(format!(
                    "ambiguous option: {name} could match {}",
                    names.join(", ")
                )));
            }
        };
        if o.kind == Kind::Flag {
            if inline.is_some() {
                return Err(fail(format!(
                    "argument {}: ignored explicit argument '{}'",
                    o.name,
                    inline.unwrap_or_default()
                )));
            }
            values.entry(o.name).or_default().push(String::new());
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None => match argv.get(i) {
                Some(v) if !flag_like(v) => {
                    i += 1;
                    v.clone()
                }
                _ => return Err(fail(format!("argument {}: expected one argument", o.name))),
            },
        };
        match o.kind {
            Kind::Int if py_int(&value).is_none() => {
                return Err(fail(format!("argument {}: invalid int value: '{value}'", o.name)));
            }
            Kind::Choice(c) if !c.contains(&value.as_str()) => {
                let choices: Vec<String> = c.iter().map(|v| format!("'{v}'")).collect();
                return Err(fail(format!(
                    "argument {}: invalid choice: '{value}' (choose from {})",
                    o.name,
                    choices.join(", ")
                )));
            }
            _ => {}
        }
        values.entry(o.name).or_default().push(value);
    }
    let missing: Vec<&str> = opts
        .iter()
        .filter(|o| o.required && !values.contains_key(o.name))
        .map(|o| o.name)
        .collect();
    if !missing.is_empty() {
        return Err(fail(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        )));
    }
    if !extra.is_empty() {
        return Err(ParseError {
            usage: top,
            message: format!("unrecognized arguments: {}", extra.join(" ")),
            help: false,
        });
    }
    let last = |k: &str| values.get(k).and_then(|v| v.last().cloned());
    let req = |k: &str| last(k).unwrap_or_default();
    let all = |k: &str| values.get(k).cloned().unwrap_or_default();
    Ok(match verb.as_str() {
        "protocol" => Verb::Protocol,
        "register" => Verb::Register {
            agent: last("--agent"),
            tool: last("--tool").unwrap_or_else(|| "unknown".into()),
            project: last("--project").unwrap_or_default(),
            thread: last("--thread").unwrap_or_default(),
            capability: all("--capability"),
        },
        "agents" => Verb::Agents,
        "heartbeat" => Verb::Heartbeat {
            agent: req("--agent"),
            status: last("--status").unwrap_or_else(|| "active".into()),
        },
        "send" => Verb::Send {
            agent: req("--agent"),
            to: req("--to"),
            topic: last("--topic").unwrap_or_else(|| "general".into()),
            task: last("--task"),
            text: req("--text"),
        },
        "inbox" => Verb::Inbox {
            agent: req("--agent"),
            all: values.contains_key("--all"),
            limit: last("--limit").and_then(|l| py_int(&l)).unwrap_or(50),
        },
        "ack" => Verb::Ack {
            agent: req("--agent"),
            message: req("--message"),
        },
        "tasks" => Verb::Tasks {
            status: last("--status"),
        },
        "task-show" => Verb::TaskShow { task: req("--task") },
        "task-create" => Verb::TaskCreate {
            agent: req("--agent"),
            title: req("--title"),
            description: last("--description").unwrap_or_default(),
            project: req("--project"),
            assign: last("--assign"),
            capability: all("--capability"),
            authorization: req("--authorization"),
        },
        "claim" => Verb::Claim {
            agent: req("--agent"),
            task: req("--task"),
        },
        "task-update" | "complete" | "release" => Verb::Change {
            change: match verb.as_str() {
                "task-update" => Change::Update,
                "complete" => Change::Complete,
                _ => Change::Release,
            },
            agent: req("--agent"),
            task: req("--task"),
            text: req("--text"),
            status: last("--status").unwrap_or_else(|| "active".into()),
        },
        _ => Verb::Resource {
            acquire: verb == "resource-acquire",
            agent: req("--agent"),
            resource: req("--resource"),
            task: last("--task"),
        },
    })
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
    use super::*;

    fn p(args: &[&str]) -> Result<Verb, ParseError> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn flags_parse_as_argparse_reads_them() {
        assert_eq!(
            p(&["register"]).unwrap(),
            Verb::Register {
                agent: None,
                tool: "unknown".into(),
                project: String::new(),
                thread: String::new(),
                capability: vec![],
            }
        );
        assert_eq!(
            p(&["send", "--ag=a1", "--to", "all", "--t", "hi"]).unwrap_err().message,
            "ambiguous option: --t could match --to, --topic, --task, --text",
            "an exact flag wins over a longer one, a shared prefix is ambiguous"
        );
        let Verb::Send { text, .. } =
            p(&["send", "--agent", "a", "--to", "all", "--te", "one", "--text", "two"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(text, "two", "a unique prefix, and the last value wins");
        assert_eq!(
            p(&["send", "--ag=a1", "--to", "all", "--text", "-5"]).unwrap(),
            Verb::Send {
                agent: "a1".into(),
                to: "all".into(),
                topic: "general".into(),
                task: None,
                text: "-5".into(),
            },
            "a negative number is a value"
        );
        assert_eq!(
            p(&["send", "--agent", "a1", "--to", "all", "--text", "-x"])
                .unwrap_err()
                .message,
            "argument --text: expected one argument"
        );
        assert!(
            p(&["send", "--agent", "a1", "--to", "all", "--text", "-x y"]).is_ok(),
            "a space makes it a value"
        );
        assert_eq!(
            p(&["task-update", "--agent", "a", "--t", "x"]).unwrap_err().message,
            "ambiguous option: --t could match --task, --text"
        );
        assert_eq!(
            p(&["heartbeat", "--agent", "a", "--status", "busy"])
                .unwrap_err()
                .message,
            "argument --status: invalid choice: 'busy' (choose from 'active', 'idle', 'offline')"
        );
        assert_eq!(
            p(&["inbox", "--agent", "a", "--limit", " +1_0 "]).unwrap(),
            Verb::Inbox {
                agent: "a".into(),
                all: false,
                limit: 10,
            }
        );
        assert_eq!(
            p(&["claim", "--task", "t"]).unwrap_err().message,
            "the following arguments are required: --agent"
        );
        assert_eq!(p(&["agents", "x"]).unwrap_err().message, "unrecognized arguments: x");
        assert!(p(&["nope"]).is_err());
        assert!(p(&["tasks", "-h"]).unwrap_err().help);
        let Verb::TaskCreate { capability, .. } = p(&[
            "task-create",
            "--agent",
            "a",
            "--title",
            "t",
            "--project",
            "p",
            "--authorization",
            "ok",
            "--capability",
            "x",
            "--capability",
            "y",
        ])
        .unwrap() else {
            panic!()
        };
        assert_eq!(capability, ["x", "y"]);
    }
}
