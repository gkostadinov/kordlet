// The card page (BUILD_PLAN P10-03): one card with its run's steps, the live transcript of the chosen step, the
// changes of that checkpoint, where the card's time went, and steering with its delivery state. It opens from any
// element that names a card (`data-card`), from the address (`#card/<id>`), and from the command palette
// (Ctrl+K or Cmd+K), which finds cards by project and the areas of mission control.

import { newKey } from "../../core/protocol.js";
import { cardState, currentStep, laneName, profileLabel, stepLabel } from "../../core/model.js";
import { diffView } from "../diff/index.js";
import { AREAS, el, toast } from "../shell/index.js";
import { timeBar } from "../time/index.js";
import { createTranscript, deliveryText } from "../transcript/index.js";
import { waitingPanel } from "./waiting.js";
import { stepAttachmentsText } from "./attachments.js";
import { attachmentsPanel } from "./panel.js";
import { ACCEPT, MAX_STEER_FILES, attachIcon, cardUploader, createSteerFiles, pendingStrip, steerBody, uploadThenSteer } from "./steer-files.js";
import { evidencePanel } from "./evidence.js";
import { computerUsePanel } from "./computer-use.js";

/** @typedef {import("../../core/types").CardView} CardView */
/** @typedef {import("../../core/types").RunView} RunView */

/** The agents a card can be pinned to, by harness id. `omp` is an oh-my-pi agent (such as Swifty), whose approvals
 * happen in its own channel: Kordlet opens none for it and answers none on the owner's behalf. `paseo` is an agent
 * the owner's Paseo daemon runs, outside Kordlet's sandbox, and that stays in the Paseo app afterwards. */
export const AGENTS = /** @type {const} */ ([
  ["claude", "Claude Code"],
  ["codex", "Codex"],
  ["omp", "oh-my-pi agent (approvals in its own channel)"],
  ["paseo", "Paseo agent (runs in the Paseo daemon, unsandboxed)"],
]);

/** The card id in the address, if any. */
export function cardInHash(hash = globalThis.location?.hash ?? "") {
  const m = /^#card\/([A-Za-z0-9][A-Za-z0-9_.-]{0,95})$/.exec(hash);
  return m ? m[1] : null;
}

/**
 * The palette's choices for a query: areas, then cards grouped by project. Finished cards are left out unless the
 * query names them.
 * @param {CardView[]} cards @param {string} query
 * @returns {{kind: "area" | "card", id: string, label: string, group: string}[]}
 */
export function paletteItems(cards, query) {
  const q = query.trim().toLowerCase();
  const hit = (/** @type {string} */ text) => !q || text.toLowerCase().includes(q);
  /** @type {{kind: "area" | "card", id: string, label: string, group: string}[]} */
  const out = AREAS.filter(([, label]) => hit(label)).map(([id, label]) => ({ kind: "area", id, label: `Go to ${label}`, group: "Areas" }));
  const open = cards
    .filter((c) => (q ? hit(`${c.title} ${c.id} ${c.project}`) : cardState(c).tone !== "done" && c.lane !== "done"))
    .sort((a, b) => a.project.localeCompare(b.project) || (a.updated_at < b.updated_at ? 1 : -1));
  for (const c of open.slice(0, 50)) out.push({ kind: "card", id: c.id, label: c.title, group: c.project });
  return out;
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const root = app.root;
  if (!root) return;
  const page = el("section", { class: "card-page", "aria-label": "Card", hidden: "" });
  root.append(page);
  /** @type {null | (() => void)} */
  let closeCurrent = null;

  function route() {
    const id = cardInHash();
    closeCurrent?.();
    closeCurrent = null;
    if (!id) {
      page.hidden = true;
      page.replaceChildren();
      return;
    }
    page.hidden = false;
    closeCurrent = show(app, page, id);
  }

  /** @param {string} id */
  function open(id) {
    if (cardInHash() === id) route();
    else globalThis.location.hash = `card/${id}`;
  }

  root.addEventListener("click", (e) => {
    const target = /** @type {HTMLElement | null} */ (/** @type {HTMLElement} */ (e.target).closest?.("[data-card]"));
    if (!target || page.contains(target) || target.closest(".palette")) return;
    const id = target.getAttribute("data-card");
    if (id) open(id);
  });
  globalThis.addEventListener("hashchange", route);
  function closePage() {
    if (!cardInHash()) return;
    history.pushState(null, "", globalThis.location.pathname + globalThis.location.search);
    route();
  }
  globalThis.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || page.hidden || root.querySelector(".palette:not([hidden])")) return;
    // Escape never throws away guidance being typed.
    const t = /** @type {HTMLElement | null} */ (e.target);
    if (t && /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName) && /** @type {HTMLInputElement} */ (t).value) return;
    closePage();
  });
  palette(app, open, closePage);
  route();
}

/**
 * Fills the page with card `id`; answers the function that closes it.
 * @param {import("../../app.js").App} app @param {HTMLElement} page @param {string} id
 */
function show(app, page, id) {
  let closed = false;
  /** @type {ReturnType<typeof createTranscript> | null} */
  let transcript = null;
  /** @type {string | null} */
  let stepId = null;
  /** @type {RunView | null} */
  let run = null;

  const title = el("h2", { class: "card-title", text: "Loading…" });
  const meta = el("p", { class: "card-meta" });
  const close = el("button", { type: "button", class: "close", "aria-label": "Close card", text: "×" });
  const steps = el("ol", { class: "steps", "aria-label": "Steps" });
  const tabs = el("div", { class: "tabs", role: "tablist" });
  const panes = el("div", { class: "panes" });
  const evidence = evidencePanel(app);
  const evidencePane = el("div", { class: "pane", "data-pane": "evidence", hidden: "" }, [evidence.el]);
  const txPane = el("div", { class: "pane", "data-pane": "transcript" });
  const diffPane = el("div", { class: "pane", "data-pane": "changes", hidden: "" });
  const timePane = el("div", { class: "pane", "data-pane": "time", hidden: "" });
  panes.append(txPane, diffPane, timePane, evidencePane);
  for (const [name, label] of [
    ["transcript", "Transcript"],
    ["changes", "Changes"],
    ["time", "Time"],
    ["evidence", "Evidence"],
  ]) {
    const b = el("button", { type: "button", role: "tab", "data-tab": name, text: label });
    b.addEventListener("click", () => selectTab(name));
    tabs.append(b);
  }
  const atts = attachmentsPanel(app, id);
  const received = el("section", { class: "step-atts", "aria-label": "Attachments each step received", hidden: "" });
  const steer = steerForm(app, id);
  const agent = agentPicker(app, id);
  const waiting = waitingPanel(app, id);
  const computerUse = computerUsePanel(app, id);
  page.replaceChildren(el("header", { class: "card-head" }, [el("div", {}, [title, meta]), close]), waiting.el, agent, computerUse.el, atts.el, steps, received, tabs, panes, steer.el);
  close.addEventListener("click", () => {
    history.pushState(null, "", globalThis.location.pathname + globalThis.location.search);
    globalThis.dispatchEvent(new HashChangeEvent("hashchange"));
  });

  /** @param {string} name */
  function selectTab(name) {
    for (const b of tabs.querySelectorAll("[data-tab]")) b.setAttribute("aria-selected", String(b.getAttribute("data-tab") === name));
    for (const p of panes.querySelectorAll("[data-pane]")) /** @type {HTMLElement} */ (p).hidden = p.getAttribute("data-pane") !== name;
    if (name === "changes") renderChanges();
    if (name === "time" && !timePane.firstChild) timePane.append(timeBar(app, id));
  }

  /** What the Changes pane last drew, so it is redrawn only when the changes differ (an open file stays open). */
  let drawn = "";
  /** @param {import("../transcript/model.js").TranscriptModel | null} [model] */
  function renderChanges(model = transcript?.model ?? null) {
    if (diffPane.hidden) return;
    const entries = model ? model.ordered().filter((e) => e.files?.length || e.tool?.input) : [];
    const key = `${stepId}|${entries.map((e) => `${e.id}:${model?.signatures.get(e.id)}`).join(",")}`;
    if (key === drawn) return;
    drawn = key;
    diffPane.replaceChildren(model ? diffView(model.ordered()) : el("p", { class: "muted", text: "No step yet." }));
  }

  /** @param {CardView} card */
  function renderHead(card) {
    title.textContent = card.title;
    meta.textContent = `${card.project} · ${laneName(card.lane)} · ${cardState(card).text}`;
    atts.set(card);
    computerUse.set(card);
  }

  /** The files each step of the run received, from the step's own `attachments`. */
  function renderReceived() {
    const rows = (run?.steps ?? [])
      .map((s) => [s, stepAttachmentsText(s)])
      .filter(([, text]) => text)
      .map(([s, text]) => el("li", {}, [el("span", { class: "step-atts-step", text: stepLabel(/** @type {any} */ (s)) }), el("span", { class: "step-atts-files", text: String(text) })]));
    received.hidden = rows.length === 0;
    received.replaceChildren(...(rows.length ? [el("h3", { text: "Attachments the steps received" }), el("ul", {}, rows)] : []));
  }

  /** @param {string | null} next */
  function selectStep(next) {
    if (next === stepId) return;
    transcript?.destroy();
    transcript = null;
    stepId = next;
    for (const li of steps.querySelectorAll("[data-step]")) li.setAttribute("aria-current", String(li.getAttribute("data-step") === next));
    stepsDrawn = "";
    if (!next) {
      txPane.replaceChildren(el("p", { class: "muted", text: "Nothing has run on this card yet." }));
      steer.setStep(null);
      return;
    }
    transcript = createTranscript(app, next, { cardId: id, onEntries: (m) => renderChanges(m) });
    txPane.replaceChildren(transcript.el);
    const step = run?.steps.find((s) => s.id === next);
    steer.setStep(step && step.status === "running" ? step : null);
  }

  /** The step buttons last drawn, so an unrelated event never rebuilds them (and a focused one keeps focus). */
  let stepsDrawn = "";
  function renderSteps() {
    const list = run?.steps ?? [];
    renderReceived();
    const key = `${stepId}|${list.map((s) => `${s.id}:${s.status}:${s.attempt}:${profileLabel(s)}`).join(",")}`;
    if (key === stepsDrawn) return;
    stepsDrawn = key;
    steps.replaceChildren(
      ...list.map((s) => {
        const profile = profileLabel(s);
        const text = profile ? `${stepLabel(s)} · ${profile}` : stepLabel(s);
        const b = el("button", { type: "button", "data-step": s.id, text, "aria-current": String(s.id === stepId) });
        b.addEventListener("click", () => selectStep(s.id));
        return el("li", {}, [b]);
      }),
    );
    const now = currentStep(list);
    // Follow the run onto its next step unless the reader chose an older one.
    if (!stepId || (now && list.find((s) => s.id === stepId)?.status !== "running" && now.status === "running")) selectStep(now?.id ?? null);
    else {
      const step = list.find((s) => s.id === stepId);
      steer.setStep(step && step.status === "running" ? step : null);
    }
  }

  async function loadRun() {
    try {
      const page = await app.api.cardRuns(id);
      if (closed) return;
      run = page.items[0] ?? null;
      if (run) app.store.runs.set(run.id, run);
      renderSteps();
      if (run) void evidence.load(run.id);
      if (!run) selectStep(null);
    } catch (e) {
      if (!closed) toast(app, e instanceof Error ? e.message : String(e), "error");
    }
  }

  void (async () => {
    try {
      const card = app.store.cards.get(id) ?? (await app.api.getCard(id));
      if (closed) return;
      renderHead(card);
    } catch (e) {
      title.textContent = "This card could not be opened";
      meta.textContent = e instanceof Error ? e.message : String(e);
      return;
    }
    await loadRun();
  })();
  selectTab("transcript");

  const unsubscribe = app.store.subscribe((what, changed) => {
    if (closed) return;
    if (what === "card" && changed === id) {
      const card = app.store.cards.get(id);
      if (card) renderHead(card);
      if (card?.run_id && card.run_id !== run?.id) void loadRun();
      void waiting.refresh();
    }
    if (what === "run" && changed === run?.id) {
      run = app.store.runs.get(changed) ?? run;
      renderSteps();
      if (run) void evidence.load(run.id);
    }
    if (what === "step" && run && changed) {
      const r = app.store.runs.get(run.id);
      if (r && r.steps.some((s) => s.id === changed)) {
        run = r;
        renderSteps();
        void evidence.load(run.id);
      }
    }
  });
  return () => {
    closed = true;
    unsubscribe();
    waiting.close();
    computerUse.destroy();
    atts.destroy();
    evidence.destroy();
    transcript?.destroy();
  };
}

/**
 * The agent a card is pinned to: the owner chooses it; the project's allowed agents decide what is accepted.
 * @param {import("../../app.js").App} app @param {string} cardId
 */
function agentPicker(app, cardId) {
  const select = /** @type {HTMLSelectElement} */ (el("select", { name: "agent", "aria-label": "Agent" }));
  for (const [harness, label] of AGENTS) select.append(el("option", { value: harness, text: label }));
  const status = el("span", { class: "muted agent-status", role: "status" });
  const box = el("label", { class: "agent" }, [el("span", { text: "Agent " }), select, status]);
  let current = "";
  select.setAttribute("disabled", "");
  void (async () => {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", `/api/v1/cards/${encodeURIComponent(cardId)}`));
      current = String(answer?.card?.assignee?.harness ?? answer?.assignee?.harness ?? "");
      if (current && !AGENTS.some(([h]) => h === current)) select.append(el("option", { value: current, text: current }));
      select.value = current;
      select.removeAttribute("disabled");
    } catch (e) {
      status.textContent = e instanceof Error ? e.message : String(e);
    }
  })();
  select.addEventListener("change", async () => {
    const wanted = select.value;
    select.setAttribute("disabled", "");
    status.textContent = "Saving…";
    try {
      await app.api.call("POST", `/api/v1/cards/${encodeURIComponent(cardId)}`, { body: { assignee: { harness: wanted } } });
      current = wanted;
      status.textContent = "Saved; the next step runs on this agent.";
    } catch (e) {
      select.value = current;
      status.textContent = e instanceof Error ? e.message : String(e);
      toast(app, status.textContent, "error");
    } finally {
      select.removeAttribute("disabled");
    }
  });
  return box;
}

/**
 * Steering for the running step of a card: queue, interrupt or redirect, each message shown with its delivery. A
 * failed send keeps its idempotency key, so "Retry" never steers twice.
 * @param {import("../../app.js").App} app @param {string} cardId
 */
function steerForm(app, cardId) {
  const form = el("form", { class: "steer", "aria-label": "Steer the agent" });
  const text = /** @type {HTMLTextAreaElement} */ (el("textarea", { name: "text", "aria-label": "Guidance", placeholder: "Guide the agent…" }));
  const mode = /** @type {HTMLSelectElement} */ (el("select", { name: "mode", "aria-label": "How" }));
  for (const [v, label] of [
    ["queue", "At its next step"],
    ["interrupt", "Interrupt now"],
    ["redirect", "Redirect"],
  ]) mode.append(el("option", { value: v, text: label }));
  const send = el("button", { type: "submit", class: "primary", text: "Send" });
  const why = el("p", { class: "muted steer-why" });
  const sent = el("ul", { class: "steers", "aria-label": "Guidance sent" });
  const pending = createSteerFiles();
  const picker = /** @type {HTMLInputElement} */ (el("input", { type: "file", class: "att-input", accept: ACCEPT, multiple: "", tabindex: "-1", "aria-hidden": "true" }));
  const attach = el("button", { type: "button", class: "att-attach steer-attach", "aria-label": `Attach files to this guidance (up to ${MAX_STEER_FILES})` }, [attachIcon(), el("span", { text: "Attach" })]);
  const alerts = el("div", { class: "att-alerts", role: "alert" });
  const strip = el("div", { class: "steer-strip" });
  form.append(text, mode, send, el("div", { class: "steer-tools" }, [attach, picker]), alerts, strip, why, sent);
  let running = false;

  function drawStrip() {
    strip.replaceChildren(...(pending.items.length ? [pendingStrip(pending.items, (item) => {
      pending.remove(item);
      alerts.replaceChildren();
      drawStrip();
    })] : []));
  }
  /** @param {File[]} files @param {{pasted?: boolean}} [o] */
  function addFiles(files, o) {
    if (!running || !files.length) return;
    const { problems } = pending.add(files, o);
    alerts.replaceChildren(...problems.map((m) => el("p", { class: "att-problem", text: m })));
    drawStrip();
  }
  attach.addEventListener("click", () => picker.click());
  picker.addEventListener("change", () => {
    addFiles([...(picker.files ?? [])]);
    picker.value = "";
  });
  text.addEventListener("paste", (e) => {
    const files = [...(e.clipboardData?.files ?? [])];
    if (!files.length) return;
    e.preventDefault();
    addFiles(files, { pasted: true });
  });
  form.addEventListener("dragover", (e) => {
    if (e.dataTransfer?.types?.includes("Files")) {
      e.preventDefault();
      form.classList.add("is-dragover");
    }
  });
  form.addEventListener("dragleave", () => form.classList.remove("is-dragover"));
  form.addEventListener("drop", (e) => {
    form.classList.remove("is-dragover");
    if (!e.dataTransfer?.files?.length) return;
    e.preventDefault();
    addFiles([...e.dataTransfer.files]);
  });

  const upload = cardUploader(cardId);
  /** @param {{text: string, mode: string, key: string, files: import("./steer-files.js").SteerFile[]}} m */
  async function deliver(m, row = el("li", { class: "steer-row" })) {
    const names = m.files.length ? el("span", { class: "steer-files-note", text: ` (${m.files.map((f) => f.name).join(", ")})` }) : null;
    row.replaceChildren(el("span", { class: "steer-text", text: m.text }), ...(names ? [names] : []), el("span", { class: "steer-state", "data-delivery": "sending", text: deliveryText("sending", m.mode) }));
    if (!row.parentElement) sent.prepend(row);
    try {
      const view = await uploadThenSteer({
        files: m.files,
        upload,
        steer: (ids) => app.api.steer(cardId, /** @type {any} */ (steerBody(m.text, m.mode, ids)), m.key),
      });
      const state = /** @type {HTMLElement} */ (row.querySelector(".steer-state"));
      state.setAttribute("data-delivery", view.delivery);
      state.textContent = deliveryText(view.delivery, m.mode) + (view.reason ? ` — ${view.reason}` : "");
    } catch (e) {
      const state = /** @type {HTMLElement} */ (row.querySelector(".steer-state"));
      state.setAttribute("data-delivery", "failed");
      state.textContent = `${deliveryText("failed")} — ${e instanceof Error ? e.message : String(e)}`;
      const retry = el("button", { type: "button", class: "link", text: "Retry" });
      retry.addEventListener("click", () => void deliver(m, row));
      row.append(retry);
    }
  }

  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const t = text.value.trim();
    if (!t) return;
    text.value = "";
    alerts.replaceChildren();
    const files = pending.take();
    drawStrip();
    for (const f of files) if (f.previewUrl) URL.revokeObjectURL(f.previewUrl);
    void deliver({ text: t, mode: mode.value, key: newKey(), files });
  });

  return {
    el: form,
    /** @param {import("../../core/types").StepView | null} step */
    setStep(step) {
      const off = !step;
      running = !off;
      for (const c of [text, mode, send, attach]) c.toggleAttribute("disabled", off);
      why.textContent = off ? "Nothing is running on this card that can take guidance." : `Guidance goes to ${stepLabel(step)}.`;
    },
  };
}

/**
 * The command palette: Ctrl+K or Cmd+K finds an area or a card; Enter opens it. It handles only the keys typed in
 * it, and closes when focus leaves it.
 * @param {import("../../app.js").App} app @param {(id: string) => void} openCard @param {() => void} closeCard
 */
function palette(app, openCard, closeCard) {
  const root = app.root;
  if (!root) return;
  const input = /** @type {HTMLInputElement} */ (
    el("input", {
      "aria-label": "Find a card or an area",
      placeholder: "Find a card or an area…",
      role: "combobox",
      "aria-expanded": "true",
      "aria-controls": "palette-list",
      "aria-autocomplete": "list",
    })
  );
  const list = el("ul", { class: "palette-list", role: "listbox", id: "palette-list" });
  const box = el("div", { class: "palette", role: "dialog", "aria-modal": "true", "aria-label": "Command palette", hidden: "" }, [input, list]);
  root.append(box);
  let active = 0;
  /** @type {ReturnType<typeof paletteItems>} */
  let items = [];
  /** @type {Element | null} */
  let before = null;

  function render() {
    items = paletteItems([...app.store.cards.values()], input.value);
    active = Math.min(active, Math.max(0, items.length - 1));
    /** @type {HTMLElement[]} */
    const rows = [];
    let group = "";
    items.forEach((item, i) => {
      if (item.group !== group) {
        group = item.group;
        rows.push(el("li", { class: "palette-group", role: "presentation", text: group }));
      }
      const row = el("li", {
        role: "option",
        id: `palette-option-${i}`,
        "data-kind": item.kind,
        "data-id": item.id,
        "aria-selected": String(i === active),
        text: item.label,
      });
      row.addEventListener("mousedown", (e) => e.preventDefault());
      row.addEventListener("click", () => choose(i));
      rows.push(row);
    });
    list.replaceChildren(...rows);
    if (items.length) input.setAttribute("aria-activedescendant", `palette-option-${active}`);
    else input.removeAttribute("aria-activedescendant");
    list.querySelector('[aria-selected="true"]')?.scrollIntoView?.({ block: "nearest" });
  }

  /** @param {number} i */
  function choose(i) {
    const item = items[i];
    hide(false);
    if (!item) return;
    if (item.kind === "area") {
      closeCard();
      app.store.emit("go", item.id);
    } else openCard(item.id);
  }

  /** @param {boolean} restore */
  function hide(restore) {
    if (box.hidden) return;
    box.hidden = true;
    input.value = "";
    if (restore) /** @type {HTMLElement | null} */ (before)?.focus?.();
  }

  globalThis.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      before = document.activeElement;
      box.hidden = false;
      active = 0;
      render();
      input.focus();
    }
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      hide(true);
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      active = Math.min(active + 1, items.length - 1);
      render();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      active = Math.max(active - 1, 0);
      render();
    } else if (e.key === "Enter") {
      e.preventDefault();
      choose(active);
    }
  });
  box.addEventListener("focusout", (e) => {
    if (!box.contains(/** @type {Node | null} */ (e.relatedTarget))) hide(false);
  });
  input.addEventListener("input", () => {
    active = 0;
    render();
  });
}
