//! End-to-end tests of `cargo xtask public-ready` and `cargo xtask card`: they run the built binary against
//! repositories made in a temporary directory, so this repository itself holds no text the rules match. Every planted
//! value is assembled from pieces at run time.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

/// A directory that is removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("p0-04-{tag}-{}-{n}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create a temporary directory");
        Dir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().expect("a file has a parent")).expect("create directories");
        std::fs::write(path, text).expect("write a file");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A git repository in a temporary directory, with a git configuration that cannot depend on the machine.
struct Repo {
    dir: Dir,
    config: Dir,
}

impl Repo {
    fn new(tag: &str) -> Repo {
        let repo = Repo {
            dir: Dir::new(tag),
            config: Dir::new("gitconfig"),
        };
        repo.config.write("config", "");
        repo.git(&["init", "--quiet"]);
        repo
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.dir.path())
            .env("GIT_CONFIG_GLOBAL", self.config.path().join("config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env_remove("KORDLET_PUBLIC_DENYLIST")
            .env_remove("KORDLET_BASE_REF");
        command
    }

    fn git(&self, args: &[&str]) -> String {
        let output = self
            .command("git")
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, rel: &str, text: &str) {
        self.dir.write(rel, text);
    }

    /// Commits every change and returns the first twelve characters of the commit id.
    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"])[..12].to_string()
    }

    fn xtask(&self, args: &[&str]) -> Run {
        Run::of(
            self.command(env!("CARGO_BIN_EXE_xtask"))
                .args(args)
                .stdin(Stdio::null())
                .output()
                .expect("run xtask"),
        )
    }

    fn xtask_with_env(&self, args: &[&str], key: &str, value: &Path) -> Run {
        Run::of(
            self.command(env!("CARGO_BIN_EXE_xtask"))
                .args(args)
                .env(key, value)
                .stdin(Stdio::null())
                .output()
                .expect("run xtask"),
        )
    }

    fn xtask_stdin(&self, args: &[&str], input: &str) -> Run {
        use std::io::Write;
        let mut child = self
            .command(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start xtask");
        child
            .stdin
            .take()
            .expect("a pipe")
            .write_all(input.as_bytes())
            .expect("write standard input");
        Run::of(child.wait_with_output().expect("wait for xtask"))
    }
}

/// What a run of xtask printed and how it ended.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn of(output: Output) -> Run {
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// The `place: rule` lines of standard output.
    fn findings(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter(|l| l.contains(": ") && !l.starts_with("public-ready:"))
            .collect()
    }

    fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

fn join(parts: &[&str]) -> String {
    parts.concat()
}

/// A denylist outside the repository.
fn denylist(text: &str) -> (Dir, PathBuf) {
    let dir = Dir::new("denylist");
    dir.write("denylist.txt", text);
    let path = dir.path().join("denylist.txt");
    (dir, path)
}

#[test]
fn public_ready_each_rule_fires_on_the_tree_and_never_prints_the_match() {
    let repo = Repo::new("rules");
    let home = join(&["/", "Users", "/zed/project"]);
    let windows = join(&["C:\\", "Users", "\\zed\\project"]);
    let mac = join(&["3c:22:fb", ":1a:2b:3c"]);
    let ip = join(&["192", ".168.", "7.31"]);
    let email = join(&["zed", "@", "corp-mail", ".net"]);
    let host = join(&["intranet-wiki", ".corp.net"]);
    let key = join(&["-----BEGIN ", "RSA PRIVATE KEY", "-----"]);
    let body = "Qk9keUJvZHlCb2R5Qm9keUJvZHlCb2R5Qm9keUJvZHlCb2R5Qm9keUJvZHlCb2R5Qm9keUJvZHk=";
    let token = join(&["gh", "p_", &"a1".repeat(18)]);
    let uuid = join(&["9b2f7c1e", "-4d3a-4b8e-", "a1c5-0f6e7d8c9b0a"]);
    let creds = join(&["https://", "robot:hunter22", "@", &host, "/x"]);
    repo.write("a.txt", &format!("one\nhome {home}\ntwo {windows}\n"));
    repo.write("b.txt", &format!("link {mac} up\nhost {ip} up\n"));
    repo.write("c.txt", &format!("mail {email}\nsee https://{host}/page\n"));
    repo.write("d.pem.txt", &format!("{key}\n{body}\n{body}\n"));
    repo.write("e.txt", &format!("token {token}\nid {uuid}\nclone {creds}\n"));
    repo.write("secrets/x.txt", "nothing\n");
    let run = repo.xtask(&["public-ready"]);
    assert_eq!(run.code, 1, "{}", run.all());
    let expected = [
        "a.txt:2: home-path",
        "a.txt:3: home-path",
        "b.txt:1: mac-address",
        "b.txt:2: ipv4",
        "c.txt:1: email",
        "c.txt:2: domain",
        "d.pem.txt:1: private-key",
        "e.txt:1: provider-key",
        "e.txt:2: uuid",
        "e.txt:3: url-credentials",
        "e.txt:3: domain",
        "secrets/x.txt:0: private-artifact",
    ];
    let findings = run.findings();
    for line in expected {
        assert!(findings.contains(&line), "missing `{line}` in {findings:?}");
    }
    assert_eq!(findings.len(), expected.len(), "{findings:?}");
    for planted in [
        &home,
        &windows,
        &mac,
        &ip,
        &email,
        &host,
        &token,
        &uuid,
        &creds,
        &"hunter22".to_string(),
    ] {
        assert!(
            !run.all().contains(planted.as_str()),
            "the output repeats a planted value"
        );
    }
}

#[test]
fn public_ready_a_clean_tree_exits_zero() {
    let repo = Repo::new("clean");
    repo.write(
        "a.txt",
        "nothing private here\nlisten on 127.0.0.1 or user@example.com or /home/user/x\n",
    );
    repo.write("src/lib.rs", "pub fn f() {}\n");
    let run = repo.xtask(&["public-ready"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(run.findings().is_empty());
    assert!(run.stdout.contains("2 files scanned, no findings"), "{}", run.stdout);
    assert!(run.stderr.contains("no denylist configured"), "{}", run.stderr);
}

#[test]
fn public_ready_binary_files_are_not_read_as_text() {
    let repo = Repo::new("binary");
    let ip = join(&["192", ".168.", "7.31"]);
    let mut bytes = vec![0u8, 1, 2, 0];
    bytes.extend_from_slice(format!("host {ip}\n").as_bytes());
    std::fs::write(repo.dir.path().join("blob.bin"), bytes).expect("write a binary file");
    repo.write("a.txt", "fine\n");
    let run = repo.xtask(&["public-ready"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(run.stdout.contains("2 files scanned"), "{}", run.stdout);
}

#[test]
fn public_ready_policy_allowlists_lines_by_hash_and_switches_rules_per_path() {
    let repo = Repo::new("policy");
    let ip = join(&["198", ".18.", "0.7"]);
    repo.write("docs/a.md", &format!("host {ip} here\n"));
    repo.write("src/b.md", &format!("  host {ip} here\n"));
    repo.write("src/c.md", &format!("other {ip} line\n"));
    let first = repo.xtask(&["public-ready", "--suggest-allow"]);
    assert_eq!(first.code, 1);
    assert_eq!(first.findings().len(), 3, "{}", first.all());
    assert!(!first.all().contains(&ip));
    // The entries `--suggest-allow` prints are what the policy takes: it accepts the two lines it names.
    let entries: Vec<&str> = first.stdout.lines().filter(|l| l.starts_with("sha256 = ")).collect();
    assert_eq!(entries.len(), 2, "two distinct lines: {entries:?}");
    let policy: String = entries
        .iter()
        .map(|e| format!("[[allow]]\nrule = \"ipv4\"\n{e}\n\n"))
        .collect();
    repo.write("policy/public_ready.toml", &policy);
    let allowed = repo.xtask(&["public-ready"]);
    assert_eq!(allowed.code, 0, "{}", allowed.all());
    // A switch per path does the same for a whole directory.
    repo.write(
        "policy/public_ready.toml",
        "[[off]]\nrule = \"ipv4\"\npaths = [\"docs/\", \"src/*.md\"]\n",
    );
    assert_eq!(repo.xtask(&["public-ready"]).code, 0);
    repo.write(
        "policy/public_ready.toml",
        "[[off]]\nrule = \"ipv4\"\npaths = [\"docs/\"]\n",
    );
    let partly = repo.xtask(&["public-ready"]);
    assert_eq!(partly.findings(), vec!["src/b.md:1: ipv4", "src/c.md:1: ipv4"]);
    repo.write("policy/public_ready.toml", "[rules]\nipv4 = false\n");
    assert_eq!(repo.xtask(&["public-ready"]).code, 0);
    repo.write("policy/public_ready.toml", "[rules]\nipv5 = false\n");
    let broken = repo.xtask(&["public-ready"]);
    assert_eq!(
        broken.code,
        2,
        "a policy that names an unknown rule is an error: {}",
        broken.all()
    );
}

#[test]
fn public_ready_history_finds_a_planted_string_in_an_earlier_commit() {
    let repo = Repo::new("history");
    let home = join(&["/", "Users", "/zed/project"]);
    repo.write("keep.txt", "fine\n");
    let first = repo.commit("Add a file");
    repo.write("notes.txt", &format!("line one\nroot {home}\n"));
    let planted = repo.commit("Add notes");
    repo.write("notes.txt", "line one\nroot elsewhere\n");
    let removed = repo.commit("Remove the path again");
    assert_eq!(repo.xtask(&["public-ready"]).code, 0, "the tree is clean now");
    let all = repo.xtask(&["public-ready", "--history", "HEAD"]);
    assert_eq!(all.code, 1, "{}", all.all());
    assert_eq!(all.findings(), vec![format!("{planted}:notes.txt:2: home-path")]);
    assert!(!all.all().contains(&home), "the output never repeats the matched text");
    assert!(all.stderr.contains("1 findings in 3 commits"), "{}", all.stderr);
    // A range that starts after the planted commit does not see it.
    let later = repo.xtask(&["public-ready", "--history", &format!("{removed}..HEAD")]);
    assert_eq!(later.code, 0, "{}", later.all());
    let before = repo.xtask(&["public-ready", "--history", &format!("{first}..HEAD")]);
    assert_eq!(before.findings().len(), 1);
}

#[test]
fn public_ready_history_scans_commit_messages_and_files_added_without_hunks() {
    let repo = Repo::new("messages");
    let ip = join(&["10", ".9.8.", "7"]);
    repo.write("a.txt", "fine\n");
    repo.commit("Plain first commit");
    repo.write("b.txt", "fine too\n");
    let with_message = repo.commit(&format!(
        "Point the check at {ip}\n\nA second paragraph.\nCo-Authored-By: Bot <noreply@example.com>"
    ));
    repo.write("keys/id.txt", "x\n");
    let with_artifact = repo.commit("Add a key directory");
    let run = repo.xtask(&["public-ready", "--history", "HEAD"]);
    assert_eq!(run.code, 1, "{}", run.all());
    let findings = run.findings();
    assert!(
        findings.contains(&format!("{with_message}:@message:1: ipv4").as_str()),
        "{findings:?}"
    );
    assert!(
        findings.contains(&format!("{with_artifact}:keys/id.txt:0: private-artifact").as_str()),
        "{findings:?}"
    );
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(!run.all().contains(&ip));
}

#[test]
fn public_ready_history_handles_odd_file_names_and_line_numbers() {
    let repo = Repo::new("oddnames");
    let ip = join(&["10", ".9.8.", "7"]);
    repo.write("with space/a b.txt", "one\ntwo\n");
    repo.commit("Add a file with spaces");
    repo.write("with space/a b.txt", &format!("one\ntwo\n{ip}\nfour\n"));
    let second = repo.commit("Extend it");
    repo.write("with space/a b.txt", &format!("zero\none\ntwo\n{ip}\nfour\n"));
    let third = repo.commit("Prepend a line");
    let run = repo.xtask(&["public-ready", "--history", "HEAD"]);
    assert_eq!(
        run.findings(),
        vec![format!("{second}:with space/a b.txt:3: ipv4")],
        "only the commit that added the line reports it; {third} moved it: {}",
        run.all()
    );
}

#[test]
fn public_ready_stdin_scans_piped_text() {
    let repo = Repo::new("stdin");
    let ip = join(&["10", ".9.8.", "7"]);
    let clean = repo.xtask_stdin(
        &["public-ready", "--stdin"],
        "## Summary\n\nAdds a scanner for user@example.com.\n",
    );
    assert_eq!(clean.code, 0, "{}", clean.all());
    let dirty = repo.xtask_stdin(
        &["public-ready", "--stdin"],
        &format!("## Summary\n\nTested on {ip}.\n"),
    );
    assert_eq!(dirty.code, 1, "{}", dirty.all());
    assert_eq!(dirty.findings(), vec!["<stdin>:3: ipv4"]);
    assert!(!dirty.all().contains(&ip));
}

#[test]
fn public_ready_denylist_matches_contents_and_file_names() {
    let repo = Repo::new("denylist");
    let (_keep, list) = denylist("# private names\nzebracorn\nword:ace\nplanet nine => host-a\n");
    repo.write(
        "notes.txt",
        "fine\nthe Zebracorn project\nan ace here and a place there\n",
    );
    repo.write("docs/planet-nine.md", "no names inside\n");
    repo.write("docs/other.md", "planet nine is mentioned\n");
    let list_arg = list.to_str().expect("a UTF-8 path");
    let run = repo.xtask(&["public-ready", "--denylist", list_arg]);
    assert_eq!(run.code, 1, "{}", run.all());
    let findings = run.findings();
    for expected in [
        "notes.txt:2: denylist",
        "notes.txt:3: denylist",
        "docs/other.md:1: denylist",
    ] {
        assert!(findings.contains(&expected), "missing `{expected}` in {findings:?}");
    }
    assert_eq!(findings.len(), 3, "{findings:?}");
    assert!(!run.stderr.contains("no denylist configured"));
    let lower = run.all().to_lowercase();
    assert!(
        !lower.contains("zebracorn") && !lower.contains("planet nine"),
        "the output never repeats a name"
    );
    // A name in a file name is found too, at line 0, and the output has to name the file.
    repo.write("docs/zebracorn-notes.md", "x\n");
    let named = repo.xtask(&["public-ready", "--denylist", list_arg]);
    assert!(
        named.findings().iter().any(|l| l.ends_with(":0: denylist")),
        "{}",
        named.all()
    );
}

#[test]
fn public_ready_denylist_comes_from_the_environment_and_must_be_outside_the_repository() {
    let repo = Repo::new("denyenv");
    repo.write("notes.txt", "the zebracorn project\n");
    let (_keep, list) = denylist("zebracorn\n");
    let from_env = repo.xtask_with_env(&["public-ready"], "KORDLET_PUBLIC_DENYLIST", &list);
    assert_eq!(from_env.findings(), vec!["notes.txt:1: denylist"], "{}", from_env.all());
    // The same entries inside the repository are refused, whatever way they are named.
    repo.write("inside.txt", "zebracorn\n");
    let inside = repo.dir.path().join("inside.txt");
    let flag = repo.xtask(&["public-ready", "--denylist", inside.to_str().expect("a UTF-8 path")]);
    assert_eq!(flag.code, 2, "{}", flag.all());
    assert!(flag.stderr.contains("inside the repository"), "{}", flag.stderr);
    let env = repo.xtask_with_env(&["public-ready"], "KORDLET_PUBLIC_DENYLIST", &inside);
    assert_eq!(env.code, 2, "{}", env.all());
    // A denylist that cannot be read is an error, not a pass.
    let missing = repo.xtask(&["public-ready", "--denylist", "/nonexistent/denylist.txt"]);
    assert_eq!(missing.code, 2, "{}", missing.all());
}

#[test]
fn public_ready_commit_trailers_pass_with_the_no_reply_allowlist() {
    let repo = Repo::new("trailer");
    let message = "Say what changed\n\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>";
    repo.write("a.txt", "x\n");
    repo.commit(message);
    let strict = repo.xtask(&["public-ready", "--history", "HEAD"]);
    assert_eq!(
        strict.findings(),
        vec![format!("{}:@message:3: email", &repo.git(&["rev-parse", "HEAD"])[..12])]
    );
    repo.write(
        "policy/public_ready.toml",
        "[emails]\nallow = [\"noreply@anthropic.com\", \"@users.noreply.github.com\"]\n",
    );
    repo.commit("Allow the no-reply address");
    let allowed = repo.xtask(&["public-ready", "--history", "HEAD~1..HEAD"]);
    assert_eq!(allowed.code, 0, "{}", allowed.all());
}

#[test]
fn public_ready_usage_errors_exit_two() {
    let repo = Repo::new("usage");
    for args in [
        vec!["public-ready", "--bogus"],
        vec!["public-ready", "--history"],
        vec!["public-ready", "--history", "--stdin"],
        vec!["public-ready", "--stdin", "--history", "HEAD"],
        vec!["public-ready", "--denylist"],
    ] {
        let run = repo.xtask(&args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.all());
    }
    let help = repo.xtask(&["public-ready", "--help"]);
    assert_eq!(help.code, 0);
    assert!(help.stdout.contains("home-path") && help.stdout.contains("--history"));
    // An unreadable revision is an error too.
    repo.write("a.txt", "x\n");
    repo.commit("First");
    let bad = repo.xtask(&["public-ready", "--history", "no-such-revision"]);
    assert_eq!(bad.code, 2, "{}", bad.all());
}

const PLAN_TEXT: &str = "# Plan\n\n## 4. Phase\n\nphase text\n\n### P0-04 Public-readiness scanner\n\
    `sonnet` - M\n- **Goal.** A scanner.\n- **Paths.** Read DOCS and run on MACHINE.\n- **Accept.** `cargo test`\n\n\
    ### P0-05 Next\nunrelated\n";

fn plan_with(docs: &str, machine: &str) -> (Dir, PathBuf) {
    let dir = Dir::new("plan");
    dir.write("PLAN.md", &PLAN_TEXT.replace("DOCS", docs).replace("MACHINE", machine));
    let path = dir.path().join("PLAN.md");
    (dir, path)
}

#[test]
fn public_ready_card_rewrites_private_paths_and_names() {
    let repo = Repo::new("card");
    let docs = join(&["`/", "Users", "/zed/.config/tool/design/ARCH.md`"]);
    let (_plan_dir, plan) = plan_with(&docs, "planet-nine");
    let (_deny_dir, list) = denylist("planet-nine => host-a\nzed => user\n");
    let run = repo.xtask(&[
        "card",
        "--plan",
        plan.to_str().expect("a UTF-8 path"),
        "--package",
        "P0-04",
        "--denylist",
        list.to_str().expect("a UTF-8 path"),
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    let expected = "P0-04 Public-readiness scanner\n\n`sonnet` - M\n- **Goal.** A scanner.\n\
        - **Paths.** Read `<private path>` and run on host-a.\n- **Accept.** `cargo test`\n";
    assert_eq!(run.stdout, expected);
    let lower = run.all().to_lowercase();
    assert!(!lower.contains("planet-nine") && !lower.contains("zed"), "{lower}");
    let json = repo.xtask(&[
        "card",
        "--plan",
        plan.to_str().expect("a UTF-8 path"),
        "--package",
        "p0-04",
        "--denylist",
        list.to_str().expect("a UTF-8 path"),
        "--json",
    ]);
    assert_eq!(json.code, 0, "{}", json.all());
    assert!(
        json.stdout.contains("\"title\":\"P0-04 Public-readiness scanner\"") && json.stdout.contains("\"body\":"),
        "{}",
        json.stdout
    );
    assert!(json.stdout.contains("host-a"));
}

#[test]
fn public_ready_card_refuses_text_that_still_matches_and_never_prints_it() {
    let repo = Repo::new("cardrefuse");
    let docs = join(&["`/", "Users", "/zed/.config/tool/design/ARCH.md`"]);
    let ip = join(&["192", ".168.", "7.31"]);
    let (_plan_dir, plan) = plan_with(&docs, &format!("zebracorn at {ip}"));
    // The name has no replacement, so it stays and the card is refused; so does the address.
    let (_deny_dir, list) = denylist("zebracorn\n");
    let run = repo.xtask(&[
        "card",
        "--plan",
        plan.to_str().expect("a UTF-8 path"),
        "--package",
        "P0-04",
        "--denylist",
        list.to_str().expect("a UTF-8 path"),
    ]);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.stdout.is_empty(),
        "nothing is printed when the card is refused: {}",
        run.stdout
    );
    assert!(run.stderr.contains("card:body:3: denylist"), "{}", run.stderr);
    assert!(run.stderr.contains("card:body:3: ipv4"), "{}", run.stderr);
    let lower = run.all().to_lowercase();
    assert!(!lower.contains("zebracorn") && !lower.contains(&ip), "{lower}");
}

#[test]
fn public_ready_card_needs_a_denylist_unless_told_otherwise() {
    let repo = Repo::new("cardnodeny");
    let (_plan_dir, plan) = plan_with("`docs/ARCH.md`", "worker-1");
    let plan_arg = plan.to_str().expect("a UTF-8 path");
    let missing = repo.xtask(&["card", "--plan", plan_arg, "--package", "P0-04"]);
    assert_eq!(missing.code, 2, "{}", missing.all());
    assert!(missing.stderr.contains("no denylist configured") && missing.stdout.is_empty());
    let patterns_only = repo.xtask(&["card", "--plan", plan_arg, "--package", "P0-04", "--no-denylist"]);
    assert_eq!(patterns_only.code, 0, "{}", patterns_only.all());
    assert!(patterns_only.stdout.starts_with("P0-04 Public-readiness scanner\n\n"));
    assert!(
        !patterns_only.stdout.contains("unrelated"),
        "the card stops at the next heading"
    );
    let unknown = repo.xtask(&["card", "--plan", plan_arg, "--package", "P9-99", "--no-denylist"]);
    assert_eq!(unknown.code, 2, "{}", unknown.all());
    assert!(!unknown.all().contains("PLAN.md"), "the plan's path is not echoed");
    let usage = repo.xtask(&["card", "--package", "P0-04"]);
    assert_eq!(usage.code, 2, "{}", usage.all());
}
