// The idea of a committed plan (docs/v2/ideas.md), read-only: its branch, status, how many of its cards landed, the
// finish card and the pull request with its checks. The owner changes it from the hub or the phone.

import { el } from "../shell/index.js";

/** @param {string} status */
export function ideaStatusText(status) {
  return (
    /** @type {Record<string, string>} */ ({
      active: "Cards in progress",
      finishing: "Testing the whole branch",
      pr_open: "Pull request open",
      merged: "Merged",
      needs_owner: "Needs you",
      closed: "Closed",
    })[status] ?? status
  );
}

/** @param {any} pr */
export function checksText(pr) {
  const checks = typeof pr?.checks === "string" ? pr.checks : (pr?.checks?.state ?? pr?.checks?.status ?? "");
  return (
    /** @type {Record<string, string>} */ ({ passed: "checks passed", success: "checks passed", pending: "checks running", failed: "checks failing", failure: "checks failing" })[checks] ??
    (checks ? `checks ${checks}` : "")
  );
}

/**
 * What the idea view says. A card has landed when it is in Done; dropped cards are not counted.
 * @param {any} idea @param {Map<string, any>} cards
 */
export function ideaView(idea, cards) {
  if (!idea || typeof idea !== "object") return null;
  const dropped = new Set(Array.isArray(idea.dropped_card_ids) ? idea.dropped_card_ids : []);
  const counted = (Array.isArray(idea.card_ids) ? idea.card_ids : []).filter((/** @type {string} */ id) => !dropped.has(id));
  const landed = counted.filter((/** @type {string} */ id) => {
    const card = cards.get(id);
    return card?.lane === "done" || card?.status === "completed";
  }).length;
  const finish = idea.finish_card_id ? cards.get(idea.finish_card_id) : null;
  return {
    branch: String(idea.branch ?? ""),
    target: String(idea.target_branch ?? ""),
    status: ideaStatusText(String(idea.status ?? "")),
    progress: `${landed} of ${counted.length} cards landed${dropped.size ? ` · ${dropped.size} dropped` : ""}`,
    finish: idea.finish_card_id ? { id: String(idea.finish_card_id), title: String(finish?.title ?? "Finish card") } : null,
    pr: idea.pr?.url ? { url: String(idea.pr.url), text: `Pull request #${idea.pr.number ?? ""}`, checks: checksText(idea.pr) } : null,
  };
}

/** The idea block of a brainstorm's header; `null` for a draft with no idea. @param {any} idea @param {Map<string, any>} cards */
export function renderIdea(idea, cards) {
  const view = ideaView(idea, cards);
  if (!view) return null;
  const pr = view.pr
    ? el("span", {}, [
        el("a", { href: view.pr.url, target: "_blank", rel: "noopener noreferrer", text: view.pr.text }),
        ...(view.pr.checks ? [el("span", { text: ` · ${view.pr.checks}` })] : []),
      ])
    : null;
  return el("div", { class: "bs-idea", role: "group", "aria-label": "Idea" }, [
    el("span", { class: "bs-idea-status", text: view.status }),
    el("code", { class: "bs-idea-branch", text: view.target ? `${view.branch} → ${view.target}` : view.branch }),
    el("span", { class: "bs-idea-progress", text: view.progress }),
    ...(view.finish ? [el("a", { href: `#card/${view.finish.id}`, "data-card": view.finish.id, text: view.finish.title })] : []),
    ...(pr ? [pr] : []),
  ]);
}
