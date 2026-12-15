// The rules a shell row is read by, in mission control and on the phone (which imports `./model.js`).

import { test } from "node:test";
import assert from "node:assert/strict";

import { shellView, shortDir, splitCd } from "./model.js";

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

test("plain cd prefixes are split off a command, and the directory they lead to kept", () => {
  for (const [text, command, dir] of SPLIT) assert.deepEqual(splitCd(text), { command, dir }, text);
});

test("a command that moves in any other way is left as it is", () => {
  for (const text of KEEP) assert.deepEqual(splitCd(text), { command: text, dir: "" }, text);
  assert.deepEqual(splitCd(undefined), { command: "", dir: "" });
});

test("a directory shows its last two parts when it is a long absolute path", () => {
  assert.equal(shortDir(WT), "…/cards/c-7f3a");
  assert.equal(shortDir("~/a/b/c"), "…/b/c");
  assert.equal(shortDir("/a/b"), "/a/b");
  assert.equal(shortDir("crates/kordlet-exec/src"), "crates/kordlet-exec/src");
});

test("a shell call reads as its command, its directory and the agent's description", () => {
  const command = `cd ${WT} && cargo test -p kordlet-exec`;
  const claude = { id: "t1", kind: "tool", tool: { name: "Bash", title: command, input: JSON.stringify({ command, description: "Run the\n exec  tests", timeout: 600000 }) } };
  assert.deepEqual(shellView(claude), { command: "cargo test -p kordlet-exec", dir: WT, description: "Run the exec tests" });
  const parsed = { ...claude, tool: { ...claude.tool, input: { command, description: "Run them" } } };
  assert.equal(shellView(parsed).description, "Run them", "an input already parsed is read the same");
  const codex = { id: "t2", kind: "tool", tool: { name: "shell", title: "cargo fmt --check", input: '["bash", "-lc", "cargo fmt --check"]' } };
  assert.deepEqual(shellView(codex), { command: "cargo fmt --check", dir: "", description: "" });
  const clipped = { ...claude, tool: { ...claude.tool, input: '{"command": "cd /a && make", "descr…' } };
  assert.deepEqual(shellView(clipped), { command: "cargo test -p kordlet-exec", dir: WT, description: "" }, "a clipped input gives no description");
  const odd = { ...claude, tool: { ...claude.tool, input: JSON.stringify({ command, description: 42 }) } };
  assert.equal(shellView(odd).description, "");
  for (const tool of ["exec_command", "local_shell", "bash"]) assert.ok(shellView({ id: "x", kind: "tool", tool: { name: tool, title: "ls" } }), tool);
  assert.deepEqual(shellView({ id: "c1", kind: "command", tool: { title: `cd ${WT} && cargo fmt --check` } }), { command: "cargo fmt --check", dir: WT, description: "" });
  assert.deepEqual(shellView({ id: "c2", kind: "command", text: "make test" }), { command: "make test", dir: "", description: "" });
});

test("only shell calls are read as commands", () => {
  for (const e of [
    { id: "r", kind: "tool", tool: { name: "Read", title: "cd /a && x" } },
    { id: "o", kind: "tool", tool: { name: "BashOutput", title: "cd /a && x" } },
    { id: "m", kind: "message", text: "cd /a && x" },
    { id: "n", kind: "tool" },
  ]) assert.equal(shellView(e), null, e.id);
});
