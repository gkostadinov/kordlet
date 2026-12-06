// The mission-control shell: one client, one store, one stream, and every area registered once. The areas fill
// themselves in (BUILD_PLAN P10-02 to P10-04); this file does not change when they do.

import { createClient, follow } from "./core/protocol.js";
import { Store } from "./core/store.js";
import * as shell from "./src/shell/index.js";
import * as chat from "./src/chat/index.js";
import * as brainstorm from "./src/brainstorm/index.js";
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
  shell, chat, brainstorm, inbox, board, card, transcript, diff, time, landing, quota,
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
  /** Every card, page by page, and the journal sequence the first page was read at. */
  async function board() {
    /** @type {import("./core/types").CardView[]} */
    const items = [];
    let page = await api.listCards({ limit: 200 });
    const seq = page.seq ?? null;
    items.push(...page.items);
    while (page.next) {
      page = await api.listCards({ limit: 200, cursor: page.next });
      items.push(...page.items);
    }
    return { items, seq };
  }

  /**
   * Loads the board and follows the stream from the sequence it was read at: nothing committed in between is lost,
   * and a patch applied twice changes nothing. A `resync` from the server reloads and follows again.
   */
  /** @param {boolean} [first] the first load throws (so the page can ask to sign in); later ones retry */
  async function reload(first = false) {
    unfollow?.();
    unfollow = null;
    /** @type {{items: import("./core/types").CardView[], seq: number | null}} */
    let loaded;
    try {
      loaded = await board();
    } catch (e) {
      if (first) throw e;
      // The board could not be read: say the stream is down and try again, rather than stop following for good.
      store.emit("stream", "retrying");
      setTimeout(() => void reload(), 3000);
      return;
    }
    const { items, seq } = loaded;
    store.load(items, seq);
    unfollow = follow({
      base: o.base,
      after: seq,
      onFrame: (f) => {
        if (f.event === "session.ended") {
          // The session was revoked or expired: the stream will not reconnect; the shell shows the sign-in.
          unfollow = null;
          store.emit("signed-out", "*");
          return;
        }
        store.apply(f);
        if (f.event === "resync") void reload();
      },
      onState: (s) => store.emit("stream", s),
    });
  }

  /** @type {App} */
  const app = {
    api,
    store,
    root: o.root ?? null,
    async start() {
      await reload(true);
    },
    stop() {
      unfollow?.();
    },
  };
  for (const area of AREAS) area.register(app);
  return app;
}
