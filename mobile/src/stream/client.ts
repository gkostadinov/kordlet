// The v2 stream for the mobile app (BUILD_PLAN P10-05): one server-sent event stream while the app is in the
// foreground, instead of v1's pollers. The client core is the web client's (`web/core`), so web and mobile apply
// the same patches the same way: the board is loaded once, then kept current by patches alone.
//
// Lifecycle: the stream runs only while the app is active. Going to the background stops it; coming back follows
// again from the last sequence applied, so nothing committed meanwhile is lost and no board is refetched unless the
// server asks for a resync.

import { createClient, follow } from "../../../web/core/protocol.js";
import { Store } from "../../../web/core/store.js";

/** A controller and the bearer token of this device. */
export interface StreamConnection {
  url: string;
  token: string;
}

/** What the operating system says about the app. */
export type AppState = "active" | "inactive" | "background" | "unknown" | "extension";

/** Whether the stream should run in `state`: only in the foreground. */
export function streamWanted(state: AppState): boolean {
  return state === "active";
}

/** The headers every request of this device carries. Tokens never go in a URL. */
export function authHeaders(connection: StreamConnection): Record<string, string> {
  return { authorization: `Bearer ${connection.token}` };
}

/** A base URL the client may use: HTTPS, or plain HTTP on loopback only. */
export function usableBase(url: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return null;
  }
  const loopback = ["127.0.0.1", "localhost", "[::1]"].includes(parsed.hostname);
  if (parsed.protocol !== "https:" && !(parsed.protocol === "http:" && loopback)) return null;
  if (parsed.username || parsed.password || parsed.search || parsed.hash) return null;
  return parsed.origin + parsed.pathname.replace(/\/+$/, "");
}

/**
 * The live state of one controller: a store, its client, and the stream that follows while the app is active.
 * `setAppState` starts or stops the stream; `stop` ends it for good.
 */
export function createLive(connection: StreamConnection, fetchImpl: typeof fetch = fetch) {
  const base = usableBase(connection.url);
  if (!base) throw new Error("The controller address must be HTTPS (or HTTP on this device's loopback).");
  const headers = authHeaders(connection);
  const api = createClient({ base, fetch: fetchImpl, headers });
  const store = new Store();
  let unfollow: null | (() => void) = null;
  let loaded = false;
  let stopped = false;

  async function load() {
    const items: unknown[] = [];
    let page = await api.listCards({ limit: 200 });
    const seq = page.seq ?? null;
    items.push(...page.items);
    while (page.next) {
      page = await api.listCards({ limit: 200, cursor: page.next });
      items.push(...page.items);
    }
    store.load(items as never[], seq);
    loaded = true;
  }

  function startFollowing() {
    if (unfollow || stopped) return;
    unfollow = follow({
      base,
      fetch: fetchImpl,
      headers,
      after: store.seq,
      onFrame: (f) => {
        store.apply(f);
        if (f.event === "resync") {
          unfollow?.();
          unfollow = null;
          void load().then(startFollowing);
        }
      },
      onState: (s) => store.emit("stream", s),
    });
  }

  return {
    api,
    store,
    /** Starts or stops the stream for the app's state; the first start loads the board. */
    async setAppState(state: AppState) {
      if (stopped) return;
      if (!streamWanted(state)) {
        unfollow?.();
        unfollow = null;
        return;
      }
      if (!loaded) await load();
      startFollowing();
    },
    stop() {
      stopped = true;
      unfollow?.();
      unfollow = null;
    },
  };
}
