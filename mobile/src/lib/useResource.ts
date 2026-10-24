import { useCallback, useEffect, useRef, useState } from "react";
import { useFocusEffect } from "expo-router";
import { useSession } from "./session";
import { errorMessage } from "./security";

/** Poll only in the foreground; preserve previous evidence through disconnection. */
export function useResource<T>(
  loader: (() => Promise<T>) | undefined,
  interval = 5000,
) {
  const { active } = useSession();
  const [state, setState] = useState<{
    source: typeof loader;
    data: T | null;
    error: string | null;
    loading: boolean;
    updatedAt: number | null;
  }>({
    source: loader,
    data: null,
    error: null,
    loading: false,
    updatedAt: null,
  });
  const alive = useRef(true);
  const busy = useRef<typeof loader>(undefined);
  const generation = useRef(0);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      generation.current += 1;
    };
  }, []);
  const refresh = useCallback(async () => {
    if (!loader || busy.current === loader) return;
    busy.current = loader;
    const current = generation.current;
    setState((old) => ({
      source: loader,
      data: old.source === loader ? old.data : null,
      error: old.source === loader ? old.error : null,
      loading: true,
      updatedAt: old.source === loader ? old.updatedAt : null,
    }));
    try {
      const next = await loader();
      if (alive.current && current === generation.current)
        setState({
          source: loader,
          data: next,
          error: null,
          loading: false,
          updatedAt: Date.now(),
        });
    } catch (failure) {
      if (alive.current && current === generation.current)
        setState((old) => ({
          ...old,
          source: loader,
          error: errorMessage(failure),
          loading: false,
        }));
    } finally {
      if (busy.current === loader) busy.current = undefined;
    }
  }, [loader]);
  useEffect(() => {
    generation.current += 1;
  }, [loader]);
  useFocusEffect(
    useCallback(() => {
      if (!active) return;
      const kickoff = setTimeout(() => {
        void refresh();
      }, 0);
      const timer = setInterval(() => {
        void refresh();
      }, interval);
      return () => {
        clearTimeout(kickoff);
        clearInterval(timer);
      };
    }, [refresh, interval, active]),
  );
  return {
    data: state.source === loader ? state.data : null,
    error: state.source === loader ? state.error : null,
    loading: state.source === loader ? state.loading : !!loader,
    updatedAt: state.source === loader ? state.updatedAt : null,
    refresh,
  };
}
