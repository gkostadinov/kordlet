// The board (BUILD_PLAN P10-02): the lanes with their cards, kept current by patches from the stream (never a board
// refetch), and a form for a new card whose draft survives a reload. Lanes come from the workflow: v1's for code
// changes, and a template's own for a card on another workflow template. A card held as a likely duplicate (`PlanDedupe`)
// shows in the held lane, with the duplicate check's evidence and the owner's one action, "Start anyway".

import { boardRows, cardState, heldEvidence, laneCards, laneName } from "../../core/model.js";
import { el, load, region, save, toast } from "../shell/index.js";

const DRAFT = "kordlet.draft.card";

/** @param {import("../../app.js").App} app @param {import("../../core/types").CardView} card */
function cardNode(app, card) {
  const state = cardState(card);
  const held = heldEvidence(card);
  const node = el("li", { class: `card tone-${held ? "needs-you" : state.tone}`, "data-card": card.id }, [
    el("strong", { class: "card-title", text: card.title }),
    el("span", { class: "card-meta", text: `${card.project} · ${held ? "Possible duplicate" : state.text}` }),
  ]);
  if (held) {
    // The evidence, then the one owner action; the other is deleting the card.
    const evidence = el("ul", { class: "held-evidence" }, [
      ...held.overlaps.map((o) => el("li", { text: `Overlaps ${o}` })),
      ...held.searched.map((s) => el("li", { text: `Searched: ${s}` })),
      el("li", { text: `Checked at ${held.head}` }),
    ]);
    const start = el("button", { type: "button", class: "primary", text: "Start anyway" });
    start.addEventListener("click", async () => {
      start.setAttribute("disabled", "");
      try {
        await app.api.moveCard(card.id, "plan");
        toast(app, "Started");
      } catch (err) {
        toast(app, err instanceof Error ? err.message : String(err), "error");
      } finally {
        start.removeAttribute("disabled");
      }
    });
    node.append(evidence, start);
  }
  return node;
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "board");
  if (!host) return;
  const draft = (() => {
    try {
      return JSON.parse(load(DRAFT) ?? "{}");
    } catch {
      return {};
    }
  })();
  const form = el("form", { class: "new-card" });
  /** @param {string} name @param {string} label @param {string} tag */
  const field = (name, label, tag = "input") => {
    const input = /** @type {HTMLInputElement} */ (el(tag, { name, "aria-label": label, placeholder: label }));
    input.value = typeof draft[name] === "string" ? draft[name] : "";
    input.addEventListener("input", () => {
      draft[name] = input.value;
      save(DRAFT, JSON.stringify(draft));
    });
    return input;
  };
  const project = field("project", "Project");
  const title = field("title", "Title");
  const description = field("description", "What should be done?", "textarea");
  const create = el("button", { type: "submit", class: "primary", text: "New card" });
  form.append(project, title, description, create);
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    create.setAttribute("disabled", "");
    try {
      await app.api.createCard({
        project: project.value.trim(),
        title: title.value.trim(),
        description: description.value.trim(),
      });
      title.value = "";
      description.value = "";
      draft.title = "";
      draft.description = "";
      save(DRAFT, JSON.stringify(draft));
      toast(app, "Card created");
    } catch (err) {
      toast(app, err instanceof Error ? err.message : String(err), "error");
    } finally {
      create.removeAttribute("disabled");
    }
  });

  // One row of lanes per workflow in use: v1's lanes, then each template's own (`WorkflowTemplates`), so a card on a
  // template is never off the board.
  const rows = el("div", { class: "board-rows" });
  host.append(form, rows);

  /**
   * The rows built so far, by template: a row's lanes are rebuilt only when its list of lanes changes, so a patch keeps
   * the row's scroll position. @type {Map<string, {node: HTMLElement, lanes: string, lists: Map<string, HTMLElement>}>}
   */
  const built = new Map();
  /** @param {{template: string | null, label: string, lanes: string[]}} row */
  function rowNode(row) {
    const key = row.template ?? "code-change";
    const have = built.get(key);
    if (have && have.lanes === row.lanes.join(" ")) return have;
    const lanes = el("div", { class: "lanes", "data-template": key });
    /** @type {Map<string, HTMLElement>} */
    const lists = new Map();
    for (const lane of row.lanes) {
      const list = el("ul", { class: "lane-cards", "data-lane": lane });
      lists.set(lane, list);
      lanes.append(el("section", { class: "lane", "data-lane": lane }, [el("h3", { text: laneName(lane) }), list]));
    }
    const node = el("section", { class: "board-row", "data-template": key }, [el("h2", { class: "board-row-title", text: row.label }), lanes]);
    const fresh = { node, lanes: row.lanes.join(" "), lists };
    built.set(key, fresh);
    return fresh;
  }

  let queued = false;
  function render() {
    queued = false;
    const cards = [...app.store.cards.values()];
    const all = boardRows(cards);
    const nodes = all.map((row) => {
      const r = rowNode(row);
      for (const [lane, list] of r.lists) {
        const inLane = laneCards(cards, row.template, lane);
        list.replaceChildren(...inLane.map((card) => cardNode(app, card)));
        // The held lane shows only while it holds a card.
        if (lane === "held") list.parentElement?.toggleAttribute("hidden", inLane.length === 0);
      }
      // A row's title shows only while there is more than one row.
      r.node.querySelector(".board-row-title")?.toggleAttribute("hidden", all.length === 1);
      return r.node;
    });
    for (const key of [...built.keys()]) {
      if (!all.some((row) => (row.template ?? "code-change") === key)) built.delete(key);
    }
    if (nodes.length !== rows.children.length || nodes.some((n, i) => rows.children[i] !== n)) rows.replaceChildren(...nodes);
  }
  app.store.subscribe((what) => {
    if ((what === "board" || what === "card") && !queued) {
      queued = true;
      requestAnimationFrame(render);
    }
  });
  render();
}
