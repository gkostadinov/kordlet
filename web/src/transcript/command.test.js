// The rules a shell row is read by, run against both clients that show transcripts: mission control and the phone
// (`./model.js`) and the hub (`swarmhub/static/hub/model.js`), so the two copies cannot drift apart.

import { test } from "node:test";
import assert from "node:assert/strict";

import * as app from "./model.js";
import * as hub from "../../../swarmhub/static/hub/model.js";

const WT = "/Users/user/.config/kordlet/worker-state/worktrees/.warm/repo-acme-orbit-50d0dc45/cards/c-7f3a";

/** [command, what the row shows, the directory it shows beside it] */
const SPLIT = [
  [`cd ${WT} && cargo test --workspace`, "cargo test --workspace", WT],
  [`cd ${WT}; git status --short`, "git status --short", WT],
  [`cd ${WT}&&git diff`, "git diff", WT],
  [`  cd ${WT} &&   make check  `, "make check", WT],
  [`cd ${WT} && cd crates/kordlet-exec && cargo test`, "cargo test", `${WT}/crates/kordlet-exec`],
  [`cd /a/ && cd b && ls`, "ls", "/a/b"],
  ["cd /a && cd /b && make", "make", "/b"],
  ['cd "/my dir" && ls', "ls", "/my dir"],
  ["cd '/x $y' && ls", "ls", "/x $y"],
  ["cd ~/src && make", "make", "~/src"],
  ["cd crates && cargo build", "cargo build", "crates"],
  // The rest is shown whole, whatever it does.
  [`cd ${WT} && cargo test 2>&1 | tail -20`, "cargo test 2>&1 | tail -20", WT],
  [`cd ${WT} && make || echo failed`, "make || echo failed", WT],
  [`cd ${WT} && cd - && make`, "cd - && make", WT],
  [`cd ${WT} && (cd sub && make)`, "(cd sub && make)", WT],
];

/** Commands with no plain `cd` prefix: the row shows them as they are, with no directory. */
const KEEP = [
  "cargo test",
  `(cd ${WT} && make)`,
  `pushd ${WT} && make`,
  "cd - && make",
  "cd -P /a && make",
  "cd $HOME && ls",
  'cd "$DIR" && ls',
  "cd `pwd` && ls",
  'cd "/a/`x`" && ls',
  "cd ~/x* && ls",
  "cd /a/{b,c} && ls",
  "cd /a\\ b && ls",
  `cd ${WT} || exit 1; make`,
  `cd ${WT} | cat`,
  `cd ${WT} & make`,
  `cd ${WT} 2>/dev/null && make`,
  `ls && cd ${WT} && make`,
  `cd ${WT}`,
  `cd ${WT} && `,
  `cd ${WT} && && make`,
  `cd ${WT} ; ; make`,
  "cd '' && ls",
  "cd && ls",
  "cdx /a && ls",
  `echo cd ${WT} && make`,
];

for (const [name, impl] of /** @type {[string, any][]} */ ([["mission control", app], ["hub", hub]])) {
  test(`${name}: plain cd prefixes are split off a command, and the directory they lead to kept`, () => {
    for (const [text, command, dir] of SPLIT) assert.deepEqual(impl.splitCd(text), { command, dir }, text);
  });

  test(`${name}: a command that moves in any other way is left as it is`, () => {
    for (const text of KEEP) assert.deepEqual(impl.splitCd(text), { command: text, dir: "" }, text);
    assert.deepEqual(impl.splitCd(undefined), { command: "", dir: "" });
  });

  test(`${name}: a directory shows its last two parts when it is a long absolute path`, () => {
    assert.equal(impl.shortDir(WT), "…/cards/c-7f3a");
    assert.equal(impl.shortDir("~/a/b/c"), "…/b/c");
    assert.equal(impl.shortDir("/a/b"), "/a/b");
    assert.equal(impl.shortDir("crates/kordlet-exec/src"), "crates/kordlet-exec/src");
  });

  test(`${name}: a shell call reads as its command, its directory and the agent's description`, () => {
    const command = `cd ${WT} && cargo test -p kordlet-exec`;
    const claude = { id: "t1", kind: "tool", tool: { name: "Bash", title: command, input: JSON.stringify({ command, description: "Run the\n exec  tests", timeout: 600000 }) } };
    assert.deepEqual(impl.shellView(claude), { command: "cargo test -p kordlet-exec", dir: WT, description: "Run the exec tests" });
    const parsed = { ...claude, tool: { ...claude.tool, input: { command, description: "Run them" } } };
    assert.equal(impl.shellView(parsed).description, "Run them", "an input already parsed is read the same");
    const codex = { id: "t2", kind: "tool", tool: { name: "shell", title: "cargo fmt --check", input: '["bash", "-lc", "cargo fmt --check"]' } };
    assert.deepEqual(impl.shellView(codex), { command: "cargo fmt --check", dir: "", description: "" });
    const clipped = { ...claude, tool: { ...claude.tool, input: '{"command": "cd /a && make", "descr…' } };
    assert.deepEqual(impl.shellView(clipped), { command: "cargo test -p kordlet-exec", dir: WT, description: "" }, "a clipped input gives no description");
    const odd = { ...claude, tool: { ...claude.tool, input: JSON.stringify({ command, description: 42 }) } };
    assert.equal(impl.shellView(odd).description, "");
    for (const tool of ["exec_command", "local_shell", "bash"]) assert.ok(impl.shellView({ id: "x", kind: "tool", tool: { name: tool, title: "ls" } }), tool);
    assert.deepEqual(impl.shellView({ id: "c1", kind: "command", tool: { title: `cd ${WT} && cargo fmt --check` } }), { command: "cargo fmt --check", dir: WT, description: "" });
    assert.deepEqual(impl.shellView({ id: "c2", kind: "command", text: "make test" }), { command: "make test", dir: "", description: "" });
  });

  test(`${name}: only shell calls are read as commands`, () => {
    for (const e of [
      { id: "r", kind: "tool", tool: { name: "Read", title: "cd /a && x" } },
      { id: "o", kind: "tool", tool: { name: "BashOutput", title: "cd /a && x" } },
      { id: "m", kind: "message", text: "cd /a && x" },
      { id: "n", kind: "tool" },
    ]) assert.equal(impl.shellView(e), null, e.id);
  });
}

test("the hub's ticker line shows a shell call's command, not the cd before it", () => {
  const e = { id: "t", kind: "tool", status: "running", tool: { name: "Bash", title: `cd ${WT} && cargo clippy --workspace` } };
  assert.equal(hub.activityLine(e).text, "cargo clippy --workspace");
  assert.equal(hub.activityLine({ id: "c", kind: "command", tool: { title: `cd ${WT} && make` } }).text, "make");
  assert.equal(hub.activityLine({ id: "r", kind: "tool", tool: { name: "Read", title: "src/a.rs" } }).text, "src/a.rs");
  assert.equal(hub.activityLine({ id: "e", kind: "tool", tool: { name: "Edit" }, files: [{ path: "a.rs" }] }).text, "a.rs");
});
