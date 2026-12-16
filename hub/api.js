// Controller transport: JSON requests, the authenticated SSE stream, auth state and idempotency keys.
//
// Browsers normally authenticate with the HttpOnly passkey session cookie. Some setups use the
// operator bearer token kept in sessionStorage under `swarmhub.token`; when present it is sent as
// `Authorization: Bearer`. Tokens never go into URLs.

const TOKEN_KEY = 'swarmhub.token';

function readToken() { try { return sessionStorage.getItem(TOKEN_KEY) || ''; } catch { return ''; } }

export const auth = {
  token: readToken(),
  setToken(value) { this.token = value || ''; try { value ? sessionStorage.setItem(TOKEN_KEY, value) : sessionStorage.removeItem(TOKEN_KEY); } catch { /* storage disabled */ } },
  clearToken() { this.setToken(''); },
};

export class ApiError extends Error {
  constructor(message, status = 0, data = null) { super(message); this.name = 'ApiError'; this.status = status; this.data = data; }
  get notFound() { return this.status === 404; }
  /** The server answers 403 "Authentication required" (or 401) when the session is missing/expired. */
  get unauthenticated() { return this.status === 401 || (this.status === 403 && /authentication required/i.test(this.message)); }
}

const authListeners = new Set();
export function onAuthExpired(fn) { authListeners.add(fn); return () => authListeners.delete(fn); }
function authExpired() { for (const fn of authListeners) fn(); }

// Optional dev-only interception (see mock.js). The handler returns undefined to pass through.
let mock = null;
export function setMock(handler) { mock = handler; }
export const isMocked = () => !!mock;

function headers(extra = {}) {
  const result = { Accept: 'application/json', ...extra };
  if (auth.token) result.Authorization = 'Bearer ' + auth.token;
  return result;
}

/** Raw request without mock interception (used by mock.js to augment real responses). */
export async function rawApi(path, { method = 'GET', body, signal, timeout = 20000, isPublic = false } = {}) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeout);
  const onAbort = () => controller.abort();
  signal?.addEventListener('abort', onAbort);
  try {
    const response = await fetch('/api/v1' + path, {
      method, cache: 'no-store', credentials: 'same-origin', referrerPolicy: 'no-referrer', signal: controller.signal,
      headers: headers(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    let data = null;
    try { data = await response.json(); } catch { data = null; }
    if (!response.ok) {
      const error = new ApiError((data && (data.error || data.message)) || `The controller returned HTTP ${response.status}.`, response.status, data);
      if (!isPublic && error.unauthenticated) authExpired();
      throw error;
    }
    return data ?? {};
  } catch (error) {
    if (error instanceof ApiError) throw error;
    if (error.name === 'AbortError') throw new ApiError(signal?.aborted ? 'Request cancelled.' : 'The controller did not respond in time.', 0);
    throw new ApiError('Could not reach the controller.', 0);
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', onAbort);
  }
}

/** JSON API call relative to /api/v1. */
export async function api(path, options = {}) {
  if (mock) {
    const result = mock.request(path, options);
    if (result !== undefined) return result;
  }
  return rawApi(path, options);
}

export const get = (path, options) => api(path, options);
export const post = (path, body = {}, options = {}) => api(path, { ...options, method: 'POST', body });

/** Fetch a binary/text resource (artifact files) with the same credentials; returns a Blob. */
export async function apiBlob(path, { signal } = {}) {
  if (mock) {
    const result = mock.blob?.(path);
    if (result !== undefined) return result;
  }
  const response = await fetch('/api/v1' + path, { cache: 'no-store', credentials: 'same-origin', referrerPolicy: 'no-referrer', headers: headers({ Accept: '*/*' }), signal });
  if (!response.ok) throw new ApiError('Artifact unavailable (HTTP ' + response.status + ')', response.status);
  return response.blob();
}

/**
 * Open the server-sent event stream with fetch (EventSource cannot send Authorization headers).
 * Calls onFrame({event, data}) for each frame and onPing() for comment frames.
 * Resolves when the server ends the stream; rejects with ApiError (404 means "no stream route").
 * An idle watchdog aborts the read when nothing (not even a ping) arrives for `idleMs`.
 */
export async function openStream(path, options) {
  if (mock?.stream) {
    const handled = mock.stream(path, options, streamImpl);
    if (handled !== undefined) return handled;
  }
  return streamImpl(path, options);
}

async function streamImpl(path, { onFrame, onPing = () => {}, onOpen = () => {}, signal, idleMs = 45000 }) {
  const controller = new AbortController();
  const abort = () => controller.abort();
  signal?.addEventListener('abort', abort);
  let idle = setTimeout(abort, idleMs);
  const bump = () => { clearTimeout(idle); idle = setTimeout(abort, idleMs); };
  try {
    let response;
    try {
      response = await fetch('/api/v1' + path, {
        cache: 'no-store', credentials: 'same-origin', referrerPolicy: 'no-referrer', signal: controller.signal,
        headers: headers({ Accept: 'text/event-stream' }),
      });
    } catch (error) {
      throw new ApiError(signal?.aborted ? 'Stream closed.' : 'Could not reach the controller.', 0);
    }
    if (!response.ok) {
      let data = null; try { data = await response.json(); } catch { /* not json */ }
      const error = new ApiError((data && data.error) || 'Stream unavailable (HTTP ' + response.status + ')', response.status, data);
      if (error.unauthenticated) authExpired();
      throw error;
    }
    if (!response.body || !String(response.headers.get('Content-Type') || '').includes('text/event-stream')) {
      throw new ApiError('The controller did not return an event stream.', 404);
    }
    onOpen();
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    for (;;) {
      let chunk;
      try { chunk = await reader.read(); } catch { if (signal?.aborted) return; throw new ApiError('The live stream was interrupted.', 0); }
      if (chunk.done) return;
      bump();
      buffer += decoder.decode(chunk.value, { stream: true }).replace(/\r\n?/g, '\n');
      let index;
      while ((index = buffer.indexOf('\n\n')) >= 0) {
        const frame = buffer.slice(0, index);
        buffer = buffer.slice(index + 2);
        parseFrame(frame, onFrame, onPing);
      }
      if (buffer.length > 4_000_000) throw new ApiError('Live stream frame too large.', 0);
    }
  } finally {
    clearTimeout(idle);
    signal?.removeEventListener('abort', abort);
  }
}

function parseFrame(frame, onFrame, onPing) {
  let event = 'message';
  const data = [];
  let comment = false;
  for (const line of frame.split('\n')) {
    if (!line) continue;
    if (line.startsWith(':')) { comment = true; continue; }
    const colon = line.indexOf(':');
    const field = colon < 0 ? line : line.slice(0, colon);
    let value = colon < 0 ? '' : line.slice(colon + 1);
    if (value.startsWith(' ')) value = value.slice(1);
    if (field === 'event') event = value;
    else if (field === 'data') data.push(value);
  }
  if (!data.length) { if (comment) onPing(); return; }
  let parsed;
  try { parsed = JSON.parse(data.join('\n')); } catch { return; }
  onFrame({ event, data: parsed });
}

// ---------------------------------------------------------------- idempotency
// A key stays bound to one logical request (scope + signature) until it is confirmed, so a retry
// after an uncertain response reuses it and never duplicates work.
const keys = new Map();
export function idemKey(scope, signature) {
  const id = scope + '\u0000' + signature;
  if (!keys.has(id)) keys.set(id, (crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2)) + '-' + Date.now().toString(36));
  return keys.get(id);
}
export function settleKey(scope, signature) { keys.delete(scope + '\u0000' + signature); }

/** Public auth status (never expires the session). */
export const authStatus = () => rawApi('/auth/status', { isPublic: true });
