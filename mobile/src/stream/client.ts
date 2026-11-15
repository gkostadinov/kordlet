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
 *
 * One load runs at a time. The stream follows only while the app is active and after a load has given the
 * sequence to follow from; a load that fails is retried while the app stays active. After `stop`, nothing
 * touches the store again.
 */
export function createLive(connection: StreamConnection, fetchImpl: typeof fetch = fetch, retryMs = 3000) {
  const usable = usableBase(connection.url);
  if (!usable) throw new Error("The controller address must be HTTPS (or HTTP on this device's loopback).");
  const base: string = usable;
  const headers = authHeaders(connection);
  const api = createClient({ base, fetch: fetchImpl, headers });
  const store = new Store();
  let unfollow: null | (() => void) = null;
  /** The board must be (re)loaded before following: at first, and after a resync. */
  let needsLoad = true;
  let loading: Promise<void> | null = null;
  let wanted = false;
  let stopped = false;
  let retry: ReturnType<typeof setTimeout> | null = null;

  function stopFollowing() {
    unfollow?.();
    unfollow = null;
  }

  async function load() {
    const items: unknown[] = [];
    let page = await api.listCards({ limit: 200 });
    // Without the sequence the page was read at, following could miss what was committed in between.
    if (typeof page.seq !== "number") throw new Error("The board came without its sequence");
    const seq = page.seq;
    items.push(...page.items);
    while (page.next) {
      page = await api.listCards({ limit: 200, cursor: page.next });
      items.push(...page.items);
    }
    if (stopped) return;
    store.load(items as never[], seq);
    needsLoad = false;
  }

  /** Loads if needed, then follows; does nothing unless the app wants the stream. */
  function ensure(): Promise<void> {
    if (stopped || !wanted) return Promise.resolve();
    if (needsLoad) {
      loading ??= load()
        .catch(() => {
          // Offline or refused: try again while the app stays in the foreground.
          if (!stopped && wanted && !retry) {
            retry = setTimeout(() => {
              retry = null;
              void ensure();
            }, retryMs);
          }
        })
        .finally(() => {
          loading = null;
        });
      return loading.then(() => {
        if (!needsLoad) startFollowing();
      });
    }
    startFollowing();
    return Promise.resolve();
  }

  function startFollowing() {
    if (unfollow || stopped || !wanted || needsLoad) return;
    unfollow = follow({
      base,
      fetch: fetchImpl,
      headers,
      after: store.seq,
      onFrame: (f) => {
        if (stopped) return;
        if (f.event === "session.ended") {
          // The controller no longer accepts this access key as the owner's: a reconnect would be refused. Stop
          // following for good and let the screens ask for a new key.
          stopped = true;
          wanted = false;
          stopFollowing();
          store.emit("stream", "stopped");
          store.emit("signed-out", "*");
          return;
        }
        store.apply(f);
        if (f.event === "resync") {
          stopFollowing();
          needsLoad = true;
          void ensure();
        }
      },
      onState: (s) => {
        if (!stopped) store.emit("stream", s);
      },
    });
  }

  return {
    api,
    store,
    /** Starts or stops the stream for the app's state; the first start loads the board. */
    async setAppState(state: AppState) {
      if (stopped) return;
      wanted = streamWanted(state);
      if (!wanted) {
        stopFollowing();
        return;
      }
      await ensure();
    },
    stop() {
      stopped = true;
      wanted = false;
      if (retry) clearTimeout(retry);
      retry = null;
      stopFollowing();
    },
  };
}
