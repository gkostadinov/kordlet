import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ApiClient } from "./api";
import type { Board } from "./types";
import { mergeBoardPage } from "./board";
import { useResource } from "./useResource";
import { errorMessage } from "./security";

/** Poll the newest page; older history is fetched only by an explicit tap. */
export function usePagedBoard(api: ApiClient | null | undefined, project: string | undefined, query = "", history = false) {
  const cache = useRef<{ api: ApiClient; project: string; data: Board; expanded: boolean } | null>(null);
  const scope = useMemo(() => ({ api, project, query, history }), [api, project, query, history]);
  const activeScope = useRef<typeof scope | null>(scope);
  const [loaded, setLoaded] = useState<{ scope: typeof scope; data: Board } | null>(null);
  useEffect(() => {
    activeScope.current = scope; cache.current = null;
    return () => { activeScope.current = null; };
  }, [scope]);
  const pending = useRef<{ scope: typeof scope; promise: Promise<Board> } | null>(null);
  const moreBusy = useRef<typeof scope | null>(null);
  const [paging, setPaging] = useState<{ scope?: typeof scope; loading: boolean; error: string | null }>({ loading: false, error: null });
  const read = useCallback(async (cursor?: string): Promise<Board> => {
    if (!api || !project) throw new Error("Choose a project first.");
    if (pending.current?.scope === scope) {
      try { await pending.current.promise; } catch { /* A fresh read may recover. */ }
    }
    if (activeScope.current !== scope) throw new Error("Project changed.");
    const promise = (async () => {
      const response = await api.board(project, cursor, { history, q: query });
      const page = !history && !query ? { ...response, cards: response.cards.filter((card) => card.origin?.source !== "session_history" && card.status !== "imported_history") } : response;
      if (activeScope.current !== scope) return page;
      const previous = cache.current?.api === api && cache.current.project === project ? cache.current : null;
      const data = mergeBoardPage(previous?.data ?? null, page, cursor !== undefined, previous?.expanded);
      cache.current = { api, project, data, expanded: !!previous?.expanded || cursor !== undefined };
      setLoaded({ scope, data });
      return data;
    })();
    pending.current = { scope, promise };
    try { return await promise; }
    finally { if (pending.current?.promise === promise) pending.current = null; }
  }, [api, project, scope, query, history]);
  const loader = useCallback(() => read(), [read]);
  const resource = useResource(api && project ? loader : undefined, 4000);
  const data = loaded?.scope === scope ? loaded.data : resource.data;
  async function loadMore() {
    const cursor = data?.next_cursor;
    if (!api || !project || (!history && !query) || cursor == null || moreBusy.current === scope) return;
    moreBusy.current = scope;
    setPaging({ scope, loading: true, error: null });
    try {
      await read(cursor);
    } catch (cause) {
      if (activeScope.current === scope) setPaging({ scope, loading: false, error: errorMessage(cause) });
    } finally {
      if (moreBusy.current === scope) moreBusy.current = null;
      setPaging((old) => old.scope === scope ? { ...old, loading: false } : old);
    }
  }
  return { ...resource, data, loadMore, loadingMore: paging.scope === scope && paging.loading, pageError: paging.scope === scope ? paging.error : null };
}
