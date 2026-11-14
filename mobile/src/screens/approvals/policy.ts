// What deciding an approval takes on a phone (BUILD_PLAN P10-04, P10-05): a tier 0 or 1 approval needs nothing; a
// tier 2 one is a tap, but only while the device is unlocked; a tier 3 one opens the approval's own page in an
// in-app browser sheet, where the passkey assertion runs over the payload hash shown there; tier 4 is a human
// action the app never performs. A decline never needs more than an unlocked device.

import { usableBase } from "../../stream/client.ts";

/** What the app does when the owner chooses Approve. */
export type ApproveAction =
  | { kind: "tap" }
  | { kind: "unlock"; reason: string }
  | { kind: "sheet"; url: string }
  | { kind: "human"; reason: string };

/** The page of approval `id` on the controller at `base`, opened in a browser sheet; `null` for an unusable base. */
export function approvalPageUrl(base: string, id: string): string | null {
  const usable = usableBase(base);
  return usable ? `${usable}/app/approve.html?id=${encodeURIComponent(id)}&channel=mobile` : null;
}

/**
 * What Approve does for an approval of `tier` on a device that is `unlocked` or not.
 * @param base the controller's base URL
 */
export function approveAction(tier: string, unlocked: boolean, base: string, id: string): ApproveAction {
  switch (tier) {
    case "T0":
    case "T1":
      return { kind: "tap" };
    case "T2":
      return unlocked ? { kind: "tap" } : { kind: "unlock", reason: "Unlock this device to approve." };
    case "T3": {
      const url = approvalPageUrl(base, id);
      return url ? { kind: "sheet", url } : { kind: "human", reason: "The controller's address is not HTTPS." };
    }
    default:
      return { kind: "human", reason: "This is a human action: do it yourself, Kordlet will not." };
  }
}

/** Whether Decline may be sent now. */
export function declineAllowed(unlocked: boolean): boolean {
  return unlocked;
}
