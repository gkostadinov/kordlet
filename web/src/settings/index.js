// Settings (BUILD_PLAN P10-04): the standing grants the owner gave (P8-01), each with what it allows, where, how
// often and until when, how often it was used, and a way to end it (`GET /api/v2/grants`,
// `POST /api/v2/grants/<id>/revoke`). A grant never reaches tier 3: those always ask.

import { el, region, toast } from "../shell/index.js";

/** @typedef {import("../../app.js").App} App */

/** The state of a grant in words. @param {any} g */
export function grantState(g) {
  if (g?.revoked) return "Revoked";
  if (g?.active) return "Active";
  return "Expired";
}

/** What a grant allows, in one line. @param {any} g */
export function grantText(g) {
  const effects = (g?.effect_types ?? []).join(", ") || "nothing";
  const targets = (g?.targets ?? []).join(", ") || "no target";
  const rate = Number(g?.rate) > 0 && Number(g?.window_s) > 0 ? `, at most ${g.rate} per ${windowText(Number(g.window_s))}` : "";
  return `${effects} on ${targets} up to ${g?.tier_ceiling ?? "T?"}${rate}`;
}

/** A window of seconds in words. @param {number} s */
export function windowText(s) {
  if (s % 86400 === 0) return s === 86400 ? "day" : `${s / 86400} days`;
  if (s % 3600 === 0) return s === 3600 ? "hour" : `${s / 3600} hours`;
  if (s % 60 === 0) return s === 60 ? "minute" : `${s / 60} minutes`;
  return `${s} seconds`;
}

/** The uses and expiry line of a grant. @param {any} g */
export function usesText(g) {
  const uses = Number(g?.uses ?? 0);
  const used = uses === 1 ? "Used once" : uses === 0 ? "Never used" : `Used ${uses} times`;
  return g?.expires_at ? `${used} · ${g.revoked ? "was valid" : "valid"} until ${g.expires_at}` : used;
}

/** Active grants first, then the rest, newest expiry first within each. @param {any[]} grants */
export function sortGrants(grants) {
  const rank = (/** @type {any} */ g) => (grantState(g) === "Active" ? 0 : 1);
  return [...grants].sort((a, b) => rank(a) - rank(b) || String(b.expires_at ?? "").localeCompare(String(a.expires_at ?? "")));
}

/** @param {App} app */
export function register(app) {
  const host = region(app, "settings");
  if (!host) return;
  const list = el("ul", { class: "grants", "aria-label": "Standing grants" });
  host.append(
    el("h2", { text: "Settings" }),
    el("h3", { text: "Standing grants" }),
    el("p", { class: "muted", text: "What Kordlet may do without asking you each time. Tier 3 and above always ask." }),
    list,
  );

  /** @param {any} g */
  function row(g) {
    const state = grantState(g);
    const kids = [
      el("header", {}, [
        el("span", { class: "grant-what", text: grantText(g) }),
        el("span", { class: state === "Active" ? "pill ok" : "pill", text: state }),
      ]),
      el("p", { class: "muted", text: usesText(g) }),
    ];
    if (state === "Active") {
      const button = el("button", { type: "button", class: "danger", text: "Revoke" });
      button.addEventListener("click", async () => {
        button.setAttribute("disabled", "");
        try {
          await app.api.call("POST", `/api/v2/grants/${encodeURIComponent(String(g.id))}/revoke`, { body: { channel: "web" } });
          toast(app, "Grant revoked.");
          await refresh();
        } catch (e) {
          button.removeAttribute("disabled");
          toast(app, e instanceof Error ? e.message : String(e), "error");
        }
      });
      kids.push(button);
    }
    return el("li", { class: "grant", "data-grant": String(g.id) }, kids);
  }

  async function refresh() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/grants"));
      const grants = sortGrants(answer?.grants ?? []);
      list.replaceChildren(...(grants.length ? grants.map(row) : [el("li", { class: "muted", text: "No standing grants." })]));
    } catch (e) {
      list.replaceChildren(el("li", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }

  void refresh();
}
