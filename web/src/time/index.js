// "Where the time went" for one card (BUILD_PLAN P10-03): the card's wall-clock split into the time ledger's span
// kinds, as one stacked bar with a legend (`GET /api/v2/time?card=`).

import { el } from "../shell/index.js";

/** The span kinds in the order the bar shows them, with their words and colour token. */
export const KINDS = /** @type {const} */ ([
  ["executing.agent", "Agent working", "--running"],
  ["executing.command", "Commands", "--accent"],
  ["setup", "Setup", "--queued"],
  ["queued", "Queued", "--muted"],
  ["landing", "Landing", "--success"],
  ["recovering", "Recovering", "--failed"],
  ["waiting.external", "Waiting on others", "--attention"],
  ["waiting.owner", "Waiting for you", "--attention"],
  ["controller", "Controller", "--border-strong"],
  ["unattributed", "Unaccounted", "--border"],
]);

/** A duration in words: `45s`, `12m`, `3h 05m`, `2d 4h`. @param {number} s */
export function duration(s) {
  const n = Math.max(0, Math.round(s));
  if (n < 60) return `${n}s`;
  if (n < 3600) return `${Math.round(n / 60)}m`;
  if (n < 86_400) return `${Math.floor(n / 3600)}h ${String(Math.floor((n % 3600) / 60)).padStart(2, "0")}m`;
  return `${Math.floor(n / 86_400)}d ${Math.floor((n % 86_400) / 3600)}h`;
}

/**
 * The segments of the bar: each kind with time, its share of the wall-clock, in the bar's order.
 * @param {Record<string, number>} totals seconds per kind
 */
export function segments(totals) {
  const sum = Object.values(totals).reduce((a, b) => a + (Number(b) || 0), 0);
  return KINDS.filter(([kind]) => (totals[kind] ?? 0) > 0).map(([kind, label, color]) => ({
    kind,
    label,
    color,
    seconds: totals[kind],
    share: sum ? totals[kind] / sum : 0,
  }));
}

/**
 * The bar of a card, filled when its ledger arrives.
 * @param {import("../../app.js").App} app @param {string} cardId
 */
export function timeBar(app, cardId) {
  const box = el("section", { class: "time", "aria-label": "Where the time went" }, [
    el("h3", { text: "Where the time went" }),
    el("p", { class: "muted", text: "Loading…" }),
  ]);
  void (async () => {
    try {
      const ledger = /** @type {any} */ (await app.api.call("GET", `/api/v2/time?card=${encodeURIComponent(cardId)}`));
      const parts = segments(ledger?.totals ?? {});
      const bar = el("div", { class: "time-bar", role: "img", "aria-label": parts.map((p) => `${p.label} ${duration(p.seconds)}`).join(", ") });
      for (const p of parts) {
        const seg = el("span", { class: "time-seg", "data-kind": p.kind, title: `${p.label}: ${duration(p.seconds)}` });
        seg.style.flexGrow = String(Math.max(p.share, 0.01));
        seg.style.background = `var(${p.color})`;
        bar.append(seg);
      }
      const legend = el(
        "ul",
        { class: "time-legend" },
        parts.map((p) => el("li", { "data-kind": p.kind }, [el("span", { class: "swatch" }), `${p.label} ${duration(p.seconds)}`])),
      );
      for (const [i, li] of [...legend.children].entries()) {
        /** @type {HTMLElement} */ (li.firstElementChild).style.background = `var(${parts[i].color})`;
      }
      box.replaceChildren(
        el("h3", { text: `Where the time went · ${duration(ledger?.wall_clock_s ?? 0)}` }),
        parts.length ? bar : el("p", { class: "muted", text: "No time recorded yet." }),
        legend,
      );
    } catch (e) {
      box.replaceChildren(el("h3", { text: "Where the time went" }), el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  })();
  return box;
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  void app;
}
