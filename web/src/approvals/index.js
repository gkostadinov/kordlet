// Approvals (BUILD_PLAN P10-04): what waits for the owner's decision, with everything needed to decide it — the
// target, the preview (a diff or the list of commands), the blast radius and the hash of the exact payload — and the
// decision itself. Tier 3 and 4 are accepted only with a passkey assertion bound to that payload hash (the
// ceremony's challenge is derived from it on the controller); a decline needs no passkey. `approve.html` shows one
// approval on its own page, which the mobile app opens in a browser sheet.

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

/** A preview as lines: a diff keeps its signs, a command list one command per line. @param {string} preview */
export function previewLines(preview) {
  return String(preview ?? "")
    .replace(/\r\n/g, "\n")
    .split("\n")
    .map((text) => ({ text, cls: text.startsWith("+") && !text.startsWith("+++") ? "add" : text.startsWith("-") && !text.startsWith("---") ? "del" : "" }));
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
 * One approval with its decision buttons.
 * @param {App} app @param {any} a the approval as the route answers it @param {() => void} done
 * @param {string} [channel]
 */
export function approvalView(app, a, done, channel = "web") {
  const passkey = needsPasskey(a.tier);
  const pre = el("pre", { class: "tx-pre tx-diff approval-preview", tabindex: "0" });
  for (const line of previewLines(a.preview)) pre.append(el("span", { class: line.cls, text: line.text }), "\n");
  const approve = el("button", { type: "button", class: "primary", text: passkey ? "Approve with a passkey" : "Approve" });
  const decline = el("button", { type: "button", text: "Decline" });
  const status = el("p", { class: "approval-status", role: "status" });
  /** @param {() => Promise<unknown>} act @param {string} words */
  const run = async (act, words) => {
    for (const b of [approve, decline]) b.setAttribute("disabled", "");
    status.textContent = "";
    try {
      await act();
      status.textContent = words;
      toast(app, words);
      done();
    } catch (e) {
      for (const b of [approve, decline]) b.removeAttribute("disabled");
      status.textContent = e instanceof Error ? e.message : String(e);
      status.classList.add("error");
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
  const facts = el("dl", { class: "approval-facts" }, [
    el("dt", { text: "Target" }),
    el("dd", { class: "mono", text: (a.targets ?? []).join(", ") || "Not stated" }),
    el("dt", { text: "Blast radius" }),
    el("dd", { text: radiusText(a.blast_radius) }),
    el("dt", { text: "Asked by" }),
    el("dd", { text: a.requested_by || "Not stated" }),
    el("dt", { text: "Payload hash" }),
    el("dd", { class: "mono hash", title: a.payload_sha256, text: a.payload_sha256 }),
    el("dt", { text: "Expires" }),
    el("dd", { text: a.expires_at ? new Date(a.expires_at).toLocaleString() : "Not stated" }),
  ]);
  return el("article", { class: `approval tier-${a.tier}`, "data-approval": a.id }, [
    el("header", {}, [el("h3", { text: a.subject || a.kind }), el("span", { class: "tier", text: `${a.tier} · ${a.kind}` })]),
    facts,
    pre,
    el("p", {
      class: "muted",
      text: passkey
        ? "Your passkey signs exactly this payload: a change to it needs a new approval."
        : "Approving accepts exactly this payload.",
    }),
    el("div", { class: "actions" }, [approve, decline]),
    status,
  ]);
}

/** @param {App} app */
export function register(app) {
  const host = region(app, "approvals");
  if (!host) return;
  const list = el("div", { class: "approvals" });
  host.append(el("h2", { text: "Approvals" }), list);
  let pending = false;
  async function refresh() {
    pending = false;
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/approvals"));
      const items = Array.isArray(answer?.approvals) ? answer.approvals : [];
      list.replaceChildren(
        ...(items.length ? items.map((/** @type {any} */ a) => approvalView(app, a, schedule)) : [el("p", { class: "muted", text: "Nothing waits for your decision." })]),
      );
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
