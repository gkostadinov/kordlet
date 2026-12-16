// What a card asks of the screen on the phone (COMPUTER-USE-REQUEST-01): the card screen's Computer use section and
// editor, an app approval's three decisions in the inbox, and a machine's allow-list editor. The words, validation and
// requests are the web app's (`web/core/computer-use-request.js`); this adds what the phone does with them. Every
// mutation goes through a keyed sender, so a retry after a lost answer repeats the same Idempotency-Key.

import {
  allowList,
  appApprovalFacts,
  appDecisionChoices,
  appDecisionRequest,
  cardComputerUse,
  cardComputerUseRequest,
  createKeyedSender,
  draftBody,
  machineAppsChange,
  requestApprovalFacts,
  settleLines,
  type CardComputerUse,
  type Draft,
  type RequestBody,
} from "../../../../web/core/computer-use-request.js";

export {
  APPS_HINT,
  APPS_OFF_HINT,
  LEVEL_HINTS,
  REQUEST_LEVELS,
  SITES_HINT,
  SITES_OFF_HINT,
  cardComputerUse,
  draftBody,
  draftOf,
  draftWith,
  fieldsOf,
  sameAsInForce,
} from "../../../../web/core/computer-use-request.js";
export type { CardComputerUse, Draft, RequestBody };

/** What the phone sends with: the v2 client's `call`. */
export type Call = (method: string, path: string, o: { body: unknown; key: string }) => Promise<unknown>;
export type Sender = ReturnType<typeof createKeyedSender>;

/** A sender of the phone's mutations; `makeKey` gives a fresh Idempotency-Key. */
export function newSender(call: Call, makeKey: () => string): Sender {
  return createKeyedSender(call, makeKey);
}

/**
 * Saves a card's request: checked first (the error is the controller's sentence, nothing is sent), then posted to
 * `/api/v2/cards/<id>/computer-use`. Answers the card's computer use as the controller left it.
 */
export async function saveComputerUse(sender: Sender, cardId: string, draft: Draft): Promise<CardComputerUse> {
  const checked = draftBody(draft);
  if (!checked.ok) throw new Error(checked.error);
  const answer = await sender.send(cardComputerUseRequest(cardId, checked.body));
  return cardComputerUse(answer);
}

/** A machine's allow-list as the Machines tab shows it: the apps, what its agents settle, and whether it may be edited. */
export function allowListView(machine: unknown, owner: boolean) {
  const m = (machine ?? {}) as Record<string, unknown>;
  return {
    apps: allowList(m),
    settle: settleLines(m),
    editable: owner && machine !== undefined && m.status !== "pending" && m.status !== "revoked",
  };
}

/** Adds an app to a machine's allow-list or removes one; answers the list the controller now holds. */
export async function changeMachineApps(
  sender: Sender,
  id: string,
  name: string,
  current: string[],
  action: "add" | "remove",
  apps: string[],
): Promise<string[]> {
  const c = machineAppsChange(id, name, current, action, apps);
  if (!c.ok) throw new Error(c.error);
  const answer = (await sender.send(c.request)) as { apps?: unknown } | null;
  return Array.isArray(answer?.apps) ? answer.apps.filter((a): a is string => typeof a === "string") : current;
}

/** What an app approval in the inbox says and the decisions it offers, or null for any other approval. */
export function appApprovalItem(approval: unknown) {
  const facts = appApprovalFacts(approval);
  if (!facts) return null;
  return { facts, choices: appDecisionChoices(facts) };
}

/** What a computer-use request approval says in the inbox, or null for any other approval. */
export function requestApprovalItem(approval: unknown): { title: string; why: string; scope?: { level: string; apps: string[]; sites: string[] } } | null {
  const f = requestApprovalFacts(approval);
  if (!f) return null;
  return {
    title: `Computer use for ${f.title ? `“${f.title}”` : `card ${f.cardId}`}`,
    why: `${f.summary}${f.requestedBy ? ` · asked by ${f.requestedBy}` : ""}`,
    ...(f.level ? { scope: { level: f.label, apps: f.apps, sites: f.sites } } : {}),
  };
}

/** The request of an app decision from the phone. */
export function appDecision(workerId: string, approvalId: string, choice: "once" | "allow" | "decline") {
  return appDecisionRequest(workerId, approvalId, choice, "mobile");
}
