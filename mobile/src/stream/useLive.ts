// The live state of the connected controller for screens (BUILD_PLAN P10-05): one `createLive` per connection,
// following the stream while the app is active and stopping it in the background (`./client.ts`).
//
// The client is made inside the effect that owns it, so a re-run effect (Fast Refresh, StrictMode) makes a fresh
// one instead of reusing one it has stopped. `changes` moves only on events a screen of what needs the owner cares
// about, coalesced, so a busy fleet does not turn into a burst of reads.

import { useEffect, useState } from "react";
import { useSession } from "../lib/session";
import { createLive } from "./client";

type Live = ReturnType<typeof createLive>;

/** Store events that can change what needs the owner. */
const RELEVANT = new Set(["approval", "card", "run", "board", "resync"]);

export function useLive() {
  const { connection, active } = useSession();
  const [live, setLive] = useState<Live | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [changes, setChanges] = useState(0);
  useEffect(() => {
    if (!connection) {
      setLive(null);
      return undefined;
    }
    let made: Live;
    try {
      made = createLive({ url: connection.url, token: connection.token });
    } catch (e) {
      setLive(null);
      setError(e instanceof Error ? e.message : String(e));
      return undefined;
    }
    setError(null);
    setLive(made);
    let timer: ReturnType<typeof setTimeout> | null = null;
    const off = made.store.subscribe((what: string) => {
      if (!RELEVANT.has(what) || timer) return;
      timer = setTimeout(() => {
        timer = null;
        setChanges((n) => n + 1);
      }, 400);
    });
    return () => {
      off();
      if (timer) clearTimeout(timer);
      made.stop();
    };
  }, [connection]);
  useEffect(() => {
    void live?.setAppState(active ? "active" : "background");
    // Coming back to the foreground is a change too: what waited may have moved meanwhile.
    if (active) setChanges((n) => n + 1);
  }, [live, active]);
  return { live, error, changes };
}
