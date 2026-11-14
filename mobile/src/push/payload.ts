// Push notifications carry no content (BUILD_PLAN P10-05): the payload names only what changed and its id, and the
// app reads the rest from the controller after the owner opens it. Anything else in a payload is ignored, so a
// relay that sees the notification learns nothing about the work.

/** Where a notification leads. */
export type PushTarget =
  | { screen: "inbox" }
  | { screen: "approval"; id: string }
  | { screen: "card"; id: string };

/** Kordlet's identifier grammar: no scheme, separator or path can pass. */
const ID = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/;

/** The screen a payload opens, or the inbox when the payload is unknown or malformed. */
export function pushTarget(payload: unknown): PushTarget {
  if (!payload || typeof payload !== "object") return { screen: "inbox" };
  const p = payload as Record<string, unknown>;
  const id = typeof p.id === "string" && ID.test(p.id) ? p.id : null;
  if (p.kind === "approval" && id) return { screen: "approval", id };
  if ((p.kind === "card" || p.kind === "stop") && id) return { screen: "card", id };
  return { screen: "inbox" };
}

/** The title shown for a notification: a fixed sentence per kind, never text from the work. */
export function pushTitle(payload: unknown): string {
  const t = pushTarget(payload);
  return t.screen === "approval" ? "An approval is waiting for you" : t.screen === "card" ? "A card needs you" : "Kordlet needs you";
}
