// Memory (BUILD_PLAN P10-04): search what Kordlet knows, with each fact's trust and scope; the disputes waiting for
// the owner to settle; and the notes sessions left for consolidation (`/api/v2/memory/*`). A controller without a
// memory store says so.

import { el, region } from "../shell/index.js";

/** The words of a trust class. @param {string} trust */
export function trustText(trust) {
  return (
    { owner_stated: "You said", verified: "Verified", model_inferred: "Inferred", untrusted_source: "Unverified source" }[trust] ??
    trust
  );
}

/** @param {any} f */
function factRow(f) {
  return el("li", { class: `fact trust-${f.trust}`, "data-fact": f.id }, [
    el("p", { class: "fact-statement", text: f.statement }),
    el("p", { class: "muted", text: `${trustText(f.trust)} · ${f.scope} · ${f.subject}` }),
  ]);
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "memory");
  if (!host) return;
  const form = el("form", { class: "memory-search", role: "search" });
  const q = /** @type {HTMLInputElement} */ (el("input", { name: "q", "aria-label": "Search memory", placeholder: "What do we know about…" }));
  form.append(q, el("button", { type: "submit", class: "primary", text: "Search" }));
  const results = el("ul", { class: "facts", "aria-label": "Facts found" });
  const disputes = el("div", { class: "disputes" });
  const notes = el("ul", { class: "notes", "aria-label": "Notes waiting for consolidation" });
  host.append(
    el("h2", { text: "Memory" }),
    form,
    results,
    el("h3", { text: "Disputes" }),
    disputes,
    el("h3", { text: "Notes from sessions" }),
    notes,
  );

  /** @param {unknown} e */
  const failure = (e) => el("p", { class: "error", text: e instanceof Error ? e.message : String(e) });

  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    const text = q.value.trim();
    if (!text) return;
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", `/api/v2/memory/search?q=${encodeURIComponent(text)}`));
      const items = answer?.items ?? [];
      results.replaceChildren(
        ...(items.length ? items.map((/** @type {any} */ h) => factRow(h.fact)) : [el("li", { class: "muted", text: "Nothing known about that yet." })]),
      );
    } catch (err) {
      results.replaceChildren(el("li", {}, [failure(err)]));
    }
  });

  async function refresh() {
    try {
      const [d, n] = /** @type {any[]} */ (
        await Promise.all([app.api.call("GET", "/api/v2/memory/disputes"), app.api.call("GET", "/api/v2/memory/notes?limit=50")])
      );
      const pairs = d?.items ?? [];
      disputes.replaceChildren(
        ...(pairs.length
          ? pairs.map((/** @type {any} */ p) =>
              el("div", { class: "dispute" }, [el("p", { text: "These two facts contradict each other:" }), el("ul", { class: "facts" }, p.facts.map(factRow))]),
            )
          : [el("p", { class: "muted", text: "No disputes." })]),
      );
      const items = n?.items ?? [];
      notes.replaceChildren(
        ...(items.length
          ? items.map((/** @type {any} */ x) =>
              el("li", { class: "note", "data-note": x.id }, [
                el("p", { text: x.text }),
                el("p", { class: "muted", text: `${x.subject} · ${x.scope} · ${x.author}` }),
              ]),
            )
          : [el("li", { class: "muted", text: "No notes." })]),
      );
    } catch (e) {
      disputes.replaceChildren(failure(e));
      notes.replaceChildren();
    }
  }
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "memory") void refresh();
  });
}
