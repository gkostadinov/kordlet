// The transcript of one step as data (BUILD_PLAN P10-03; the rules of v1's swarmhub/static/hub/transcript.js).
//
// Entries are patched in place by id (a tool call that starts and later completes is one entry whose status changes)
// and kept in (ts, seq) order. Token deltas from the stream grow the text of the entry they name, or a provisional
// message until the stored entry arrives and replaces it. The cursor is the highest stored `seq`, so the next read
// asks only for what came after it.

/**
 * One transcript entry as the v1 transcript route answers it (the fields this client reads).
 * @typedef {{id: string, kind?: string, ts?: number | string, seq?: number, text?: string, status?: string,
 *   output?: string, tool?: {name?: string, title?: string, input?: unknown}, files?: {path: string, change?: string}[],
 *   items?: {text: string, done?: boolean}[], mode?: string, reason?: string, exit_code?: number,
 *   provisional?: boolean, steer_id?: string,
 *   attachments?: {id: string, name: string, type: string, kind: string, size: number, sha256?: string}[]}} Entry
 */

/** The fields whose change makes an entry render again. @param {Entry} e */
export function signature(e) {
  return [
    e.seq ?? 0,
    e.status ?? "",
    (e.text ?? "").length,
    (e.output ?? "").length,
    e.items ? JSON.stringify(e.items) : "",
    e.files?.length ?? 0,
    e.reason ?? "",
    e.attachments ? e.attachments.map((a) => a.id).join(",") : "",
    e.provisional ? "p" : "",
  ].join("|");
}

/** The order of entries: by time, then by sequence (a provisional entry sorts last). @param {Entry} e */
export function sortKey(e) {
  return [Number(e.ts) || 0, e.seq ?? Number.MAX_SAFE_INTEGER];
}

/** @param {number[]} a @param {number[]} b */
function compare(a, b) {
  return a[0] - b[0] || a[1] - b[1];
}

export class TranscriptModel {
  /** @param {{maxEntries?: number}} [o] */
  constructor(o = {}) {
    /** @type {Map<string, Entry>} */
    this.entries = new Map();
    /** @type {Map<string, string>} */
    this.signatures = new Map();
    /** The highest stored sequence seen; the next read asks for what came after it. */
    this.cursor = 0;
    /** Older entries were dropped to keep the newest `maxEntries`. */
    this.truncated = false;
    this.maxEntries = o.maxEntries ?? 4000;
  }

  /**
   * Stores or patches an entry; answers whether it changed.
   * @param {Entry} entry
   */
  upsert(entry) {
    if (!entry || typeof entry.id !== "string") return false;
    const sig = signature(entry);
    if (this.signatures.get(entry.id) === sig) return false;
    this.entries.set(entry.id, entry);
    this.signatures.set(entry.id, sig);
    if (typeof entry.seq === "number" && !entry.provisional) this.cursor = Math.max(this.cursor, entry.seq);
    return true;
  }

  /** Drops the oldest entries beyond `maxEntries`, in one sort. */
  trim() {
    const extra = this.entries.size - this.maxEntries;
    if (extra <= 0) return;
    for (const e of this.ordered().slice(0, extra)) {
      this.entries.delete(e.id);
      this.signatures.delete(e.id);
    }
    this.truncated = true;
  }

  /**
   * Applies one stored page; answers the ids that changed.
   * @param {Entry[]} entries
   */
  applyPage(entries) {
    /** @type {string[]} */
    const changed = [];
    for (const e of entries) if (this.upsert(e)) changed.push(e.id);
    this.trim();
    return changed;
  }

  /**
   * Grows the provisional entry `itemId` by `text` (a token delta); an entry not stored yet becomes a provisional
   * message. A delta for a stored entry changes nothing: the stored text may already hold it, so the caller reads
   * the stored entries again instead. Answers `"grown"`, `"stored"` (read again) or `"none"`.
   * @param {string} itemId @param {string} text
   * @returns {"grown" | "stored" | "none"}
   */
  applyDelta(itemId, text) {
    const prior = this.entries.get(itemId);
    if (prior && !prior.provisional) return "stored";
    const next = prior
      ? { ...prior, text: (prior.text ?? "") + text }
      : { id: itemId, kind: "message", text, ts: Date.now() / 1000, provisional: true };
    const grown = this.upsert(next);
    this.trim();
    return grown ? "grown" : "none";
  }

  /** Every entry in order. @returns {Entry[]} */
  ordered() {
    return [...this.entries.values()].sort((a, b) => compare(sortKey(a), sortKey(b)));
  }

  /** The text of the last message, which a final result that repeats it does not show again. */
  lastMessageText() {
    const messages = this.ordered().filter((e) => e.kind === "message" && e.text);
    return messages.length ? String(messages[messages.length - 1].text).trim() : "";
  }
}

/**
 * The files a step changed, from its edit entries: the latest change of each path, in first-seen order.
 * @param {Entry[]} entries
 * @returns {{path: string, change: string, entry: string}[]}
 */
export function changedFiles(entries) {
  /** @type {Map<string, {path: string, change: string, entry: string}>} */
  const files = new Map();
  for (const e of entries) {
    for (const f of e.files ?? []) {
      if (typeof f?.path !== "string") continue;
      files.set(f.path, { path: f.path, change: f.change ?? "update", entry: e.id });
    }
  }
  return [...files.values()];
}

/**
 * The input of a tool call as a value: an object, a string, or `null`.
 * @param {unknown} input
 */
export function parseInput(input) {
  if (input === null || input === undefined || input === "") return null;
  if (typeof input === "object") return input;
  try {
    const value = JSON.parse(String(input));
    return value && typeof value === "object" ? value : String(input);
  } catch {
    return String(input);
  }
}

/**
 * The lines of an edit as a small diff: removed lines then added lines, or `null` when the input is not an edit.
 * @param {unknown} rawInput
 * @returns {{path: string | null, lines: {sign: "+" | "-", text: string}[]} | null}
 */
export function editDiff(rawInput) {
  const input = /** @type {any} */ (parseInput(rawInput));
  if (!input || typeof input !== "object") return null;
  if (typeof input.old_string !== "string" && typeof input.new_string !== "string") return null;
  /** @type {{sign: "+" | "-", text: string}[]} */
  const lines = [];
  if (input.old_string) for (const text of String(input.old_string).split("\n")) lines.push({ sign: "-", text });
  if (input.new_string) for (const text of String(input.new_string).split("\n")) lines.push({ sign: "+", text });
  return { path: typeof input.file_path === "string" ? input.file_path : null, lines };
}

// ---------------------------------------------------------------------------------------------- shell rows
//
// Agents start most shell commands with `cd <their worktree> &&`, so a row cut to one line showed only the path. A
// shell row shows the command without those prefixes, the directory they lead to beside it, and the description the
// agent gave the call (Claude Code's Bash tool sends one) above it. The expanded input keeps the whole command. The
// worker drops a `cd` into the session's own directory from new titles by the same grammar (`kordlet-exec` `split_cd`),
// and the hub client (`swarmhub/static/hub/model.js`) has the same rules; `command.test.js` runs one table against both.

/** Tool names whose title is a shell command: Claude's and Paseo's `Bash`, Codex's `shell`, and the other names the
 * worker titles as one (`kordlet-exec` `tool_title`). */
const SHELL_TOOLS = new Set(["bash", "shell", "exec_command", "local_shell"]);

/**
 * One plain `cd <dir> &&` (or `cd <dir>;`) at the start of a command. The directory is one word, bare or quoted,
 * with nothing the shell would expand or read specially: no `$`, backquote, backslash, glob, brace, history or comment
 * character, and no redirection.
 */
const CD_PREFIX = /^cd[ \t]+('[^']*'|"[^"$`\\!]*"|[^\s'"$`\;&|<>(){}[\]*?!#]+)[ \t]*(?:&&|;)\s*/;

/**
 * A command without the plain `cd <dir> &&` prefixes before it, and the directory they lead to (empty when there is
 * none). Anything else that moves (a subshell, `pushd`, `cd -`, a `cd` with `||`, in a pipeline or to a computed path)
 * is no plain prefix, and the command is answered as it is.
 * @param {string} text
 * @returns {{command: string, dir: string}}
 */
export function splitCd(text) {
  const whole = String(text ?? "");
  let rest = whole.trimStart();
  let dir = "";
  for (let m = CD_PREFIX.exec(rest); m; m = CD_PREFIX.exec(rest)) {
    const word = m[1];
    const target = /^['"]/.test(word) ? word.slice(1, -1) : word;
    if (!target || target.startsWith("-")) break;
    dir = !dir || /^[/~]/.test(target) ? target : `${dir.replace(/\/+$/, "")}/${target}`;
    rest = rest.slice(m[0].length);
  }
  if (!dir || !rest.trim() || /^[;&|)]/.test(rest)) return { command: whole, dir: "" };
  return { command: rest.trimEnd(), dir };
}

/**
 * A directory as a row shows it: an absolute path by its last two parts, a shorter or relative one whole.
 * @param {string} dir
 */
export function shortDir(dir) {
  const parts = String(dir ?? "").split("/").filter(Boolean);
  return /^[/~]/.test(dir) && parts.length > 2 ? `…/${parts.slice(-2).join("/")}` : dir;
}

/**
 * How a shell call reads in its row, or `null` for any other entry: the command without its plain `cd` prefixes, the
 * directory they lead to, and the agent's one-line description of the call (empty when it gave none). A row shows
 * the description, when there is one, above the command, and the command always.
 * @param {Entry} e
 * @returns {{command: string, dir: string, description: string} | null}
 */
export function shellView(e) {
  const name = String(e?.tool?.name ?? "").toLowerCase();
  if (e?.kind !== "command" && !(e?.kind === "tool" && SHELL_TOOLS.has(name))) return null;
  const { command, dir } = splitCd(e.tool?.title || e.text || "");
  const input = /** @type {any} */ (parseInput(e.tool?.input));
  const said = input && typeof input === "object" && typeof input.description === "string" ? input.description : "";
  return { command, dir, description: said.split(/\s+/).filter(Boolean).join(" ") };
}
