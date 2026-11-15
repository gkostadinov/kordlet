// The protocol of `/api/v2`, shared by web and mobile (ARCHITECTURE.md 9.1, BUILD_PLAN P10-01).
//
// - Every mutation carries an `Idempotency-Key`; a retry of the same mutation reuses its key, so the server answers
//   what it did the first time instead of doing it twice.
// - Every failure is the one error envelope `{"error": {"code", "message", "detail"}}`, raised as `ApiError`.
// - The stream is read with `fetch` (not `EventSource`) so the first connection can already send `Last-Event-ID`; a
//   dropped connection reconnects after the last sequence it saw, and a `resync` frame reconnects from its
//   `last_seq`.

/** @typedef {import("./types").CardView} CardView */
/** @typedef {import("./types").CardCreate} CardCreate */
/** @typedef {import("./types").CardViewPage} CardViewPage */
/** @typedef {import("./types").RunView} RunView */
/** @typedef {import("./types").RunViewPage} RunViewPage */
/** @typedef {import("./types").SteerRequest} SteerRequest */
/** @typedef {import("./types").SteerView} SteerView */
/** @typedef {import("./types").ErrorEnvelope} ErrorEnvelope */

/** A failure of the API: the envelope's stable code, its message, its detail, and the HTTP status. */
export class ApiError extends Error {
  /**
   * @param {number} status
   * @param {string} code
   * @param {string} message
   * @param {unknown} [detail]
   */
  constructor(status, code, message, detail) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.detail = detail;
  }
}

/** A fresh idempotency key: 8–128 plain characters. */
export function newKey() {
  const c = globalThis.crypto;
  if (c && typeof c.randomUUID === "function") return `k-${c.randomUUID()}`;
  return `k-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 12)}`;
}

/**
 * The client of one deployment.
 * @param {{base?: string, fetch?: typeof fetch, headers?: Record<string, string>}} [options]
 */
export function createClient(options = {}) {
  const base = options.base ?? "";
  const doFetch = options.fetch ?? globalThis.fetch.bind(globalThis);
  const extra = options.headers ?? {};

  /**
   * @param {string} method
   * @param {string} path
   * @param {{body?: unknown, key?: string}} [o]
   */
  async function call(method, path, o = {}) {
    /** @type {Record<string, string>} */
    const headers = { accept: "application/json", ...extra };
    if (o.body !== undefined) headers["content-type"] = "application/json";
    if (method !== "GET") headers["idempotency-key"] = o.key ?? newKey();
    const response = await doFetch(base + path, {
      method,
      headers,
      credentials: "same-origin",
      body: o.body === undefined ? undefined : JSON.stringify(o.body),
    });
    const text = await response.text();
    /** @type {any} */
    let data = null;
    try {
      data = text ? JSON.parse(text) : null;
    } catch {
      data = null;
    }
    if (!response.ok) {
      // v2's envelope, or v1's plain `{"error": "text"}` from the routes the facade still serves.
      const e = data && data.error && typeof data.error === "object" ? data.error : null;
      const v1 = data && typeof data.error === "string" ? data.error : null;
      throw new ApiError(
        response.status,
        e ? String(e.code) : "http_" + response.status,
        e ? String(e.message) : v1 ?? (response.statusText || "Request failed"),
        e ? e.detail : undefined,
      );
    }
    return data;
  }

  /** @param {Record<string, string | number | undefined>} q */
  const query = (q) => {
    const parts = Object.entries(q)
      .filter(([, v]) => v !== undefined && v !== "")
      .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(String(v))}`);
    return parts.length ? `?${parts.join("&")}` : "";
  };

  return {
    /** @param {{project?: string, lane?: string, limit?: number, cursor?: string}} [q] @returns {Promise<CardViewPage>} */
    listCards: (q = {}) => call("GET", `/api/v2/cards${query(q)}`),
    /** @param {string} id @returns {Promise<CardView>} */
    getCard: (id) => call("GET", `/api/v2/cards/${encodeURIComponent(id)}`),
    /** @param {CardCreate} body @param {string} [key] @returns {Promise<CardView>} */
    createCard: (body, key) => call("POST", "/api/v2/cards", { body, key }),
    /** Moves card `id` to `lane` (owner only); a held card moved to `plan` starts anyway. @param {string} id @param {string} lane @param {string} [key] @returns {Promise<CardView>} */
    moveCard: (id, lane, key) => call("POST", `/api/v2/cards/${encodeURIComponent(id)}/move`, { body: { lane }, key }),
    /** @param {string} id @returns {Promise<RunViewPage>} */
    cardRuns: (id) => call("GET", `/api/v2/cards/${encodeURIComponent(id)}/runs`),
    /** @param {string} id @returns {Promise<RunView>} */
    getRun: (id) => call("GET", `/api/v2/runs/${encodeURIComponent(id)}`),
    /** @param {string} cardId @param {SteerRequest} body @param {string} [key] @returns {Promise<SteerView>} */
    steer: (cardId, body, key) => call("POST", `/api/v2/cards/${encodeURIComponent(cardId)}/steers`, { body, key }),
    /** The owner's preferences waiting for a confirm (owner only). @returns {Promise<unknown>} */
    preferences: () => call("GET", "/api/v2/memory/preferences"),
    /** Confirms preference `id`: only ever from the owner's tap. @param {string} id @param {string} [key] @returns {Promise<unknown>} */
    confirmPreference: (id, key) => call("POST", `/api/v2/memory/preferences/${encodeURIComponent(id)}/confirm`, { body: {}, key }),
    call,
  };
}

/**
 * One parsed server-sent event.
 * @typedef {{id: number | null, event: string, data: unknown}} StreamFrame
 */

/**
 * Splits SSE text into frames; returns the frames and the unfinished rest.
 * @param {string} text
 * @returns {{frames: StreamFrame[], rest: string}}
 */
export function parseFrames(text) {
  /** @type {StreamFrame[]} */
  const frames = [];
  let rest = text.replace(/\r\n/g, "\n");
  let at;
  while ((at = rest.indexOf("\n\n")) !== -1) {
    const raw = rest.slice(0, at);
    rest = rest.slice(at + 2);
    /** @type {number | null} */
    let id = null;
    let event = "message";
    const data = [];
    for (const line of raw.split("\n")) {
      if (line.startsWith(":")) continue;
      const colon = line.indexOf(":");
      const field = colon === -1 ? line : line.slice(0, colon);
      const value = colon === -1 ? "" : line.slice(colon + 1).replace(/^ /, "");
      if (field === "id") id = /^\d+$/.test(value) ? Number(value) : null;
      else if (field === "event") event = value;
      else if (field === "data") data.push(value);
    }
    if (id === null && data.length === 0 && event === "message") continue;
    let parsed = null;
    try {
      parsed = data.length ? JSON.parse(data.join("\n")) : null;
    } catch {
      parsed = data.join("\n");
    }
    frames.push({ id, event: id !== null && data.length === 0 && event === "message" ? "seq" : event, data: parsed });
  }
  return { frames, rest };
}

/**
 * Follows `/api/v2/stream` from `after` (a journal sequence; `null` for live from now), calling `onFrame` for every
 * frame in order. Reconnects after a drop from the last sequence seen; on `resync`, from its `last_seq`. On
 * `session.ended` it passes the frame on and stops for good: the caller asks the user to sign in. Returns a
 * function that stops it.
 * @param {{base?: string, fetch?: typeof fetch, headers?: Record<string, string>, after?: number | null,
 *   onFrame: (f: StreamFrame) => void, onState?: (s: "open" | "retrying" | "stopped") => void,
 *   retryMs?: number}} o
 */
export function follow(o) {
  const doFetch = o.fetch ?? globalThis.fetch.bind(globalThis);
  let cursor = o.after ?? null;
  let stopped = false;
  /** @type {AbortController | null} */
  let current = null;
  const decoder = new TextDecoder();

  async function once() {
    current = new AbortController();
    /** @type {Record<string, string>} */
    const headers = { accept: "text/event-stream", ...(o.headers ?? {}) };
    if (cursor !== null) headers["last-event-id"] = String(cursor);
    const response = await doFetch((o.base ?? "") + "/api/v2/stream", {
      headers,
      credentials: "same-origin",
      signal: current.signal,
    });
    if (!response.ok || !response.body) throw new ApiError(response.status, "stream_unavailable", "The stream did not open");
    o.onState?.("open");
    const reader = response.body.getReader();
    let buffer = "";
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return;
      buffer += decoder.decode(value, { stream: true });
      const { frames, rest } = parseFrames(buffer);
      buffer = rest;
      for (const f of frames) {
        if (f.event === "session.ended") {
          // The server ended the stream because the session no longer names the owner: a reconnect would be
          // refused, so stop here and let the page ask to sign in.
          o.onFrame(f);
          stopped = true;
          return;
        }
        if (f.event === "resync") {
          // The patch stream ended: resume from the server's last sequence (`delta.resync` is only about deltas
          // and passes through as an ordinary frame).
          const last = /** @type {any} */ (f.data)?.last_seq;
          if (typeof last === "number") cursor = last;
          o.onFrame(f);
          return;
        }
        if (f.id !== null) cursor = f.id;
        o.onFrame(f);
      }
    }
  }

  (async () => {
    while (!stopped) {
      try {
        await once();
      } catch (e) {
        if (stopped) break;
      }
      if (stopped) break;
      o.onState?.("retrying");
      await new Promise((r) => setTimeout(r, o.retryMs ?? 1000));
    }
    o.onState?.("stopped");
  })();

  return () => {
    stopped = true;
    current?.abort();
  };
}
