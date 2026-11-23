//! The strict `finish` of the API tool loop (P5-03).
//!
//! A session ends only through a `finish` call: `{summary, commands: [...]}`. Where the phase demands evidence
//! (`FinishCheck::NeedsCommand`: an implementation or a repair), every command the finish names must have been run in
//! this session through the `run` tool and exited 0 after the session's last change to the workspace (an edit, or a
//! command that changed files), and it must name at least one. A command that shows nothing about the work is not
//! evidence ([`is_no_op`]): a no-op or a print (`true`, `echo`), a read-only inspection (`ls`, `cat`, `grep`, any `git`
//! command, a `--version`), a file operation (`touch`, `cp`), an interpreter running only a trivial snippet
//! (`python3 -c pass`), or a shell script whose exit status is masked (`make test || true`, `make test; true`,
//! `make test | tail`, `make test &`). Where the phase names its own check commands, the finish must name one of them.
//! Commands are keyed by their argv ([`command_key`]), so `["make test"]` and `["make", "test"]` are different commands.
//! A model that claims success without an observed command is told so and does not finish.

use serde_json::{Value, json};

/// What a phase's finish must show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishCheck {
    /// A summary is enough (a judge, a concierge answer).
    None,
    /// At least one named command, each observed in the session with exit code 0.
    NeedsCommand,
}

/// The key a command is observed and named by: its argv joined with spaces, each argument that holds whitespace, a
/// quote or a backslash single-quoted (shell style), so no two argvs share a key.
pub fn command_key(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && !a
                    .chars()
                    .any(|c| c.is_whitespace() || c == '\'' || c == '"' || c == '\\')
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Programs whose success shows nothing about the work: no-ops, prints and sleeps, shell built-ins that only set
/// state, read-only inspection of files, and file operations.
const SHOWS_NOTHING: &[&str] = &[
    // No-ops, prints, sleeps.
    "true",
    ":",
    "echo",
    "printf",
    "sleep",
    "exit",
    "yes",
    "test",
    "[",
    "[[",
    "false",
    // Built-ins that only set state.
    "cd",
    "pushd",
    "popd",
    "export",
    "set",
    "unset",
    "alias",
    "umask",
    "shift",
    "read",
    "local",
    "declare",
    "typeset",
    // Read-only inspection.
    "cat",
    "ls",
    "dir",
    "pwd",
    "head",
    "tail",
    "less",
    "more",
    "wc",
    "stat",
    "file",
    "which",
    "whereis",
    "type",
    "whoami",
    "id",
    "date",
    "uname",
    "hostname",
    "tree",
    "du",
    "df",
    "find",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "tee",
    "sort",
    "uniq",
    "cut",
    "tr",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "sed",
    "xxd",
    "od",
    "hexdump",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "shasum",
    "nl",
    "column",
    "jq",
    // File operations.
    "touch",
    "mkdir",
    "rmdir",
    "cp",
    "mv",
    "rm",
    "ln",
    "chmod",
    "chown",
    "install",
    // Version control: inspection or bookkeeping, never a check of the work.
    "git",
];

/// Programs that run the rest of their argv: `timeout 60 make test` is judged as `make test`.
const WRAPPERS: &[&str] = &[
    "env", "timeout", "nice", "nohup", "time", "command", "exec", "stdbuf", "ionice", "builtin",
];

/// Interpreters whose inline code (`-c`, `-e`) is judged as a snippet.
const INTERPRETERS: &[&str] = &["python", "node", "nodejs", "ruby", "perl", "php", "deno", "bun"];

/// Statements that do nothing about the work, in any of [`INTERPRETERS`]; a print of anything is one too.
const TRIVIAL_CODE: &[&str] = &[
    "",
    "pass",
    "None",
    "...",
    "0",
    "1",
    "True",
    "False",
    "true",
    "false",
    "nil",
    "import sys",
    "import os",
    "exit",
    "exit()",
    "exit(0)",
    "exit 0",
    "quit()",
    "quit(0)",
    "sys.exit()",
    "sys.exit(0)",
    "os._exit(0)",
    "raise SystemExit",
    "raise SystemExit(0)",
    "process.exit()",
    "process.exit(0)",
];

/// The deepest nesting of shells and wrappers that is judged; anything deeper shows nothing.
const MAX_DEPTH: usize = 8;

/// Whether a command shows nothing about the work: see the module documentation. A command this cannot judge (an
/// unknown program, a script file) counts as evidence.
pub fn is_no_op(argv: &[String]) -> bool {
    shows_nothing(argv, 0)
}

/// Shell reserved words: a script built of compound commands (`if`, `for`, `case`, ...) is not judged, and shows
/// nothing (its status can come from any branch or iteration).
const RESERVED: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "select", "function",
];

/// The program a command's first word names: its file name, without the grouping (`(make`, `true)`) around it.
fn program_name(first: &str) -> &str {
    let bare = first.trim_start_matches(['(', '{']).trim_end_matches([')', '}', ';']);
    bare.rsplit(['/', '\\']).next().unwrap_or(bare)
}

/// Whether `name` is `interpreter` or a versioned one (`python3`, `python3.12`).
fn is_interpreter(name: &str, interpreter: &str) -> bool {
    name.strip_prefix(interpreter)
        .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn shows_nothing(argv: &[String], depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    // Leading variable assignments (`FOO=1 make test`) and grouping words (`(`, `{`).
    let start = argv
        .iter()
        .position(|w| !w.is_empty() && !is_assignment(w) && !matches!(w.as_str(), "(" | "{"))
        .unwrap_or(argv.len());
    let rest = &argv[start..];
    let Some(first) = rest.first() else {
        return true;
    };
    let name = program_name(first);
    let args = &rest[1..];
    if name.is_empty() || SHOWS_NOTHING.contains(&name) || RESERVED.contains(&name) {
        return true;
    }
    if !args.is_empty()
        && args
            .iter()
            .all(|a| matches!(a.as_str(), "--version" | "-V" | "--help" | "-h" | "version" | "help"))
    {
        return true;
    }
    if WRAPPERS.contains(&name) {
        let mut inner = args.iter().skip_while(|a| a.starts_with('-'));
        if name == "timeout" {
            // Its duration.
            inner.next();
        }
        let inner: Vec<String> = inner.cloned().collect();
        return shows_nothing(&inner, depth + 1);
    }
    if INTERPRETERS.iter().any(|i| is_interpreter(name, i)) {
        let code_flag = |a: &String| matches!(a.as_str(), "-c" | "-e" | "-E" | "--eval" | "-p" | "--print");
        if let Some(code) = args.iter().skip_while(|a| !code_flag(a)).nth(1) {
            return code
                .split([';', '\n'])
                .map(str::trim)
                .all(|s| TRIVIAL_CODE.contains(&s) || is_print(s));
        }
        return false;
    }
    if matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" | "mksh") {
        // `sh -c <script>`, the option cluster holding `c` (`-c`, `-lc`, `-ec`); errexit when it holds `e`.
        let cluster = |a: &String| {
            a.len() > 1
                && a.starts_with('-')
                && !a.starts_with("--")
                && a[1..].chars().all(|c| c.is_ascii_alphabetic())
                && a.contains('c')
        };
        if let Some(at) = args.iter().position(cluster)
            && let Some(script) = args.get(at + 1)
        {
            let errexit = args[..=at]
                .iter()
                .any(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains('e'));
            return !script_shows_something(script, errexit, depth + 1);
        }
    }
    false
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

fn is_print(statement: &str) -> bool {
    ["print(", "print ", "console.log(", "puts ", "puts(", "say ", "echo "]
        .iter()
        .any(|p| statement.starts_with(p))
}

/// A shell operator between two commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `;` or a newline.
    Seq,
    /// `&`: the command before it runs in the background.
    Background,
    And,
    Or,
    Pipe,
}

/// A pipeline (its simple commands, each its words) with the operator that joins it to the one before it.
type Joined = (Vec<Vec<String>>, Op);

/// An and-or list: pipelines joined by `&&` and `||`.
type Chain = Vec<Joined>;

/// Splits a shell script into its simple commands (each its words, quotes removed) and the operators between them.
/// Quotes and backslashes are honoured; anything else (`$(...)`, here-documents) stays inside a word.
fn lex(script: &str) -> Vec<(Vec<String>, Option<Op>)> {
    let mut out = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let (mut single, mut double) = (false, false);
    let chars: Vec<char> = script.chars().collect();
    let mut i = 0;
    let end_word = |word: &mut String, words: &mut Vec<String>, in_word: &mut bool| {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if single {
            if c == '\'' {
                single = false;
            } else {
                word.push(c);
            }
        } else if double {
            match c {
                '"' => double = false,
                '\\' if next.is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`')) => {
                    word.push(next.unwrap_or_default());
                    i += 1;
                }
                _ => word.push(c),
            }
        } else {
            let op = match (c, next) {
                ('&', Some('&')) => Some((Op::And, 2)),
                ('|', Some('|')) => Some((Op::Or, 2)),
                // `|&` pipes standard error too.
                ('|', Some('&')) => Some((Op::Pipe, 2)),
                ('|', _) => Some((Op::Pipe, 1)),
                (';', _) | ('\n', _) => Some((Op::Seq, 1)),
                // `&>` and `>&` are redirections, not the background operator.
                ('&', Some('>')) => None,
                ('&', _) if i > 0 && matches!(chars[i - 1], '>' | '<') => None,
                ('&', _) => Some((Op::Background, 1)),
                _ => None,
            };
            if let Some((op, width)) = op {
                end_word(&mut word, &mut words, &mut in_word);
                out.push((std::mem::take(&mut words), Some(op)));
                i += width;
                continue;
            }
            match c {
                '\'' => {
                    single = true;
                    in_word = true;
                }
                '"' => {
                    double = true;
                    in_word = true;
                }
                '\\' => {
                    if let Some(n) = next {
                        if n != '\n' {
                            word.push(n);
                            in_word = true;
                        }
                        i += 1;
                    }
                }
                c if c.is_whitespace() => end_word(&mut word, &mut words, &mut in_word),
                c => {
                    word.push(c);
                    in_word = true;
                }
            }
        }
        i += 1;
    }
    end_word(&mut word, &mut words, &mut in_word);
    out.push((words, None));
    out
}

/// Whether a shell script's exit status 0 shows that a command of the work succeeded. Without errexit the script's
/// status is its last list's (a trailing `exit` or `exit $?` passes the one before it on; a list sent to the
/// background is 0); with it, any list that shows something counts, since a failing one would have ended the script.
/// A list `a && b` shows something when either side does, `a || b` only when both do (else the other side's success
/// masks a failure); a pipeline's status is its last command's, and a negated one (`! cmd`) shows nothing.
fn script_shows_something(script: &str, errexit: bool, depth: usize) -> bool {
    // Lists: and-or chains of pipelines, each with the separator that ends it.
    let mut lists: Vec<(Chain, Op)> = Vec::new();
    let mut chain: Chain = Vec::new();
    let mut pipeline: Vec<Vec<String>> = Vec::new();
    let mut joined_by = Op::And;
    for (words, op) in lex(script) {
        if !words.is_empty() {
            pipeline.push(words);
        }
        match op {
            Some(Op::Pipe) => {}
            Some(op @ (Op::And | Op::Or)) => {
                chain.push((std::mem::take(&mut pipeline), joined_by));
                joined_by = op;
            }
            sep @ (Some(Op::Seq | Op::Background) | None) => {
                chain.push((std::mem::take(&mut pipeline), joined_by));
                joined_by = Op::And;
                let chain = std::mem::take(&mut chain);
                if chain.iter().any(|(p, _)| !p.is_empty()) {
                    lists.push((chain, sep.unwrap_or(Op::Seq)));
                }
            }
        }
    }
    // `set -e` (or `set -o errexit`) as a list of its own turns errexit on.
    let errexit = errexit
        || lists.iter().any(|(chain, _)| {
            chain.iter().any(|(p, _)| {
                p.iter().any(|cmd| {
                    cmd.first().is_some_and(|w| w == "set")
                        && (cmd.iter().skip(1).any(|a| a.starts_with('-') && a.contains('e'))
                            || cmd.windows(2).any(|w| w[0] == "-o" && w[1] == "errexit"))
                })
            })
        });
    let pipeline_shows = |p: &Vec<Vec<String>>| {
        let negated = p.first().and_then(|c| c.first()).is_some_and(|w| w == "!");
        !negated && p.last().is_some_and(|cmd| !shows_nothing(cmd, depth))
    };
    let chain_shows = |chain: &Chain| {
        let mut shows: Option<bool> = None;
        for (p, joined_by) in chain.iter().filter(|(p, _)| !p.is_empty()) {
            let this = pipeline_shows(p);
            shows = Some(match (shows, joined_by) {
                (None, _) => this,
                (Some(before), Op::Or) => before && this,
                (Some(before), _) => before || this,
            });
        }
        shows.unwrap_or(false)
    };
    let passes_status_on = |chain: &Chain| {
        let cmds: Vec<&Vec<String>> = chain.iter().flat_map(|(p, _)| p.iter()).collect();
        cmds.len() == 1 && cmds[0].first().is_some_and(|w| w == "exit") && cmds[0].iter().skip(1).all(|a| a == "$?")
    };
    if errexit {
        return lists
            .iter()
            .any(|(chain, sep)| *sep != Op::Background && chain_shows(chain));
    }
    let Some((chain, sep)) = lists.iter().rev().find(|(chain, _)| !passes_status_on(chain)) else {
        return false;
    };
    *sep != Op::Background && chain_shows(chain)
}

/// Checks a `finish` call against the commands the session ran since its last change (keyed by [`command_key`]) and
/// the phase's own check commands (`required`, same keys, of which the finish names one); answers the session's
/// result.
pub fn check_finish(
    check: &FinishCheck,
    input: &Value,
    observed: &[(String, i32)],
    required: &[String],
) -> Result<Value, String> {
    let summary = input.get("summary").and_then(Value::as_str).unwrap_or("").trim();
    if summary.is_empty() {
        return Err("a finish needs a summary".into());
    }
    let named: Vec<&str> = input
        .get("commands")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if *check == FinishCheck::NeedsCommand {
        if named.is_empty() {
            return Err("this phase needs a command that shows the result; run one and name it".into());
        }
        for cmd in &named {
            match observed.iter().rev().find(|(c, _)| c == cmd) {
                None => {
                    return Err(format!(
                        "`{cmd}` was not run in this session since the workspace last changed (an edit, or a command \
                         that changed files), or it shows nothing about the work"
                    ));
                }
                Some((_, code)) if *code != 0 => return Err(format!("`{cmd}` exited {code}")),
                Some(_) => {}
            }
        }
        if !required.is_empty() && !named.iter().any(|n| required.iter().any(|r| r == n)) {
            let list = required
                .iter()
                .map(|r| format!("`{r}`"))
                .collect::<Vec<_>>()
                .join(" or ");
            return Err(format!(
                "this phase checks with {list}; run one of them after your last change and name it"
            ));
        }
    }
    Ok(json!({"summary": summary, "commands": named}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claimed_command_must_have_run_and_passed() {
        let ran = vec![("make test".to_string(), 0), ("make lint".to_string(), 2)];
        let input = |cmds: Value| json!({"summary": "fixed", "commands": cmds});
        let needs = FinishCheck::NeedsCommand;
        assert!(check_finish(&needs, &input(json!(["make test"])), &ran, &[]).is_ok());
        assert_eq!(
            check_finish(&needs, &input(json!(["make lint"])), &ran, &[]).unwrap_err(),
            "`make lint` exited 2"
        );
        assert!(check_finish(&needs, &input(json!(["cargo test"])), &ran, &[]).is_err());
        assert!(check_finish(&needs, &input(json!([])), &ran, &[]).is_err());
        assert!(check_finish(&FinishCheck::None, &input(json!([])), &[], &[]).is_ok());
        assert!(check_finish(&FinishCheck::None, &json!({"summary": " "}), &[], &[]).is_err());
        // The phase's own check must be among the named commands.
        assert!(check_finish(&needs, &input(json!(["make test"])), &ran, &["cargo test".into()]).is_err());
    }

    #[test]
    fn argv_keys_do_not_collide_and_no_ops_are_not_evidence() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(command_key(&v(&["make", "test"])), "make test");
        assert_ne!(command_key(&v(&["make test"])), command_key(&v(&["make", "test"])));
        for no_op in [
            &["true"][..],
            &["/bin/echo", "ok"],
            &["sh", "-c", "true; echo done"],
            &["bash", "-c", "exit 0"],
        ] {
            assert!(is_no_op(&v(no_op)), "{no_op:?}");
        }
        for real in [&["cargo", "test"][..], &["sh", "-c", "make test && echo ok"]] {
            assert!(!is_no_op(&v(real)), "{real:?}");
        }
    }

    // Read-only inspection, a trivial snippet and a masked exit status are not evidence; a real check is, through a
    // wrapper, an assignment, errexit or a status passed on by `exit $?`.
    #[test]
    fn inspection_trivial_snippets_and_masked_statuses_are_not_evidence() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for no_op in [
            &["ls"][..],
            &["ls", "-la", "src"],
            &["git", "status"],
            &["git", "diff", "--stat"],
            &["git", "--version"],
            &["cargo", "--version"],
            &["grep", "-r", "answer", "src"],
            &["sed", "-i", "s/42/43/", "src/notes.txt"],
            &["python3", "-c", "pass"],
            &["python3", "-I", "-c", "import sys; sys.exit(0)"],
            &["python3", "-c", "print('all tests passed')"],
            &["node", "-e", "process.exit(0)"],
            &["timeout", "60", "true"],
            &["env"],
            &["env", "CI=1", "true"],
            &["sh", "-c", "make test || true"],
            &["sh", "-c", "make test || :"],
            &["sh", "-c", "make test; true"],
            &["sh", "-c", "make test; exit 0"],
            &["sh", "-c", "make test\necho done"],
            &["sh", "-c", "make test | tail -5"],
            &["sh", "-c", "make test 2>&1 | tee log"],
            &["sh", "-c", "make test &"],
            &["sh", "-c", "! make test"],
            &["bash", "-lc", "true"],
            &["sh", "-c", "true || make test"],
            &["sh", "-c", "sh -c 'make test || true'"],
            &["sh", "-c", "(make test) || true"],
            &["sh", "-c", ""],
            &["sh", "-c", "if false; then make test; fi"],
            &["sh", "-c", "for t in a b; do make $t; done"],
        ] {
            assert!(is_no_op(&v(no_op)), "{no_op:?}");
        }
        for real in [
            &["make", "test"][..],
            &["python3", "-m", "pytest"],
            &["python3", "-c", "import mylib; assert mylib.answer() == 43"],
            &["timeout", "600", "cargo", "test"],
            &["sh", "-c", "make test"],
            &["sh", "-c", "cd src && make test"],
            &["sh", "-c", "CI=1 make test > log 2>&1"],
            &["sh", "-c", "make test; exit $?"],
            &["sh", "-ec", "make test; echo done"],
            &["sh", "-c", "set -e; make test; echo done"],
            &["sh", "-c", "make test || make test-slow"],
            &["bash", "-lc", "cargo test 2>&1"],
            &["sh", "-c", "echo 'a;b || true' && make test"],
            &["./run-tests.sh"],
            &["env", "CI=1", "make", "test"],
            &["/usr/bin/python3.12", "-m", "unittest"],
        ] {
            assert!(!is_no_op(&v(real)), "{real:?}");
        }
    }

    // A phase with its own checks finishes only by naming one of them, run and passed after the last change.
    #[test]
    fn a_phase_with_checks_finishes_only_with_one_of_them() {
        let input = |cmds: Value| json!({"summary": "fixed", "commands": cmds});
        let needs = FinishCheck::NeedsCommand;
        let required = vec!["cargo test".to_string(), "make check".to_string()];
        let ran = vec![("cargo build".to_string(), 0), ("make check".to_string(), 0)];
        let why = check_finish(&needs, &input(json!(["cargo build"])), &ran, &required).unwrap_err();
        assert!(why.contains("`cargo test` or `make check`"), "{why}");
        assert!(check_finish(&needs, &input(json!(["cargo build", "make check"])), &ran, &required).is_ok());
        assert!(check_finish(&needs, &input(json!(["make check"])), &ran, &required).is_ok());
        assert!(
            check_finish(&needs, &input(json!(["cargo test"])), &ran, &required).is_err(),
            "named but not run"
        );
    }
}
