// The landing trains (BUILD_PLAN P10-03): per target (a repository and branch, as the controller names it), the open
// entries in queue order with the one in its critical section marked, then the latest finished ones
// (`GET /api/v2/landing/<target>`). The targets the owner looked at are remembered on this device.

import { el, load, region, save } from "../shell/index.js";

const TARGETS = "kordlet.landing.targets";

/** The words of an entry's state. @param {string} state */
export function stateText(state) {
  return (
    {
      queued: "Queued",
      integrating: "Integrating",
      testing: "Testing",
      ready: "Ready to land",
      pushing: "Pushing",
      pr_open: "Pull request open",
      waiting_checks: "Waiting for checks",
      merging: "Merging",
      proving: "Proving",
      landed: "Landed",
      conflict: "Conflict, with the lead session",
      parked: "Parked",
      ejected: "Ejected",
    }[state] ?? state
  );
}

/** @param {any} entry */
function entryRow(entry) {
  return el("li", { class: `landing-entry state-${entry.state}${entry.critical ? " critical" : ""}`, "data-card": entry.card_id }, [
    el("strong", { text: entry.card_id }),
    el("span", { class: "muted", text: ` ${stateText(entry.state)}${entry.critical ? " · in its critical section" : ""}` }),
    ...(entry.park_reason ? [el("span", { class: "muted", text: ` · ${entry.park_reason}` })] : []),
  ]);
}

/** The train of one target as the route answers it. @param {any} train */
export function trainView(train) {
  const open = train?.open ?? [];
  const finished = train?.finished ?? [];
  return el("section", { class: "train", "data-target": String(train?.target ?? "") }, [
    el("h3", { text: String(train?.target ?? "") }),
    open.length ? el("ol", { class: "train-open" }, open.map(entryRow)) : el("p", { class: "muted", text: "Nothing waiting to land." }),
    ...(finished.length ? [el("h4", { text: "Recently finished" }), el("ul", { class: "train-finished" }, finished.map(entryRow))] : []),
  ]);
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "landing");
  if (!host) return;
  const form = el("form", { class: "landing-form" });
  const input = /** @type {HTMLInputElement} */ (el("input", { name: "target", "aria-label": "Target", placeholder: "owner/repo#branch" }));
  form.append(input, el("button", { type: "submit", class: "primary", text: "Show train" }));
  const list = el("div", { class: "trains" });
  host.append(el("h2", { text: "Landing" }), form, list);

  /** @returns {string[]} */
  const remembered = () => {
    try {
      const v = JSON.parse(load(TARGETS) ?? "[]");
      return Array.isArray(v) ? v.filter((t) => typeof t === "string").slice(0, 10) : [];
    } catch {
      return [];
    }
  };

  async function refresh() {
    const targets = remembered();
    const trains = await Promise.all(
      targets.map((t) => app.api.call("GET", `/api/v2/landing/${encodeURIComponent(t)}`).catch((e) => ({ target: t, error: e })))
    );
    list.replaceChildren(
      ...trains.map((t) =>
        /** @type {any} */ (t).error
          ? el("p", { class: "error", text: `${/** @type {any} */ (t).target}: ${String(/** @type {any} */ (t).error?.message ?? "unavailable")}` })
          : trainView(t),
      ),
    );
  }

  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const t = input.value.trim();
    if (!t) return;
    save(TARGETS, JSON.stringify([t, ...remembered().filter((x) => x !== t)].slice(0, 10)));
    input.value = "";
    void refresh();
  });
  // A card that moves may join or leave a train: read the trains again, at most once a second.
  let pending = false;
  app.store.subscribe((what) => {
    if (what !== "card" || pending || !remembered().length) return;
    pending = true;
    setTimeout(() => {
      pending = false;
      void refresh();
    }, 1000);
  });
  void refresh();
}
