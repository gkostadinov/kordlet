// The Computer use area of the card page (COMPUTER-USE-REQUEST-01): what the card asks of the screen (None, Browser or
// Desktop, with its apps and sites), whether that is in force or waits for the owner (with who asked and a link to the
// approval), the app approvals of its steps (app, machine, state), why a step waits (no machine and agent covers it,
// an app waits for approval or was declined, an agent cannot approve a listed app or site ahead of time) and what the
// sessions were refused ("Declined site example.org in the implement step"), with a way to add that to the card or
// to the machine's allow-list. The owner changes the request here: Save sends `POST /api/v2/cards/<id>/computer-use`
// with an Idempotency-Key kept across a retry. The words and requests are in `core/computer-use-request.js`.

import { newKey } from "../../core/protocol.js";
import {
  APPS_HINT,
  APPS_OFF_HINT,
  LEVEL_HINTS,
  REQUEST_LEVELS,
  SITES_HINT,
  SITES_OFF_HINT,
  cardComputerUse,
  cardComputerUseRequest,
  createKeyedSender,
  draftBody,
  draftOf,
  draftWith,
  fieldsOf,
  machineAppsChange,
  sameAsInForce,
} from "../../core/computer-use-request.js";
import { el, toast } from "../shell/index.js";

/** @typedef {import("../../core/computer-use-request.js").CardComputerUse} CardComputerUse */
/** @typedef {import("../../core/computer-use-request.js").Draft} Draft */

/** The pill class of a state. @param {string} state */
const tone = (state) => (state === "in_force" ? "pill ok" : state === "pending" ? "pill warn" : "pill");

/** A link to an approval's own page. @param {string} href @param {string} text @param {string} [label] */
const approvalLink = (href, text, label) => el("a", { class: "cu-approval-link", href, text, ...(label ? { "aria-label": label } : {}) });

/**
 * The read-only part: the request in force, the one waiting, the wait, the app approvals and the notes.
 * @param {CardComputerUse} v
 * @param {{onAddToCard: ((note: {kind: "app" | "site", name: string}) => void) | null, onAllow: ((workerId: string, machine: string, app: string) => Promise<void>) | null}} acts
 */
export function computerUseFacts(v, acts) {
  /** @type {HTMLElement[]} */
  const out = [];
  out.push(
    el("p", { class: "cu-request", "data-level": v.request?.level ?? "none" }, [
      el("span", { class: "cu-request-text", text: v.request ? v.request.summary : "No computer use" }),
      ...(v.request ? [el("span", { class: "muted cu-request-by", text: ` · ${v.request.byText}` })] : []),
    ]),
  );
  if (v.pending) {
    out.push(
      el("div", { class: "cu-box cu-pending", "data-cu": "pending" }, [
        el("p", { class: "cu-box-title", text: "A request waits for your approval" }),
        el("p", { text: v.pending.text }),
        ...(v.pending.href ? [el("p", {}, [approvalLink(v.pending.href, "Open the approval")])] : []),
      ]),
    );
  }
  if (v.waiting) {
    const w = v.waiting;
    out.push(
      el("div", { class: "cu-box cu-waiting", role: "status", "data-cu": `waiting-${w.reason}` }, [
        el("p", { class: "cu-box-title", text: w.stage ? `The ${w.stage} step waits` : "A step waits" }),
        el("p", { class: "cu-wait-message", text: w.message }),
        ...(w.missing.length
          ? [el("ul", { class: "cu-missing", "aria-label": "What each machine lacks" }, w.missing.map((m) => el("li", { "data-worker": m.workerId, text: m.text })))]
          : []),
        el("p", { class: "muted cu-hint", text: w.hint }),
      ]),
    );
  }
  if (v.appApprovals.length) {
    out.push(
      el("h4", { text: "Apps on each machine" }),
      el(
        "ul",
        { class: "cu-apps" },
        v.appApprovals.map((a) =>
          el("li", { class: "cu-app", "data-state": a.state }, [
            el("span", { class: "cu-app-name", text: a.app }),
            el("span", { class: "muted", text: `on ${a.machine}` }),
            el("span", { class: a.state === "approved" ? "pill ok" : a.state === "declined" ? "pill warn" : "pill", text: a.stateText }),
            ...(a.href ? [approvalLink(a.href, "Decide", `Decide ${a.app} on ${a.machine}`)] : []),
          ]),
        ),
      ),
    );
  }
  if (v.notes.length) {
    out.push(
      el("h4", { text: "Refused during a session" }),
      el(
        "ul",
        { class: "cu-notes" },
        v.notes.map((n) => {
          /** @type {HTMLElement[]} */
          const buttons = [];
          if (n.canAddToCard && acts.onAddToCard) {
            const add = el("button", { type: "button", class: "link", text: "Add to the card", "aria-label": `Add ${n.name} to the card` });
            add.addEventListener("click", () => acts.onAddToCard?.({ kind: n.kind, name: n.name }));
            buttons.push(add);
          }
          if (n.kind === "app" && n.workerId && acts.onAllow) {
            const allow = el("button", { type: "button", class: "link", text: `Allow on ${n.machine}`, "aria-label": `Allow ${n.name} on ${n.machine}` });
            allow.addEventListener("click", async () => {
              allow.setAttribute("disabled", "");
              try {
                await acts.onAllow?.(n.workerId, n.machine, n.name);
              } finally {
                allow.removeAttribute("disabled");
              }
            });
            buttons.push(allow);
          }
          return el("li", { class: "cu-note", "data-kind": n.kind }, [
            el("span", { class: "cu-note-text", text: n.text }),
            ...(n.where ? [el("span", { class: "muted", text: ` ${n.where}` })] : []),
            ...(buttons.length ? [el("span", { class: "cu-note-actions" }, buttons)] : []),
          ]);
        }),
      ),
    );
  }
  return out;
}

/**
 * The editor: the level, the apps (Desktop only) and the sites (Browser and Desktop), checked as they are typed, and
 * Save. `onSave` sends the body; what the controller refuses is said under the editor.
 * @param {Draft} start @param {CardComputerUse} v @param {(body: import("../../core/computer-use-request.js").RequestBody) => Promise<void>} onSave
 * @param {() => void} onCancel @param {string} cardId
 */
export function computerUseEditor(start, v, onSave, onCancel, cardId) {
  /** @type {Draft} */
  let draft = { ...start };
  const name = `cu-level-${cardId}`;
  const radios = REQUEST_LEVELS.map((l) => {
    const input = /** @type {HTMLInputElement} */ (el("input", { type: "radio", name, value: l.value }));
    input.checked = draft.level === l.value;
    input.addEventListener("change", () => {
      if (input.checked) update({ level: l.value });
    });
    return el("label", { class: "cu-level-choice" }, [input, el("span", { text: l.label })]);
  });
  const levelHint = el("p", { class: "muted cu-field-hint" });
  const apps = /** @type {HTMLTextAreaElement} */ (el("textarea", { class: "cu-apps-input", rows: "3", "aria-label": "Apps" }));
  apps.value = draft.apps;
  const appsHint = el("p", { class: "muted cu-field-hint" });
  const appsError = el("p", { class: "error cu-field-error", role: "alert" });
  const sites = /** @type {HTMLTextAreaElement} */ (el("textarea", { class: "cu-sites-input", rows: "3", "aria-label": "Sites" }));
  sites.value = draft.sites;
  const sitesHint = el("p", { class: "muted cu-field-hint" });
  const sitesError = el("p", { class: "error cu-field-error", role: "alert" });
  const said = el("p", { class: "error cu-said", role: "alert" });
  const save = el("button", { type: "submit", class: "primary", text: "Save" });
  const cancel = el("button", { type: "button", text: "Cancel" });
  const status = el("span", { class: "muted", role: "status" });
  apps.addEventListener("input", () => update({ apps: apps.value }));
  sites.addEventListener("input", () => update({ sites: sites.value }));
  cancel.addEventListener("click", onCancel);

  /** @param {Partial<Draft>} change */
  function update(change) {
    draft = { ...draft, ...change };
    draw();
  }
  function draw() {
    const f = fieldsOf(draft.level);
    levelHint.textContent = LEVEL_HINTS[draft.level];
    apps.toggleAttribute("disabled", !f.apps);
    sites.toggleAttribute("disabled", !f.sites);
    // A field that is off shows no example, so it never reads as holding apps or sites.
    apps.setAttribute("placeholder", f.apps ? "Safari\ncom.apple.Notes" : "");
    sites.setAttribute("placeholder", f.sites ? "https://example.com\n*.example.com" : "");
    appsHint.textContent = f.apps ? APPS_HINT : APPS_OFF_HINT;
    sitesHint.textContent = f.sites ? SITES_HINT : SITES_OFF_HINT;
    const checked = draftBody(draft);
    appsError.textContent = !checked.ok && checked.field === "apps" ? checked.error : "";
    sitesError.textContent = !checked.ok && checked.field === "sites" ? checked.error : "";
    apps.setAttribute("aria-invalid", String(!checked.ok && checked.field === "apps"));
    sites.setAttribute("aria-invalid", String(!checked.ok && checked.field === "sites"));
    const unchanged = checked.ok && sameAsInForce(checked.body, v) && !v.pending;
    save.toggleAttribute("disabled", !checked.ok || unchanged);
    status.textContent = unchanged ? "Nothing to save." : "";
  }

  const form = el("form", { class: "cu-editor", "aria-label": "Change computer use" }, [
    el("fieldset", { class: "cu-levels" }, [el("legend", { text: "Level" }), ...radios]),
    levelHint,
    el("label", { class: "cu-field" }, [el("span", { text: "Apps" }), apps]),
    appsHint,
    appsError,
    el("label", { class: "cu-field" }, [el("span", { text: "Sites" }), sites]),
    sitesHint,
    sitesError,
    el("div", { class: "cu-editor-actions" }, [save, cancel, status]),
    said,
  ]);
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    const checked = draftBody(draft);
    if (!checked.ok) {
      draw();
      return;
    }
    save.setAttribute("disabled", "");
    said.textContent = "";
    status.textContent = "Saving…";
    try {
      await onSave(checked.body);
    } catch (err) {
      said.textContent = err instanceof Error ? err.message : String(err);
      status.textContent = "";
      save.removeAttribute("disabled");
    }
  });
  draw();
  return form;
}

/**
 * The Computer use area of card `cardId`. `set` shows a card as the controller has it (the CardView of the store, or
 * the answer to a save).
 * @param {import("../../app.js").App} app @param {string} cardId
 */
export function computerUsePanel(app, cardId) {
  const sender = createKeyedSender((method, path, o) => app.api.call(method, path, o), newKey);
  const pill = el("span", { class: "pill cu-state" });
  const change = el("button", { type: "button", class: "cu-change", text: "Change" });
  const body = el("div", { class: "cu-body" });
  const box = el("section", { class: "cu", "aria-label": "Computer use", "data-cu-state": "none" }, [
    el("div", { class: "cu-head" }, [el("h3", { text: "Computer use" }), pill, change]),
    body,
  ]);
  /** @type {CardComputerUse} */
  let view = cardComputerUse(null);
  /** @type {Draft | null} the editor's draft while it is open */
  let editing = null;
  let editorKey = 0;
  let destroyed = false;

  change.addEventListener("click", () => {
    editing = editing ? null : draftOf(view);
    editorKey++;
    draw();
  });

  /** @param {{kind: "app" | "site", name: string}} note */
  function addToCard(note) {
    editing = draftWith(editing ?? draftOf(view), note);
    editorKey++;
    draw();
    /** @type {HTMLElement | null} */ (box.querySelector(note.kind === "app" ? ".cu-apps-input" : ".cu-sites-input"))?.focus();
  }

  /** @param {string} workerId @param {string} machine @param {string} name */
  async function allow(workerId, machine, name) {
    const c = machineAppsChange(workerId, machine, [], "add", [name]);
    if (!c.ok) {
      toast(app, c.error, "error");
      return;
    }
    try {
      await sender.send(c.request);
      toast(app, `${name} is allowed on ${machine}`);
    } catch (e) {
      toast(app, e instanceof Error ? e.message : String(e), "error");
    }
  }

  /** @param {import("../../core/computer-use-request.js").RequestBody} req */
  async function save(req) {
    const answer = await sender.send(cardComputerUseRequest(cardId, req));
    if (destroyed) return;
    editing = null;
    if (answer && typeof answer === "object" && "computer_use" in answer) view = cardComputerUse(answer);
    toast(app, req.level === "none" ? "This card no longer asks for computer use" : "Computer use saved");
    draw();
  }

  /** The editor drawn for `editorKey`, so a card update while typing keeps what is typed. */
  /** @type {{key: number, node: HTMLElement} | null} */
  let editor = null;
  function draw() {
    box.setAttribute("data-cu-state", view.state);
    pill.className = `${tone(view.state)} cu-state`;
    pill.textContent = view.stateLabel;
    change.textContent = editing ? "Close" : "Change";
    change.setAttribute("aria-expanded", String(Boolean(editing)));
    const facts = computerUseFacts(view, { onAddToCard: addToCard, onAllow: allow });
    if (editing) {
      if (!editor || editor.key !== editorKey) {
        editor = {
          key: editorKey,
          node: computerUseEditor(editing, view, save, () => {
            editing = null;
            draw();
          }, cardId),
        };
      }
      body.replaceChildren(...facts, editor.node);
    } else {
      editor = null;
      body.replaceChildren(...facts);
    }
  }
  draw();

  return {
    el: box,
    /** @param {any} card */
    set(card) {
      view = cardComputerUse(card);
      draw();
    },
    /** Opens the editor (for the fixture capture and the keyboard). */
    edit() {
      if (!editing) change.click();
    },
    destroy() {
      destroyed = true;
    },
  };
}
