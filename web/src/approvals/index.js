// Approvals (BUILD_PLAN P10-04): what waits for the owner's decision, with everything needed to decide it — the
// target, the preview (a diff or the list of commands), the blast radius and the hash of the exact payload — and the
// decision itself. Tier 3 and 4 are accepted only with a passkey assertion bound to that payload hash (the
// ceremony's challenge is derived from it on the controller); a decline needs no passkey. `approve.html` shows one
// approval on its own page, which the mobile app opens in a browser sheet.

import { newKey } from "../../core/protocol.js";
import {
  EFFECT_OF_KIND,
  appApprovalFacts,
  appDecisionChoices,
  appDecisionRequest,
  createKeyedSender,
  requestApprovalFacts,
} from "../../core/computer-use-request.js";
import { credentialJSON, el, region, requestOptions, toast } from "../shell/index.js";

/** @typedef {import("../../app.js").App} App */

/** Whether an approval of `tier` is accepted only with a passkey. @param {string} tier */
export function needsPasskey(tier) {
  return tier === "T3" || tier === "T4";
}

/** The words of a blast radius. @param {string} radius */
export function radiusText(radius) {
  return (
    {
      project: "The project",
      env: "One environment",
      vm: "One virtual machine",
      host: "A whole host machine",
    }[radius] ??
    (radius || "Not stated")
  );
}

/**
 * The requester's note in a preview, apart from what the controller derived. The controller writes
 * `<tier> <kind> on <targets>` and then, if the requester added one, `\nRequester's note: <note>`. Targets come from
 * the requester too and may hold a line break, so the note is taken only when the preview starts with exactly what
 * the controller would derive from the approval's own fields; anything else is all the requester's.
 * @param {any} a the approval
 * @returns {{derived: string | null, note: string}}
 */
export function splitPreview(a) {
  const preview = String(a?.preview ?? "");
  // A computer-use approval's line is derived from its effect type (`computer_use.app`), not its kind
  // (COMPUTER-USE-REQUEST-01); either must match exactly.
  for (const kind of [a?.kind, EFFECT_OF_KIND[String(a?.kind)]].filter(Boolean)) {
    const derived = `${a?.tier} ${kind} on ${(a?.targets ?? []).join(", ")}`;
    if (preview === derived) return { derived, note: "" };
    const marker = `${derived}\nRequester's note: `;
    if (preview.startsWith(marker)) return { derived, note: preview.slice(marker.length) };
  }
  return { derived: null, note: preview };
}

/**
 * Accepts approval `id` with a passkey: begin, assert, complete.
 * @param {App} app @param {string} id @param {string} channel
 */
export async function approveWithPasskey(app, id, channel = "web") {
  const path = `/api/v2/approvals/${encodeURIComponent(id)}/passkey`;
  const begin = /** @type {any} */ (await app.api.call("POST", `${path}/begin`, { body: {} }));
  const credential = await navigator.credentials.get({ publicKey: requestOptions(begin.publicKey) });
  if (!credential) throw new Error("No passkey was provided.");
  return app.api.call("POST", `${path}/complete`, {
    body: { challenge_id: begin.challenge_id, credential: credentialJSON(credential), channel },
  });
}

/**
 * Disables `buttons` for a decision in flight and answers how to put them back as they were: a button that was
 * disabled before (Approve on an expired approval) stays disabled.
 * @param {Pick<Element, "hasAttribute" | "setAttribute" | "removeAttribute">[]} buttons
 * @returns {() => void}
 */
export function holdButtons(buttons) {
  const enabled = buttons.filter((b) => !b.hasAttribute("disabled"));
  for (const b of buttons) b.setAttribute("disabled", "");
  return () => {
    for (const b of enabled) b.removeAttribute("disabled");
  };
}

/**
 * One approval with its decision buttons.
 * @param {App} app @param {any} a the approval as the route answers it @param {() => void} done
 * @param {string} [channel]
 */
export function approvalView(app, a, done, channel = "web") {
  const passkey = needsPasskey(a.tier);
  const { note } = splitPreview(a);
  // The requester's words, whole and plainly labelled: never coloured as a diff, never cut off.
  const pre = el("pre", { class: "tx-pre approval-note", tabindex: "0", role: "region", "aria-label": "The requester's note, in their words" });
  pre.textContent = note;
  const approve = el("button", { type: "button", class: "primary", text: passkey ? "Approve with a passkey" : "Approve" });
  const decline = el("button", { type: "button", text: "Decline" });
  const status = el("p", { class: "approval-status", role: "status" });
  // An app approval (COMPUTER-USE-REQUEST-01) is decided on its machine's route, with three choices.
  const appFacts = appApprovalFacts(a);
  const reqFacts = requestApprovalFacts(a);
  const sender = createKeyedSender((method, path, o) => app.api.call(method, path, o), newKey);
  const appButtons = appFacts
    ? appDecisionChoices(appFacts).map((c) =>
        el("button", { type: "button", class: c.id === "once" ? "primary" : "", "data-choice": c.id, text: c.label }),
      )
    : [];
  const buttons = appFacts ? appButtons : [approve, decline];
  /** @param {() => Promise<unknown>} act @param {string} words */
  const run = async (act, words) => {
    const release = holdButtons(buttons);
    status.textContent = "";
    status.classList.remove("error");
    view.setAttribute("data-busy", "");
    try {
      await act();
      status.textContent = words;
      view.setAttribute("data-decided", words);
      toast(app, words);
    } catch (e) {
      release();
      status.textContent = e instanceof Error ? e.message : String(e);
      status.classList.add("error");
    } finally {
      view.removeAttribute("data-busy");
      done();
    }
  };
  approve.addEventListener("click", () =>
    void run(
      () =>
        passkey
          ? approveWithPasskey(app, a.id, channel)
          : app.api.call("POST", `/api/v2/approvals/${encodeURIComponent(a.id)}/decide`, { body: { accepted: true, channel } }),
      "Approved",
    ),
  );
  decline.addEventListener("click", () =>
    void run(
      () => app.api.call("POST", `/api/v2/approvals/${encodeURIComponent(a.id)}/decide`, { body: { accepted: false, channel } }),
      "Declined",
    ),
  );
  if (appFacts) {
    const words = { once: "Approved once", allow: `Approved and allowed on ${appFacts.machine}`, decline: "Declined" };
    for (const b of appButtons) {
      const choice = /** @type {"once" | "allow" | "decline"} */ (b.getAttribute("data-choice"));
      b.addEventListener("click", () => void run(() => sender.send(appDecisionRequest(appFacts.workerId, a.id, choice, channel === "mobile" ? "mobile" : "web")), words[choice]));
    }
  }
  const expired = Boolean(a.expires_at) && Date.parse(a.expires_at) <= Date.now();
  if (expired) {
    approve.setAttribute("disabled", "");
    for (const b of appButtons) if (b.getAttribute("data-choice") !== "decline") b.setAttribute("disabled", "");
    status.textContent = "This approval has expired.";
  }
  /** What a computer-use approval is about, first among the facts. @type {HTMLElement[]} */
  const about = [];
  const cardId = appFacts?.cardId || reqFacts?.cardId || "";
  if (cardId) {
    const title = appFacts?.title || reqFacts?.title || cardId;
    about.push(el("dt", { text: "Card" }), el("dd", {}, [el("a", { class: "approval-card", href: `/app/#card/${encodeURIComponent(cardId)}`, "data-card": cardId, text: title })]));
  }
  if (appFacts) {
    about.push(el("dt", { text: "Machine" }), el("dd", { class: "approval-machine", text: appFacts.machine }));
    about.push(el("dt", { text: "App" }), el("dd", { class: "approval-app", text: appFacts.app }));
  }
  if (reqFacts?.level) {
    about.push(el("dt", { text: "Level" }), el("dd", { class: "approval-level", text: reqFacts.label }));
    for (const [label, entries] of /** @type {[string, string[]][]} */ ([["Apps", reqFacts.apps], ["Sites", reqFacts.sites]])) {
      about.push(el("dt", { text: label }), el("dd", {}, entries.length
        ? [el("ul", { "aria-label": label }, entries.map((entry) => el("li", { text: entry })))]
        : [el("span", { text: "None" })]));
    }
  }
  // What the controller knows comes first; what the requester wrote is labelled as theirs.
  const facts = el("dl", { class: "approval-facts" }, [
    ...about,
    el("dt", { text: "Action" }),
    el("dd", { class: "approval-action", text: `${a.tier} · ${a.kind}` }),
    el("dt", { text: "Targets" }),
    el("dd", {}, [el("ul", { class: "mono approval-targets" }, (a.targets ?? []).map((/** @type {string} */ t) => el("li", { text: t })))]),
    el("dt", { text: "Blast radius" }),
    el("dd", { class: "approval-radius", text: radiusText(a.blast_radius) }),
    el("dt", { text: "Requester's title" }),
    el("dd", { text: a.subject || "None" }),
    el("dt", { text: "Asked by" }),
    el("dd", { text: a.requested_by || "Not stated" }),
    el("dt", { text: "Payload hash" }),
    el("dd", { class: "mono hash", title: a.payload_sha256, text: a.payload_sha256 }),
    el("dt", { text: "Expires" }),
    el("dd", { text: a.expires_at ? new Date(a.expires_at).toLocaleString() : "Not stated" }),
  ]);
  const heading = appFacts
    ? `Computer use: ${appFacts.app} on ${appFacts.machine}`
    : reqFacts
      ? `Computer use for ${reqFacts.title ? `“${reqFacts.title}”` : `card ${reqFacts.cardId}`}`
      : `${a.tier} ${a.kind} on ${(a.targets ?? []).length} target${(a.targets ?? []).length === 1 ? "" : "s"}`;
  const view = el("article", { class: `approval tier-${a.tier}`, "data-approval": a.id, "data-kind": String(a.kind ?? "") }, [
    el("header", {}, [el("h3", { text: heading })]),
    facts,
    ...(note ? [el("p", { class: "approval-note-label", text: "Requester's note (their words, not checked):" }), pre] : []),
    el("p", {
      class: "muted",
      text: appFacts
        ? `Approve once lets this card use ${appFacts.app} on ${appFacts.machine}. Approve and allow also adds ${appFacts.app} to the apps ${appFacts.machine} allows for every card. Decline sends the step to another machine.`
        : passkey
          ? "Your passkey signs exactly this payload: a change to it needs a new approval."
          : "Approving accepts exactly this payload.",
    }),
    el("div", { class: "actions" }, buttons),
    status,
  ]);
  return view;
}

/** @param {App} app */
export function register(app) {
  const host = region(app, "approvals");
  if (!host) return;
  const list = el("div", { class: "approvals" });
  host.append(el("h2", { text: "Approvals" }), list);
  let pending = false;
  /** The view of each approval and the state it was drawn for; an unchanged one is never redrawn. */
  /** @type {Map<string, {key: string, node: HTMLElement}>} */
  const views = new Map();
  async function refresh() {
    pending = false;
    // A decision in flight keeps its view: refresh once it is over.
    if (list.querySelector("[data-busy]")) {
      schedule();
      return;
    }
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/approvals"));
      const items = Array.isArray(answer?.approvals) ? answer.approvals : [];
      if (list.querySelector("[data-busy]")) {
        schedule();
        return;
      }
      /** @type {HTMLElement[]} */
      const nodes = items.map((/** @type {any} */ a) => {
        const key = JSON.stringify(a);
        const prior = views.get(a.id);
        if (prior && prior.key === key) return prior.node;
        const node = approvalView(app, a, schedule);
        views.set(a.id, { key, node });
        return node;
      });
      const ids = new Set(items.map((/** @type {any} */ a) => a.id));
      for (const id of [...views.keys()]) if (!ids.has(id)) views.delete(id);
      if (!nodes.length) {
        list.replaceChildren(el("p", { class: "muted", text: "Nothing waits for your decision." }));
        return;
      }
      for (const child of [...list.children]) if (!nodes.includes(/** @type {HTMLElement} */ (child))) child.remove();
      nodes.forEach((node, i) => {
        if (list.children[i] !== node) list.insertBefore(node, list.children[i] ?? null);
      });
    } catch (e) {
      list.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  function schedule() {
    if (pending) return;
    pending = true;
    setTimeout(() => void refresh(), 300);
  }
  app.store.subscribe((what, id) => {
    if (what === "approval" || (what === "area" && id === "approvals")) schedule();
  });
  void refresh();
}
