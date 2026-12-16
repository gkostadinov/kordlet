// The live transcript of one step (BUILD_PLAN P10-03; the rendering rules of v1's swarmhub/static/hub/transcript.js).
//
// The stored entries are read from the transcript route after the last cursor; token deltas from the stream grow
// the text in between. The view follows the tail unless the reader scrolled up, and then a "Jump to latest" button
// counts what arrived meanwhile. Only the newest rows are in the page (a window that "Show earlier" widens), so a
// long transcript stays fast. A `delta.resync` (deltas were lost) or a step change reads the stored entries again;
// nothing is polled.

import { renderMarkdown } from "../../core/markdown.js";
import { cardBase } from "../brainstorm/attachments.js";
import { renderSent, createBlobCache } from "../brainstorm/sent.js";
import { el } from "../shell/index.js";
import { TranscriptModel, editDiff, parseInput, shellView, shortDir } from "./model.js";

/** @typedef {import("./model.js").Entry} Entry */

const OUTPUT_LINES = 12;
/** Rows in the page at first; "Show earlier" adds this many more. */
export const WINDOW = 200;

/** @param {string} text @param {number} n */
function short(text, n) {
  const t = String(text ?? "");
  return t.length > n ? `${t.slice(0, n - 1)}…` : t;
}

/**
 * A block of output, cut to its first (or last) lines with a button for the rest. `state.all` remembers whether the
 * reader opened it, across renders.
 * @param {string} text @param {boolean} [tail] @param {{all?: boolean}} [state]
 */
function lineBlock(text, tail = false, state = {}) {
  const lines = String(text).replace(/\s+$/, "").split("\n");
  const pre = el("pre", { class: "tx-pre", tabindex: "0" });
  const box = el("div", { class: "tx-io" }, [pre]);
  /** @param {boolean} all */
  const render = (all) => {
    const shown = all || lines.length <= OUTPUT_LINES ? lines : tail ? lines.slice(-OUTPUT_LINES) : lines.slice(0, OUTPUT_LINES);
    pre.textContent = shown.join("\n");
  };
  render(Boolean(state.all));
  if (lines.length > OUTPUT_LINES) {
    const hidden = lines.length - OUTPUT_LINES;
    const more = el("button", { type: "button", class: "link", text: state.all ? "Show less" : `Show ${hidden} more lines` });
    more.addEventListener("click", () => {
      state.all = !state.all;
      render(state.all);
      more.textContent = state.all ? "Show less" : `Show ${hidden} more lines`;
    });
    if (tail) box.prepend(more);
    else box.append(more);
  }
  return box;
}

/** A tool's input: an edit as a small diff, a command as a command line, anything else as JSON. @param {Entry} e */
function inputBlock(e) {
  const diff = editDiff(e.tool?.input);
  if (diff) {
    const pre = el("pre", { class: "tx-pre tx-diff", tabindex: "0" });
    for (const line of diff.lines) {
      pre.append(el("span", { class: line.sign === "+" ? "add" : "del", text: `${line.sign} ${line.text}` }), "\n");
    }
    return el("div", { class: "tx-io" }, [...(diff.path ? [el("div", { class: "mono", text: diff.path })] : []), pre]);
  }
  const input = /** @type {any} */ (parseInput(e.tool?.input));
  if (input === null) return null;
  if (typeof input === "string") return lineBlock(input);
  if (typeof input.command === "string" && Object.keys(input).length <= 3) return lineBlock(`$ ${input.command}`);
  return lineBlock(JSON.stringify(input, null, 2));
}

/** @param {string | undefined} status */
function mark(status) {
  const [cls, text] =
    status === "running" ? ["running", "…"] : status === "error" ? ["error", "✕"] : status === "stopped" ? ["stopped", "■"] : ["ok", "✓"];
  return el("span", { class: `tx-mark ${cls}`, "aria-label": status ?? "ok", text });
}

const CHANGE_MARK = /** @type {Record<string, string>} */ ({ add: "+", update: "~", delete: "−" });

/** @typedef {{open: boolean, output: {all?: boolean}, rerender: () => void}} RowUi */

/**
 * A shell call's text in its row: the command without its plain `cd` prefixes, with the directory they lead to beside
 * it, under the agent's description when it gave one. Hovering the command shows it whole.
 * @param {{command: string, dir: string, description: string}} view @param {string} title
 */
function shellText(view, title) {
  const parts = [el("span", { class: "tx-tool-title mono", text: short(view.command, 220), title })];
  if (view.dir) parts.push(el("span", { class: "tx-tool-dir mono", text: `in ${shortDir(view.dir)}`, title: view.dir }));
  const line = el("span", { class: "tx-tool-cmd" }, parts);
  if (!view.description) return [line];
  return [
    el("span", { class: "tx-tool-text" }, [
      el("span", { class: "tx-tool-desc", text: short(view.description, 220), title: view.description }),
      line,
    ]),
  ];
}

/** @param {Entry} e @param {RowUi} ui */
function toolRow(e, ui) {
  const command = e.kind === "command";
  const title = e.tool?.title || (e.files?.length ? "" : e.text || "");
  const shell = shellView(e);
  const head = el("button", { type: "button", class: `tx-tool-head${shell?.description ? " two-line" : ""}`, "aria-expanded": String(ui.open) }, [
    mark(e.status),
    el("span", { class: "tx-tool-name", text: command ? "Run" : e.tool?.name ?? "Tool" }),
    ...(shell ? shellText(shell, title) : [el("span", { class: "tx-tool-title mono", text: short(title, 220) })]),
  ]);
  if (Number.isInteger(e.exit_code) && e.exit_code !== 0) head.append(el("span", { class: "tx-tool-meta", text: `exit ${e.exit_code}` }));
  const box = el("div", { class: `tx-tool ${e.status ?? "ok"}` }, [head]);
  if (e.files?.length) {
    box.append(
      el(
        "ul",
        { class: "tx-files" },
        e.files.map((f) =>
          el("li", { class: `tx-file ${f.change ?? "update"}` }, [
            el("span", { class: "tx-file-mark", text: CHANGE_MARK[f.change ?? "update"] ?? "~" }),
            el("span", { class: "mono", text: f.path }),
          ]),
        ),
      ),
    );
  }
  // A running command shows its rolling output.
  const tail = command && e.status === "running" && e.output;
  if (ui.open) {
    const input = command ? null : inputBlock(e);
    if (input) box.append(el("div", { class: "tx-io-label", text: "Input" }), input);
    if (e.output) box.append(el("div", { class: "tx-io-label", text: "Output" }), lineBlock(e.output, command, ui.output));
    if (!input && !e.output) box.append(el("p", { class: "muted", text: e.status === "running" ? "Waiting for output…" : "No output recorded." }));
  } else if (tail) {
    box.append(lineBlock(String(e.output), true, ui.output));
  }
  head.addEventListener("click", () => {
    ui.open = !ui.open;
    ui.rerender();
  });
  return box;
}

/** The words of a steering message's delivery. @param {string} status @param {string} [mode] */
export function deliveryText(status, mode) {
  return (
    {
      pending: mode === "interrupt" ? "Interrupting…" : "Queued · delivered at its next step",
      queued: mode === "interrupt" ? "Interrupting…" : "Queued · delivered at its next step",
      delivered: "Delivered",
      applied: "Delivered",
      rejected: "Not delivered",
      sending: "Sending…",
      failed: "Failed to send",
    }[status] ?? status
  );
}

/**
 * A steering message. Files it carries (a steer's `attachments`) show between its text and its status: an image as a
 * thumbnail, a PDF as a chip, fetched from the card's file route; a bubble without files is drawn as before.
 * @param {Entry} e @param {((refs: import("../brainstorm/attachments.js").AttachmentRef[]) => HTMLElement) | null} [files]
 */
export function userRow(e, files = null) {
  const status = e.status ?? "applied";
  const refs = Array.isArray(e.attachments) ? e.attachments.filter((a) => a && typeof a.id === "string") : [];
  const attached = refs.length && files ? [files(refs)] : [];
  return el("div", { class: `tx-user ${status}` }, [
    el("div", { class: "tx-user-meta", text: e.mode === "interrupt" ? "You → agent · interrupt" : "You → agent" }),
    el("div", { class: "tx-user-text", text: e.text ?? "" }),
    ...attached,
    el("div", { class: "tx-user-status", text: deliveryText(status, e.mode) + (e.reason ? ` — ${e.reason}` : "") }),
  ]);
}

/** @param {Entry} e @param {RowUi} ui @param {string} lastMessage @param {Parameters<typeof userRow>[1]} [files] */
function renderEntry(e, ui, lastMessage, files = null) {
  switch (e.kind) {
    case "message": {
      const box = el("div", { class: `tx-msg${e.provisional ? " provisional" : ""}` });
      box.innerHTML = renderMarkdown(String(e.text ?? ""));
      return box;
    }
    case "reasoning": {
      const text = String(e.text ?? "").trim();
      const details = el("details", { class: "tx-reason" }, [
        el("summary", { text: text ? `Thinking · ${short(text, 140)}` : "Thinking…" }),
        el("div", { class: "tx-reason-body", text }),
      ]);
      if (ui.open) details.setAttribute("open", "");
      details.addEventListener("toggle", () => {
        ui.open = /** @type {HTMLDetailsElement} */ (details).open;
      });
      return details;
    }
    case "tool":
    case "command":
      return toolRow(e, ui);
    case "todo": {
      const items = e.items ?? [];
      const done = items.filter((i) => i.done).length;
      return el("div", { class: "tx-todo" }, [
        el("div", { class: "tx-todo-head", text: `Plan · ${done} of ${items.length} done` }),
        el(
          "ul",
          {},
          items.map((i) => el("li", { class: i.done ? "done" : "", text: `${i.done ? "✓" : "○"} ${i.text}` })),
        ),
      ]);
    }
    case "user":
      return userRow(e, files);
    case "result": {
      const failed = e.status === "error";
      const row = el("div", { class: `tx-result${failed ? " error" : ""}`, text: failed ? "Turn ended with an error" : "Turn complete" });
      const text = String(e.text ?? "").trim();
      if (text && text !== lastMessage) {
        const body = el("div", {});
        body.innerHTML = renderMarkdown(text);
        row.append(el("details", {}, [el("summary", { text: "Final result" }), body]));
      }
      return row;
    }
    case "error": {
      const box = el("div", { class: "tx-error", role: "alert" });
      box.innerHTML = renderMarkdown(String(e.text ?? "Error"));
      return box;
    }
    case "system":
      if (/** @type {any} */ (e).steer_id && e.status === "error") return userRow({ ...e, status: "rejected", reason: e.text }, files);
      return el("div", { class: `tx-system${e.status === "error" ? " error" : ""}`, text: e.text ?? "" });
    default:
      return el("div", { class: "tx-system", text: `${e.kind ?? "event"}${e.text ? `: ${e.text}` : ""}` });
  }
}

/**
 * A live transcript of one step.
 * @param {import("../../app.js").App} app
 * @param {string} stepId
 * @param {{onEntries?: (m: TranscriptModel) => void, cardId?: string}} [o] `cardId` is the card whose files a steer's attachments are
 */
export function createTranscript(app, stepId, o = {}) {
  const model = new TranscriptModel();
  const scroller = el("div", { class: "tx-scroll", tabindex: "0", role: "log", "aria-label": "Agent transcript" });
  const notice = el("div", { class: "tx-notice" });
  const earlier = el("button", { type: "button", class: "link tx-earlier", hidden: "", text: "Show earlier" });
  const list = el("div", { class: "tx-list" });
  const jump = el("button", { type: "button", class: "jump", hidden: "", text: "Jump to latest" });
  const root = el("div", { class: "tx", "data-step": stepId }, [scroller, jump]);
  scroller.append(notice, earlier, list);
  const unwatch = app.store.watch(stepId);
  const fileCache = createBlobCache();
  /** @type {Parameters<typeof userRow>[1]} */
  const filesOf = o.cardId
    ? (refs) => {
        const note = el("p", { class: "att-problem", role: "alert", hidden: "" });
        const list = renderSent(cardBase(/** @type {string} */ (o.cardId)), refs, fileCache, (m) => {
          note.textContent = m;
          note.hidden = false;
        });
        list.classList.add("tx-user-files");
        return el("div", { class: "tx-user-attachments" }, [list, note]);
      }
    : null;

  /** @type {Map<string, RowUi>} */
  const uis = new Map();
  /** The row of each entry, with the signature it was drawn for, so an unchanged row is never redrawn. */
  /** @type {Map<string, {key: string, node: HTMLElement}>} */
  const rows = new Map();
  let shown = WINDOW;
  let following = true;
  let unseen = 0;
  let loading = false;
  let again = false;
  let closed = false;
  /** @type {string | null} */
  let failure = null;
  let loaded = false;
  /** @type {ReturnType<typeof setTimeout> | null} */
  let reread = null;

  const atBottom = () => scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 48;
  const toEnd = () => {
    scroller.scrollTop = scroller.scrollHeight;
  };
  function updateJump() {
    jump.hidden = following;
    jump.textContent = unseen ? `${unseen} new · Jump to latest` : "Jump to latest";
  }
  scroller.addEventListener("scroll", () => {
    const bottom = atBottom();
    if (bottom !== following) {
      following = bottom;
      if (following) unseen = 0;
      updateJump();
    }
  });
  jump.addEventListener("click", () => {
    following = true;
    unseen = 0;
    toEnd();
    updateJump();
  });
  earlier.addEventListener("click", () => {
    shown += WINDOW;
    render(0);
  });

  /** @param {Entry} e @param {string} last */
  function rowOf(e, last) {
    let ui = uis.get(e.id);
    if (!ui) {
      const id = e.id;
      ui = {
        open: false,
        output: {},
        rerender: () => {
          render(0);
          // The reader toggled this row: keep their focus on it.
          /** @type {HTMLElement | null} */ (rows.get(id)?.node.querySelector("button, summary") ?? null)?.focus();
        },
      };
      uis.set(e.id, ui);
    }
    const key = `${model.signatures.get(e.id) ?? ""}|${ui.open}|${e.kind === "result" ? last : ""}`;
    const prior = rows.get(e.id);
    if (prior && prior.key === key) return prior.node;
    const node = el("div", { class: `tx-entry kind-${e.kind ?? "system"}`, "data-entry": e.id }, [renderEntry(e, ui, last, filesOf)]);
    rows.set(e.id, { key, node });
    return node;
  }

  /** Draws the window of newest rows, moving or replacing only the rows that changed. @param {number} added */
  function render(added) {
    const all = model.ordered();
    const last = model.lastMessageText();
    const window = all.slice(-shown);
    earlier.hidden = all.length <= shown && !model.truncated;
    const nodes = window.map((e) => rowOf(e, last));
    const keep = new Set(nodes);
    for (const child of [...list.children]) if (!keep.has(/** @type {HTMLElement} */ (child))) child.remove();
    nodes.forEach((node, i) => {
      if (list.children[i] !== node) list.insertBefore(node, list.children[i] ?? null);
    });
    for (const id of [...rows.keys()]) if (!model.entries.has(id)) rows.delete(id);
    notice.replaceChildren();
    if (!all.length) {
      notice.append(
        el("p", { class: failure ? "tx-empty error" : "tx-empty muted", text: failure ?? (loaded ? "No activity recorded yet." : "Loading transcript…") }),
      );
    }
    o.onEntries?.(model);
    if (following) requestAnimationFrame(toEnd);
    else if (added) {
      unseen += added;
      updateJump();
    }
  }

  /** Reads the stored entries after the cursor, page by page, until a page comes back short. */
  async function load() {
    if (loading) {
      again = true;
      return;
    }
    loading = true;
    let added = 0;
    let more = false;
    try {
      for (let pages = 0; !closed; pages++) {
        if (pages === 20) {
          // A very long backlog: draw what came, then go on reading.
          more = true;
          break;
        }
        const page = /** @type {any} */ (
          await app.api.call("GET", `/api/v1/jobs/${encodeURIComponent(stepId)}/transcript?after=${model.cursor}&limit=500`)
        );
        if (closed) return;
        const entries = Array.isArray(page?.entries) ? page.entries : [];
        const before = model.entries.size;
        model.applyPage(entries);
        added += Math.max(0, model.entries.size - before);
        if (entries.length < 500) break;
      }
      failure = null;
    } catch (e) {
      failure = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
      loaded = true;
    }
    if (closed) return;
    render(added);
    if ((again || more) && !closed) {
      again = false;
      void load();
    }
  }

  let deltaQueued = false;
  const unsubscribe = app.store.subscribe((what, id) => {
    if (closed) return;
    if (what === "delta" && id === stepId && !deltaQueued) {
      deltaQueued = true;
      requestAnimationFrame(() => {
        deltaQueued = false;
        if (closed) return;
        let added = 0;
        let stored = false;
        for (const d of app.store.takeDeltas(stepId)) {
          const isNew = !model.entries.has(d.item_id);
          const result = model.applyDelta(d.item_id, d.text);
          if (result === "grown" && isNew) added++;
          if (result === "stored") stored = true;
        }
        render(added);
        // A stored entry grew: read it again (at most once a second) rather than guess what it already holds.
        if (stored && !reread) {
          reread = setTimeout(() => {
            reread = null;
            if (!closed) void load();
          }, 1000);
        }
      });
    }
    // A step that changed, or lost deltas, is read again from the stored entries.
    if ((what === "step" && id === stepId) || what === "delta.resync") void load();
  });

  render(0);
  void load();
  return {
    el: root,
    model,
    reload: load,
    destroy() {
      closed = true;
      if (reread) clearTimeout(reread);
      unsubscribe();
      unwatch();
      fileCache.release();
    },
  };
}

/** The transcript area registers nothing of its own: the card page opens transcripts. @param {import("../../app.js").App} app */
export function register(app) {
  void app;
}
