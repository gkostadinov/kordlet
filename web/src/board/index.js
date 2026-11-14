// The board (BUILD_PLAN P10-02): the lanes with their cards, kept current by patches from the stream (never a board
// refetch), and a form for a new card whose draft survives a reload.

import { LANES, cardState, laneName } from "../../core/model.js";
import { el, load, region, save, toast } from "../shell/index.js";

const DRAFT = "kordlet.draft.card";

/** @param {import("../../core/types").CardView} card */
function cardNode(card) {
  const state = cardState(card);
  return el("li", { class: `card tone-${state.tone}`, "data-card": card.id }, [
    el("strong", { class: "card-title", text: card.title }),
    el("span", { class: "card-meta", text: `${card.project} · ${state.text}` }),
  ]);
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

  const lanes = el("div", { class: "lanes" });
  /** @type {Map<string, HTMLElement>} */
  const lists = new Map();
  for (const lane of LANES) {
    const list = el("ul", { class: "lane-cards", "data-lane": lane });
    lists.set(lane, list);
    lanes.append(el("section", { class: "lane" }, [el("h3", { text: laneName(lane) }), list]));
  }
  host.append(form, lanes);

  let queued = false;
  function render() {
    queued = false;
    for (const lane of LANES) lists.get(lane)?.replaceChildren(...app.store.lane(lane).map(cardNode));
  }
  app.store.subscribe((what) => {
    if ((what === "board" || what === "card") && !queued) {
      queued = true;
      requestAnimationFrame(render);
    }
  });
  render();
}
