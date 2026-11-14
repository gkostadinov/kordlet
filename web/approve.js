// The page of one approval (BUILD_PLAN P10-04): `approve.html?id=<approval>&channel=web|mobile`. The mobile app
// opens it in a browser sheet for a tier 3 approval, so the passkey assertion runs where WebAuthn is available.

import { ApiError, createClient } from "./core/protocol.js";
import { Store } from "./core/store.js";
import { approvalView } from "./src/approvals/index.js";
import { el, signIn } from "./src/shell/index.js";

const root = document.getElementById("approve");
const params = new URLSearchParams(location.search);
const id = params.get("id") ?? "";
// The channel is a label for the record, not an authority: the decision is the owner's session's either way.
const channel = params.get("channel") === "mobile" ? "mobile" : "web";
/** @type {import("./app.js").App} */
const app = { api: createClient(), store: new Store(), root, start: async () => {}, stop: () => {} };

async function show() {
  if (!root) return;
  if (!/^[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}$/.test(id)) {
    root.replaceChildren(el("p", { class: "error", text: "This link names no approval." }));
    root.setAttribute("data-state", "invalid");
    return;
  }
  try {
    const a = /** @type {any} */ (await app.api.call("GET", `/api/v2/approvals/${encodeURIComponent(id)}`));
    if (a.status !== "pending") {
      root.replaceChildren(el("h1", { text: a.subject || a.kind }), el("p", { class: "muted", text: `This approval is ${a.status}.` }));
      root.setAttribute("data-state", "decided");
      return;
    }
    const view = approvalView(
      app,
      a,
      () => {
        if (view.hasAttribute("data-decided")) root.setAttribute("data-state", "decided");
      },
      channel,
    );
    root.replaceChildren(el("h1", { text: "Approval" }), el("div", { class: "toasts", "aria-live": "polite" }), view);
    root.setAttribute("data-state", "ready");
  } catch (e) {
    if (e instanceof ApiError && (e.status === 401 || e.status === 403)) {
      // Opened in a browser that has no session yet (the phone's browser sheet): sign in here, then show it.
      const button = el("button", { type: "button", class: "primary", text: "Sign in with a passkey" });
      const why = el("p", { class: "error", role: "alert", text: "" });
      button.addEventListener("click", async () => {
        why.textContent = "";
        try {
          await signIn();
          await show();
        } catch (err) {
          why.textContent = err instanceof Error ? err.message : String(err);
        }
      });
      root.replaceChildren(el("h1", { text: "Approval" }), el("p", { text: "Sign in to see what you are asked to approve." }), button, why);
      root.setAttribute("data-state", "signed-out");
      return;
    }
    root.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    root.setAttribute("data-state", "error");
  }
}
void show();
