// The live state of the connected controller for screens (BUILD_PLAN P10-05): one `createLive` per connection,
// following the stream while the app is active and paused in the background (`./client.ts`).
//
// The client is made once per connection. An effect that runs again (Fast Refresh, StrictMode) only pauses and
// resumes it, so it never reuses a stopped one. `changes` moves only on events a screen of what needs the owner
// cares about, coalesced, and when the app comes back to the foreground.

import { useEffect, useMemo, useState } from "react";
import { useSession } from "../lib/session";
import { createLive } from "./client";

type Live = ReturnType<typeof createLive>;

/** Store events that can change what needs the owner. */
const RELEVANT = new Set(["approval", "card", "run", "board", "resync"]);

/** The client of a connection, or why there is none. */
function make(connection: { url: string; token: string } | null): { live: Live | null; error: string | null } {
  if (!connection) return { live: null, error: null };
  try {
    return { live: createLive({ url: connection.url, token: connection.token }), error: null };
  } catch (e) {
    return { live: null, error: e instanceof Error ? e.message : String(e) };
  }
}

export function useLive() {
  const { connection, active } = useSession();
  const { live, error } = useMemo(() => make(connection), [connection]);
  const [changes, setChanges] = useState(0);
  useEffect(() => {
    if (!live) return undefined;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const bump = () => {
      if (timer) return;
      timer = setTimeout(() => {
        timer = null;
        setChanges((n) => n + 1);
      }, 400);
    };
    const off = live.store.subscribe((what: string) => {
      if (RELEVANT.has(what)) bump();
    });
    void live.setAppState(active ? "active" : "background");
    // Coming back to the foreground is a change too: what waited may have moved meanwhile.
    if (active) bump();
    return () => {
      off();
      if (timer) clearTimeout(timer);
      // Paused, not stopped: the same client may follow again when the effect runs again.
      void live.setAppState("background");
    };
  }, [live, active]);
  return { live, error, changes };
}
