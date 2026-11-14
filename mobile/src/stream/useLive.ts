// The live state of the connected controller for screens (BUILD_PLAN P10-05): one `createLive` per connection,
// following the stream while the app is active and stopping it in the background (`./client.ts`).

import { useEffect, useMemo, useState } from "react";
import { useSession } from "../lib/session";
import { createLive } from "./client";

/** The live client and store of the session's controller, and a counter that moves with every store event. */
export function useLive() {
  const { connection, active } = useSession();
  const live = useMemo(() => {
    if (!connection) return null;
    try {
      return createLive({ url: connection.url, token: connection.token });
    } catch {
      return null;
    }
  }, [connection]);
  const [tick, setTick] = useState(0);
  useEffect(() => {
    if (!live) return undefined;
    const off = live.store.subscribe(() => setTick((t) => t + 1));
    return () => {
      off();
      live.stop();
    };
  }, [live]);
  useEffect(() => {
    void live?.setAppState(active ? "active" : "background");
  }, [live, active]);
  return { live, tick };
}
