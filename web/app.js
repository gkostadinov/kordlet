// The mission-control shell: one client, one store, one stream, and every area registered once. The areas fill
// themselves in (BUILD_PLAN P10-02 to P10-04); this file does not change when they do.

import { createClient, follow } from "./core/protocol.js";
import { Store } from "./core/store.js";
import * as shell from "./src/shell/index.js";
import * as chat from "./src/chat/index.js";
import * as inbox from "./src/inbox/index.js";
import * as board from "./src/board/index.js";
import * as card from "./src/card/index.js";
import * as transcript from "./src/transcript/index.js";
import * as diff from "./src/diff/index.js";
import * as time from "./src/time/index.js";
import * as landing from "./src/landing/index.js";
import * as quota from "./src/quota/index.js";
import * as approvals from "./src/approvals/index.js";
import * as memory from "./src/memory/index.js";
import * as learning from "./src/learning/index.js";
import * as campaigns from "./src/campaigns/index.js";
import * as machines from "./src/machines/index.js";
import * as settings from "./src/settings/index.js";

export const AREAS = [
  shell, chat, inbox, board, card, transcript, diff, time, landing, quota,
  approvals, memory, learning, campaigns, machines, settings,
];

/**
 * @typedef {{api: ReturnType<typeof createClient>, store: Store, root: HTMLElement | null,
 *   start: () => Promise<void>, stop: () => void}} App
 */

/**
 * Builds the app: the areas register on it, then `start` loads the board once and follows the stream.
 * @param {{base?: string, root?: HTMLElement | null}} [o]
 * @returns {App}
 */
export function createApp(o = {}) {
  const api = createClient({ base: o.base });
  const store = new Store();
  /** @type {null | (() => void)} */
  let unfollow = null;
  /** @type {App} */
  const app = {
    api,
    store,
    root: o.root ?? null,
    async start() {
      // The stream opens first and its frames wait until the board is loaded, so nothing committed in between is
      // lost; a card patch never replaces a newer revision, so applying them after the load is safe.
      /** @type {import("./core/protocol.js").StreamFrame[] | null} */
      let waiting = [];
      unfollow = follow({
        base: o.base,
        after: null,
        onFrame: (f) => (waiting ? waiting.push(f) : store.apply(f)),
      });
      const page = await api.listCards({ limit: 200 });
      store.load(page.items, null);
      const held = waiting;
      waiting = null;
      for (const f of held) store.apply(f);
    },
    stop() {
      unfollow?.();
    },
  };
  for (const area of AREAS) area.register(app);
  return app;
}
