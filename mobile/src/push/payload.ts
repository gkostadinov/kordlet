// Push notifications carry no content (BUILD_PLAN P10-05): the payload names only what changed and its id, and the
// app reads the rest from the controller after the owner opens it. Anything else in a payload is ignored, so a
// relay that sees the notification learns nothing about the work.
//
// The controller sends `{kind, id}` (`kordlet_api::v2::push_native::expo_message`): `run` for a blocked run, its id a
// run id, and `approval` for an approval waiting for the owner, its id an approval id. A push with no kind (the
// sentinel's page, or the daily digest, its id `digest-<day>`) opens the inbox, which lists the digest's stops first.

/** Where a notification leads. */
export type PushTarget =
  | { screen: "inbox" }
  | { screen: "approval"; id: string }
  | { screen: "card"; id: string }
  | { screen: "run"; id: string };

/** Kordlet's identifier grammar: no scheme, separator or path can pass. */
const ID = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/;

/** The screen a payload opens, or the inbox when the payload is unknown or malformed. */
export function pushTarget(payload: unknown): PushTarget {
  if (!payload || typeof payload !== "object") return { screen: "inbox" };
  const p = payload as Record<string, unknown>;
  const id = typeof p.id === "string" && ID.test(p.id) ? p.id : null;
  if (p.kind === "approval" && id) return { screen: "approval", id };
  if (p.kind === "run" && id) return { screen: "run", id };
  if ((p.kind === "card" || p.kind === "stop") && id) return { screen: "card", id };
  return { screen: "inbox" };
}

/** The title shown for a notification: a fixed sentence per kind, the controller's own, never text from the work. */
export function pushTitle(payload: unknown): string {
  const t = pushTarget(payload);
  switch (t.screen) {
    case "approval":
      return "An approval is waiting for you";
    case "run":
      return "A run needs you";
    case "card":
      return "A card needs you";
    default:
      return "Kordlet needs you";
  }
}
