//! `cargo xtask card --plan <file> --package <id>`: prints the card text of one work package with every private
//! name replaced by a neutral one.
//!
//! ```text
//! cargo xtask card --plan <private plan file> --package <id> [--denylist <path>] [--json] [--no-denylist]
//! ```
//!
//! The plan is a Markdown file whose work packages are `### <id> <name>` sections. The card is the package's section:
//! its heading is the title and the lines up to the next heading are the body. Before anything is printed the text is
//! made neutral:
//!
//! 1. Every path outside the repository (a home directory, a mounted volume, a drive letter, a share, `~/` and `../`)
//!    becomes `<private path>`; a path inside the repository becomes relative to its root.
//! 2. Every denylist entry that has a replacement (`name => replacement`) is replaced, ignoring case.
//! 3. The result is scanned with the rules of `cargo xtask public-ready` and with the denylist. If anything still
//!    matches, nothing is printed: the places are listed on standard error as `card:<title|body>:<line>: <rule>`, never
//!    the text that matched, and the exit code is 1.
//!
//! Without `--json` the first line of the output is the title, then an empty line, then the body. With `--json` the
//! output is one object `{"title": ..., "body": ...}`. Names that have no general pattern (machines, owners, projects,
//! devices) come from the denylist, so a missing denylist is an error (exit code 2) unless `--no-denylist` says that
//! the patterns alone are enough.

use std::path::Path;
use std::process::ExitCode;

use crate::public_ready::{DENYLIST_VAR, Denylist, Policy, Scanner, git_root};

const USAGE: &str = "usage: card --plan <file> --package <id> [--denylist <path>] [--json] [--no-denylist]";

/// What a path outside the repository is replaced with.
const PRIVATE_PATH: &str = "<private path>";

/// Prints the card text of a work package, or refuses.
pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("card: {error}");
            ExitCode::from(2)
        }
    }
}

#[derive(Default)]
struct Options {
    plan: Option<String>,
    package: Option<String>,
    denylist: Option<String>,
    json: bool,
    no_denylist: bool,
}

fn parse_args(args: &[String]) -> Result<Option<Options>, String> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--plan" => options.plan = Some(iter.next().ok_or("--plan needs a file")?.clone()),
            "--package" => options.package = Some(iter.next().ok_or("--package needs an id")?.clone()),
            "--denylist" => options.denylist = Some(iter.next().ok_or("--denylist needs a path")?.clone()),
            "--json" => options.json = true,
            "--no-denylist" => options.no_denylist = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(None);
            }
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    Ok(Some(options))
}

fn run_inner(args: &[String]) -> Result<ExitCode, String> {
    let Some(options) = parse_args(args)? else {
        return Ok(ExitCode::SUCCESS);
    };
    let plan_path = options.plan.ok_or_else(|| format!("--plan is required\n{USAGE}"))?;
    let package = options
        .package
        .ok_or_else(|| format!("--package is required\n{USAGE}"))?;
    let root = git_root()?;
    let policy = Policy::load(&root)?;
    let denylist = Denylist::configured(options.denylist.as_deref(), &root)?;
    if denylist.is_none() && !options.no_denylist {
        return Err(format!(
            "no denylist configured (set {DENYLIST_VAR} or pass --denylist); pass --no-denylist to check the patterns only"
        ));
    }
    let plan = std::fs::read_to_string(&plan_path).map_err(|e| format!("cannot read the plan: {e}"))?;
    let (title, body) =
        extract_section(&plan, &package).ok_or_else(|| format!("the plan has no section for package `{package}`"))?;
    let title = neutralise(&title, &root, denylist.as_ref());
    let body = neutralise(&body, &root, denylist.as_ref());
    let scanner = Scanner::new(&policy, denylist.as_ref());
    let mut refused = Vec::new();
    for (part, text) in [("title", &title), ("body", &body)] {
        for (line, rule) in scanner.scan_text(part, text) {
            refused.push(format!("card:{part}:{line}: {}", rule.name()));
        }
    }
    if !refused.is_empty() {
        for place in &refused {
            eprintln!("{place}");
        }
        eprintln!(
            "card: refusing to print the text of `{package}`: {} places still match; the text that matched is not printed",
            refused.len()
        );
        return Ok(ExitCode::FAILURE);
    }
    if options.json {
        let value = serde_json::json!({ "title": title, "body": body });
        println!("{value}");
    } else {
        println!("{title}\n\n{body}");
    }
    Ok(ExitCode::SUCCESS)
}

/// The title and the body of the work package `id`: the heading `### <id> <name>` and the lines below it up to the next
/// heading or rule. Headings inside a fenced code block do not end the section.
pub(crate) fn extract_section(plan: &str, id: &str) -> Option<(String, String)> {
    let mut title: Option<String> = None;
    let mut body: Vec<&str> = Vec::new();
    let mut fenced = false;
    for line in plan.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        if title.is_none() {
            if !fenced
                && let Some(heading) = line.strip_prefix("### ")
                && heading
                    .split_whitespace()
                    .next()
                    .is_some_and(|first| first.eq_ignore_ascii_case(id))
            {
                title = Some(heading.trim().to_string());
            }
            continue;
        }
        if !fenced && (line.starts_with("## ") || line.starts_with("### ") || line.trim() == "---") {
            break;
        }
        body.push(line);
    }
    let title = title?;
    while body.first().is_some_and(|l| l.trim().is_empty()) {
        body.remove(0);
    }
    while body.last().is_some_and(|l| l.trim().is_empty()) {
        body.pop();
    }
    Some((title, body.join("\n")))
}

/// The text with private paths and the denylist's names replaced.
pub(crate) fn neutralise(text: &str, root: &Path, denylist: Option<&Denylist>) -> String {
    let paths = rewrite_paths(text, root);
    match denylist {
        Some(list) => list.rewrite(&paths),
        None => paths,
    }
}

/// Roots of absolute paths that belong to one machine.
const PRIVATE_ROOTS: &[&str] = &[
    "/Users/",
    "/home/",
    "/Volumes/",
    "/private/",
    "/mnt/",
    "/media/",
    "/root/",
    "/srv/",
    "/net/",
    "/nix/",
];

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c >= 0x80 || c == b'_'
}

/// Whether a path outside the repository starts at `i`.
fn path_starts_at(b: &[u8], i: usize) -> bool {
    let prev = if i == 0 { None } else { Some(b[i - 1]) };
    let rest = &b[i..];
    match b[i] {
        b'/' => {
            !prev.is_some_and(|c| is_word(c) || matches!(c, b'.' | b'-'))
                && PRIVATE_ROOTS.iter().any(|root| rest.starts_with(root.as_bytes()))
        }
        b'~' => !prev.is_some_and(is_word) && rest.starts_with(b"~/"),
        b'.' => {
            !prev.is_some_and(|c| is_word(c) || matches!(c, b'.' | b'-' | b'/'))
                && (rest.starts_with(b"../") || rest.starts_with(b"..\\"))
                && rest
                    .get(3)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_'))
        }
        b'\\' => {
            !prev.is_some_and(|c| is_word(c) || c == b'\\')
                && rest.starts_with(b"\\\\")
                && rest.get(2).is_some_and(|c| c.is_ascii_alphanumeric())
        }
        c if c.is_ascii_alphabetic() => {
            !prev.is_some_and(is_word) && rest.get(1) == Some(&b':') && matches!(rest.get(2), Some(b'\\' | b'/'))
        }
        _ => false,
    }
}

/// Replaces every path outside the repository with `<private path>` and makes every path inside it relative.
pub(crate) fn rewrite_paths(text: &str, root: &Path) -> String {
    let root = root.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/');
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        if !path_starts_at(b, i) {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < b.len()
            && !(b[end].is_ascii_whitespace()
                || matches!(b[end], b'`' | b'"' | b'\'' | b'|' | b'(' | b')' | b'[' | b']'))
        {
            end += 1;
        }
        while end > i && matches!(b[end - 1], b'.' | b',' | b':' | b';' | b'!' | b'?') {
            end -= 1;
        }
        let token = &text[i..end];
        let normal = token.replace('\\', "/");
        let inside = normal
            .strip_prefix(root)
            .filter(|rest| !root.is_empty() && (rest.is_empty() || rest.starts_with('/')));
        out.push_str(&text[copied..i]);
        match inside {
            Some(rest) => {
                let rest = rest.trim_start_matches('/');
                out.push_str(if rest.is_empty() { "." } else { rest });
            }
            None => out.push_str(PRIVATE_PATH),
        }
        copied = end;
        i = end.max(i + 1);
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(parts: &[&str]) -> String {
        parts.concat()
    }

    const PLAN: &str = "# Plan\n\nintro\n\n## 4. Phase\n\nphase text\n\n### P0-01 First thing\n`sonnet` - S\n- **Goal.** one\n\n\
        ```\n## not a heading\n```\n- **Accept.** two\n\n### P0-04 Scanner\n\nbody line one\nbody line two\n\n---\n### P0-05 Next\nnext\n";

    #[test]
    fn card_sections_run_to_the_next_heading_and_skip_fences() {
        let (title, body) = extract_section(PLAN, "P0-01").expect("the section exists");
        assert_eq!(title, "P0-01 First thing");
        assert!(
            body.starts_with("`sonnet` - S")
                && body.contains("## not a heading")
                && body.ends_with("- **Accept.** two"),
            "{body}"
        );
        let (title, body) = extract_section(PLAN, "p0-04").expect("ids match ignoring case");
        assert_eq!(
            (title.as_str(), body.as_str()),
            ("P0-04 Scanner", "body line one\nbody line two")
        );
        assert!(extract_section(PLAN, "P0-02").is_none());
        assert!(extract_section(PLAN, "P0-0").is_none(), "an id matches whole");
    }

    #[test]
    fn card_private_paths_become_neutral_and_repository_paths_relative() {
        let repo = join(&["/", "Users", "/ci/repo"]);
        let root = Path::new(&repo);
        let home = join(&["/", "Users", "/alice/.config/tool/design/ARCH.md"]);
        let text = format!("read `{home}`, then {home}. See ../notes/plan.md and ~/x/y; edit {repo}/crates/a.rs: done");
        let out = rewrite_paths(&text, root);
        assert_eq!(
            out,
            "read `<private path>`, then <private path>. See <private path> and <private path>; edit crates/a.rs: done"
        );
        let windows = join(&["C:\\", "Users", "\\alice\\Doc.txt"]);
        let share = join(&["\\\\", "nas", "\\share\\x"]);
        assert_eq!(
            rewrite_paths(&format!("a {windows} b {share}"), root),
            "a <private path> b <private path>"
        );
    }

    #[test]
    fn card_text_that_only_looks_like_a_path_stays() {
        let repo = join(&["/", "Users", "/ci/repo"]);
        let root = Path::new(&repo);
        let text = join(&[
            "GET /api/v2/stops, crates/ho",
            "me/models/, src/Us",
            "ers/x, a/../b, https://example.com/home/x, 12:30 and a:b",
        ]);
        assert_eq!(rewrite_paths(&text, root), text);
        assert_eq!(rewrite_paths("`/` or `../` end", root), "`/` or `../` end");
        assert_eq!(rewrite_paths(&format!("see <name> in {repo}"), root), "see <name> in .");
    }

    #[test]
    fn card_placeholders_inside_a_path_do_not_leak_the_directory() {
        let path = join(&["/", "Users", "/alice/research/<name>.md"]);
        assert_eq!(
            rewrite_paths(&format!("digest in `{path}`."), Path::new("/work/repo")),
            "digest in `<private path>`."
        );
    }

    #[test]
    fn card_names_are_replaced_by_the_denylist_after_the_paths() {
        let list = Denylist::parse("alice => user\nplanet-nine => host-a\n");
        let home = join(&["/", "Users", "/alice/x.md"]);
        let out = neutralise(
            &format!("Alice runs on Planet-Nine, file {home}"),
            Path::new("/work/repo"),
            Some(&list),
        );
        assert_eq!(out, "user runs on host-a, file <private path>");
    }
}
