// Central client state, loaders and realtime application.
//
// Views subscribe to topics and patch only what changed:
//   'board'               cards/brainstorms changed
//   'card:<id>'           one card changed
//   'run:<id>'            run detail (jobs/events/messages) changed
//   'transcript:<job>'    entries upserted for a job      detail: [entry, ...]
//   'ticker'              latest activity line changed   detail: Set(jobIds)
//   'live'                /live payload replaced
//   'brainstorm:<id>'     draft detail changed
//   'conn'                connection state changed
//   'snapshot'            pause state / worker summary changed
//   'projects' 'nodes' 'usage' 'needs'

import { get, ApiError, openStream } from './api.js';
import { setServerTime, epochMs } from './ui.js';
import { isActiveCard } from './model.js';

const listeners = new Map();
export function on(topic, fn) {
  if (!listeners.has(topic)) listeners.set(topic, new Set());
  listeners.get(topic).add(fn);
  return () => listeners.get(topic)?.delete(fn);
}
export function emit(topic, detail) {
  for (const fn of [...(listeners.get(topic) || [])]) {
    try { fn(detail); } catch (error) { console.error('listener failed', topic, error); }
  }
}

function storedProject() { try { return localStorage.getItem('kordlet.hub.project') || ''; } catch { return ''; } }

export const state = {
  project: storedProject(),            // '' = all projects
  projects: [], projectsLoaded: false, projectsError: null,
  cards: new Map(), brainstorms: [], boardLoaded: false, boardError: null,
  live: { workers: [], active: [], recent: [], queue: null, paused: null, server_time: null },
  liveAvailable: null,                 // null unknown · true · false (older controller)
  snapshot: { paused: false, workers: [], queue: null, loaded: false },
  runs: new Map(),                     // runId → {data, error, loading}
  drafts: new Map(),                   // brainstormId → {data, error}
  transcripts: new Map(),              // jobId → TranscriptRecord
  lastByJob: new Map(),                // jobId → latest interesting entry (tickers)
  lastEventByJob: new Map(),           // jobId → newest event (ticker fallback without transcripts)
  pendingMessages: new Map(),          // runId → [{localId, text, status, error, at, reply}]
  localSteers: new Map(),              // jobId → [{localId, id, text, mode, status, error}]
  nodes: { list: [], loaded: false, error: null },
  usage: { data: null, error: null },
  conn: { mode: 'connecting', ok: false, detail: 'Connecting…' },
  cursors: { events: null, transcript: null },
};

export function setProject(id) {
  state.project = id || '';
  try { localStorage.setItem('kordlet.hub.project', state.project); } catch { /* ignore */ }
  emit('board'); emit('needs');
}

// ---------------------------------------------------------------- selectors
export const projectName = (id) => state.projects.find((p) => p.id === id)?.name || id || '';
export const inProject = (item) => !state.project || item.project === state.project;
export function visibleCards() { return [...state.cards.values()].filter(inProject); }
export function visibleDrafts() { return state.brainstorms.filter(inProject); }
/** Drafts for "needs you": the full record (with server attention) when loaded, else the thin board projection. */
export function attentionDrafts() {
  return visibleDrafts().map((draft) => state.drafts.get(draft.id)?.data || draft).filter((draft) => !draft.deleted_at);
}
const ATTENTION_DRAFT = new Set(['blocked', 'failed', 'needs_answers', 'ready', 'needs_plan']);
export const workerMachine = (workerId) =>
  state.live.workers.find((w) => w.id === workerId)?.machine || state.nodes.list.find((n) => n.id === workerId)?.machine
  || state.snapshot.workers.find((w) => w.id === workerId)?.machine || workerId || '';

/** Active agent jobs: from /live when available, otherwise derived from board cards. */
export function activeJobs() {
  if (state.liveAvailable) return state.live.active.filter(inProject);
  const jobs = [];
  for (const card of visibleCards()) {
    for (const job of card.active_jobs || []) {
      if (job.status !== 'running') continue;
      jobs.push({ ...job, run_id: card.run_id, card_id: card.id, project: card.project, task_title: card.title,
        title: job.stage, machine: workerMachine(job.worker_id), derived: true });
    }
  }
  return jobs;
}

/** Best-known info for a job id from live data, transcript responses and loaded runs. */
export function jobInfo(jobId) {
  const live = state.live.active.find((job) => job.id === jobId) || state.live.recent.find((job) => job.id === jobId);
  const transcript = state.transcripts.get(jobId)?.job;
  let runJob = null;
  for (const record of state.runs.values()) {
    runJob = record.data?.jobs?.find((job) => job.id === jobId);
    if (runJob) break;
  }
  if (!live && !transcript && !runJob) return null;
  const merged = { ...(runJob || {}), ...(transcript || {}), ...(live || {}) };
  if (runJob && transcript && !live) {
    // The run record is refreshed by events; prefer the newest terminal status, and a retry's
    // "queued" (or its later attempt's "running") over the stopped status the transcript was loaded with.
    const terminal = ['succeeded', 'failed', 'cancelled', 'blocked', 'lost'];
    const retried = runJob.status === 'running' && Number(runJob.attempt || 0) > Number(transcript.attempt || 0);
    if (terminal.includes(runJob.status) || (runJob.status === 'queued' || retried) && terminal.includes(transcript.status)) merged.status = runJob.status;
    if (retried) Object.assign(merged, { attempt: runJob.attempt, worker_id: runJob.worker_id, harness: runJob.harness, machine: runJob.machine });
  }
  merged.machine = merged.machine || workerMachine(merged.worker_id);
  merged.runJob = runJob;
  return merged;
}

export function latestActivity(jobId) { return state.lastByJob.get(jobId) || state.live.active.find((job) => job.id === jobId)?.last || null; }

// ---------------------------------------------------------------- loaders
let boardPromise = null;
export function loadBoard() {
  if (boardPromise) return boardPromise;
  boardPromise = (async () => {
    try {
      const data = await get('/board?limit=100');
      const cards = new Map();
      for (const card of data.cards || []) cards.set(card.id, card);
      // Keep cards fetched individually (deep links to history) that the board page omits.
      for (const [id, card] of state.cards) if (!cards.has(id) && card._direct) cards.set(id, card);
      state.cards = cards;
      state.brainstorms = data.brainstorms || [];
      state.boardLoaded = true; state.boardError = null;
      // The board's draft projection is thin; fetch full drafts that need the owner so their attention
      // (explanation + actions) comes from the controller.
      for (const draft of state.brainstorms) {
        if (!ATTENTION_DRAFT.has(draft.status) && !draft.can_commit) continue;
        const known = state.drafts.get(draft.id)?.data;
        if (!known || known.revision !== draft.revision || known.status !== draft.status) loadDraft(draft.id);
      }
    } catch (error) {
      state.boardError = error;
    } finally { boardPromise = null; }
    emit('board'); emit('needs');
  })();
  return boardPromise;
}

export async function loadProjects() {
  try {
    const data = await get('/projects');
    state.projects = data.projects || [];
    state.projectsError = null;
  } catch (error) { state.projectsError = error; }
  state.projectsLoaded = true;
  if (state.project && state.projects.length && !state.projects.some((p) => p.id === state.project)) setProject('');
  emit('projects');
}

export async function loadSnapshot() {
  try {
    const data = await get('/snapshot');
    state.snapshot = { paused: !!data.paused, workers: data.workers || [], queue: data.queue || null, loaded: true, history: data.history };
    emit('snapshot');
  } catch { /* the stream/poll loop reports connection problems */ }
}

export async function loadLive() {
  if (state.liveAvailable === false) return;
  try {
    applyLive(await get('/live'));
  } catch (error) {
    if (error instanceof ApiError && error.notFound) { state.liveAvailable = false; emit('live'); }
  }
}

export function applyLive(payload) {
  if (!payload) return;
  state.liveAvailable = true;
  setServerTime(payload.server_time);
  state.live = { workers: payload.workers || [], active: payload.active || [], recent: payload.recent || [],
    queue: payload.queue || null, paused: payload.paused ?? null, server_time: payload.server_time };
  if (typeof payload.paused === 'boolean' && payload.paused !== state.snapshot.paused) { state.snapshot.paused = payload.paused; emit('snapshot'); }
  const changed = new Set();
  for (const job of state.live.active) {
    const known = state.lastByJob.get(job.id);
    if (job.last && (!known || (job.last.seq || 0) > (known.seq || 0))) { state.lastByJob.set(job.id, job.last); changed.add(job.id); }
  }
  emit('live');
  if (changed.size) emit('ticker', changed);
}

const runPromises = new Map();
export function loadRun(runId) {
  if (!runId) return Promise.resolve(null);
  if (runPromises.has(runId)) return runPromises.get(runId);
  const promise = (async () => {
    const record = state.runs.get(runId) || { data: null, error: null };
    try { record.data = await get('/runs/' + encodeURIComponent(runId)); record.error = null; reconcilePending(runId, record.data); }
    catch (error) { record.error = error; }
    state.runs.set(runId, record);
    runPromises.delete(runId);
    emit('run:' + runId, record);
    return record;
  })();
  runPromises.set(runId, promise);
  return promise;
}

export async function loadCard(cardId) {
  const card = await get('/cards/' + encodeURIComponent(cardId));
  const value = card.card || card;
  if (!state.cards.has(value.id)) value._direct = true;
  state.cards.set(value.id, value);
  emit('card:' + value.id, value); emit('board');
  return value;
}

export function putCard(card) {
  if (!card?.id) return;
  const previous = state.cards.get(card.id);
  if (previous?._direct) card._direct = true;
  state.cards.set(card.id, card);
  emit('card:' + card.id, card); emit('board'); emit('needs');
}

export async function loadDraft(id) {
  const record = state.drafts.get(id) || { data: null, error: null };
  try { record.data = await get('/brainstorms/' + encodeURIComponent(id)); record.error = null; }
  catch (error) { record.error = error; }
  state.drafts.set(id, record);
  emit('brainstorm:' + id, record);
  emit('needs');
  return record;
}
export function putDraft(draft) {
  if (!draft?.id) return;
  const record = state.drafts.get(draft.id) || { data: null, error: null };
  record.data = draft; record.error = null;
  state.drafts.set(draft.id, record);
  emit('brainstorm:' + draft.id, record);
  emit('needs');
}

export async function loadNodes() {
  try { state.nodes = { list: (await get('/nodes')).nodes || [], loaded: true, error: null }; }
  catch (error) { state.nodes = { ...state.nodes, loaded: true, error }; }
  emit('nodes');
}
export async function loadUsage() {
  try { state.usage = { data: await get('/usage'), error: null }; }
  catch (error) { state.usage = { data: state.usage.data, error }; }
  emit('usage');
}

// ---------------------------------------------------------------- transcripts
const TRANSCRIPT_CAP = 3000;
function record(jobId) {
  if (!state.transcripts.has(jobId)) {
    // cursor pages the REST endpoint; maxSeq tracks everything seen (stream entries can jump ahead of the cursor).
    state.transcripts.set(jobId, { entries: new Map(), maxSeq: 0, cursor: 0, loaded: false, loading: null, error: null, unavailable: false, refs: 0, job: null });
  }
  return state.transcripts.get(jobId);
}

/** Start following a job's transcript; returns a release function. */
export function openTranscript(jobId) {
  const rec = record(jobId);
  rec.refs += 1;
  if (!rec.loaded && !rec.loading) fetchTranscript(jobId);
  return () => { rec.refs = Math.max(0, rec.refs - 1); pruneTranscripts(); };
}

function pruneTranscripts() {
  if (state.transcripts.size <= 40) return;
  for (const [id, rec] of state.transcripts) {
    if (state.transcripts.size <= 30) break;
    if (!rec.refs) state.transcripts.delete(id);
  }
}

/** Page through /jobs/<id>/transcript from the last known seq. */
export function fetchTranscript(jobId) {
  const rec = record(jobId);
  if (rec.loading) return rec.loading;
  if (rec.unavailable) return Promise.resolve(rec);
  rec.loading = (async () => {
    try {
      for (let page = 0; page < 20; page++) {
        const data = await get('/jobs/' + encodeURIComponent(jobId) + '/transcript?after=' + rec.cursor + '&limit=500');
        if (data.job) rec.job = data.job;
        const entries = (data.entries || []).map((entry) => ({ ...entry, job_id: entry.job_id || jobId }));
        upsertEntries(jobId, entries, { initial: !rec.loaded });
        rec.cursor = Math.max(rec.cursor, Number(data.next_after) || 0, ...entries.map((entry) => entry.seq || 0));
        if (entries.length < 500) break;
      }
      rec.error = null;
    } catch (error) {
      if (error instanceof ApiError && error.notFound) rec.unavailable = true;
      else rec.error = error;
    } finally {
      rec.loaded = true; rec.loading = null;
      emit('transcript:' + jobId, []);
    }
    return rec;
  })();
  return rec.loading;
}

const TICKER_KINDS = new Set(['message', 'tool', 'command', 'todo', 'error', 'result', 'user', 'reasoning']);

function upsertEntries(jobId, entries, { initial = false } = {}) {
  const rec = state.transcripts.get(jobId);
  const changed = [];
  for (const entry of entries) {
    if (rec) {
      const existing = rec.entries.get(entry.id);
      if (existing && (existing.seq || 0) > (entry.seq || 0)) continue;
      const merged = existing ? { ...existing, ...entry } : entry;
      rec.entries.set(entry.id, merged);
      if ((entry.seq || 0) > rec.maxSeq) rec.maxSeq = entry.seq;
      changed.push(merged);
    }
    if (TICKER_KINDS.has(entry.kind)) {
      const known = state.lastByJob.get(jobId);
      if (!known || (entry.seq || 0) >= (known.seq || 0)) state.lastByJob.set(jobId, entry);
    }
    if (entry.steer_id) settleSteer(jobId, entry);
  }
  if (rec && rec.entries.size > TRANSCRIPT_CAP) {
    // Drop the oldest entries; long sessions keep their tail.
    const sorted = [...rec.entries.values()].sort((a, b) => (a.seq || 0) - (b.seq || 0));
    for (const entry of sorted.slice(0, rec.entries.size - TRANSCRIPT_CAP)) rec.entries.delete(entry.id);
    rec.truncated = true;
  }
  if (changed.length && !initial) emit('transcript:' + jobId, changed);
  return changed;
}

/** Transcript entries for any job. Only stream frames advance the global stream cursor. */
export function applyTranscript(entries, { fromStream = false } = {}) {
  const byJob = new Map();
  for (const entry of entries || []) {
    if (!entry?.job_id) continue;
    if (!byJob.has(entry.job_id)) byJob.set(entry.job_id, []);
    byJob.get(entry.job_id).push(entry);
    if (fromStream && (entry.seq || 0) > (state.cursors.transcript || 0)) state.cursors.transcript = entry.seq;
  }
  const tickers = new Set();
  for (const [jobId, list] of byJob) { upsertEntries(jobId, list); tickers.add(jobId); }
  if (tickers.size) emit('ticker', tickers);
}

// Local steering bubbles until the controller's transcript reports them.
function settleSteer(jobId, entry) {
  const list = state.localSteers.get(jobId);
  if (!list) return;
  const local = list.find((item) => item.id && item.id === entry.steer_id);
  if (!local) return;
  local.settled = true;
  emit('steers:' + jobId);
}

// ---------------------------------------------------------------- pending chat messages
function reconcilePending(runId, run) {
  const list = state.pendingMessages.get(runId);
  if (!list?.length || !run?.messages) return;
  const remaining = list.filter((item) => {
    if (item.status !== 'sent') return true;
    const replyTo = item.reply?.in_reply_to;
    const found = run.messages.some((message) => message.role === 'user' && (message.id === replyTo
      || (message.text === item.text && (epochMs(message.created_at) || 0) >= item.at - 120000)));
    return !found;
  });
  state.pendingMessages.set(runId, remaining);
}

// ---------------------------------------------------------------- events → refreshes
const watchedRuns = new Map();      // runId → refcount
const watchedDrafts = new Map();    // draftId → brain_run_id|null
export function watchRun(runId) {
  if (!runId) return () => {};
  watchedRuns.set(runId, (watchedRuns.get(runId) || 0) + 1);
  return () => { const n = (watchedRuns.get(runId) || 1) - 1; n ? watchedRuns.set(runId, n) : watchedRuns.delete(runId); };
}
export function watchDraft(id, runId = null) {
  watchedDrafts.set(id, runId);
  return () => watchedDrafts.delete(id);
}
let watchMachines = 0;
export function watchNodes() { watchMachines += 1; return () => { watchMachines -= 1; }; }

const dirty = { board: false, runs: new Set(), drafts: new Set(), snapshot: false, nodes: false };
let flushTimer = null, flushDeadline = 0;
function scheduleFlush() {
  const now = Date.now();
  if (!flushDeadline) flushDeadline = now + 1500;
  clearTimeout(flushTimer);
  flushTimer = setTimeout(flush, Math.max(0, Math.min(350, flushDeadline - now)));
}
function flush() {
  flushTimer = null; flushDeadline = 0;
  if (dirty.board) { dirty.board = false; loadBoard(); }
  for (const runId of dirty.runs) if (watchedRuns.has(runId)) loadRun(runId);
  dirty.runs.clear();
  for (const id of dirty.drafts) loadDraft(id);
  dirty.drafts.clear();
  if (dirty.snapshot) { dirty.snapshot = false; loadSnapshot(); }
  if (dirty.nodes) { dirty.nodes = false; if (watchMachines > 0) { loadNodes(); loadUsage(); } }
}

export function applyEvents(events) {
  let any = false;
  const tickers = new Set();
  for (const event of events || []) {
    if (event.id > (state.cursors.events || 0)) state.cursors.events = event.id;
    const kind = String(event.kind || '');
    const jobId = event.data?.job_id;
    if (jobId && /^(worker\.|job\.started)/.test(kind)) { state.lastEventByJob.set(jobId, event); tickers.add(jobId); }
    if (kind === 'worker.progress') continue;
    any = true;
    if (/^(card|job|run|recovery|answer|plan|brainstorm|artifact|route|publication|ci|followup|history)\b/.test(kind) || kind.startsWith('worker.session') || kind.startsWith('worker.command')) dirty.board = true;
    if (event.run_id) dirty.runs.add(event.run_id);
    for (const [id, runId] of watchedDrafts) if (kind.startsWith('brainstorm') && (event.data?.draft_id === id || event.run_id === runId) || (runId && event.run_id === runId)) dirty.drafts.add(id);
    if (kind.startsWith('controller.')) dirty.snapshot = true;
    if (kind.startsWith('node.') || kind.startsWith('worker.registered') || kind.startsWith('usage')) { dirty.nodes = true; dirty.snapshot = true; }
  }
  if (tickers.size) emit('ticker', tickers);
  if (any) scheduleFlush();
}

// ---------------------------------------------------------------- realtime connection
function setConn(mode, ok, detail) {
  if (state.conn.mode === mode && state.conn.ok === ok && state.conn.detail === detail) return;
  state.conn = { mode, ok, detail };
  emit('conn', state.conn);
}

let realtime = null;
/** Start the live stream, falling back to polling when the controller has no stream route. */
export function startRealtime() {
  if (realtime) return realtime;
  const control = { stopped: false, abort: null, mode: 'stream', backoff: 1000 };
  realtime = control;
  const sleep = (ms) => new Promise((resolve) => { control.wake = resolve; setTimeout(resolve, ms); });

  async function streamLoop() {
    while (!control.stopped) {
      const params = new URLSearchParams();
      if (state.cursors.events !== null) params.set('events_after', String(state.cursors.events));
      if (state.cursors.transcript !== null) params.set('transcript_after', String(state.cursors.transcript));
      control.abort = new AbortController();
      // A clean server-side close (every ~5 min) reconnects at once; keep showing "Live" meanwhile.
      if (!state.conn.ok) setConn('stream', false, control.backoff > 1000 ? 'Reconnecting…' : 'Connecting…');
      try {
        await openStream('/stream' + (params.toString() ? '?' + params : ''), {
          signal: control.abort.signal,
          onOpen: () => { control.backoff = 1000; setConn('stream', true, 'Live'); },
          onFrame: ({ event, data }) => {
            if (event === 'hello') {
              if (state.cursors.events === null || data.events_after > state.cursors.events) state.cursors.events = data.events_after ?? state.cursors.events;
              if (state.cursors.transcript === null || data.transcript_after > state.cursors.transcript) state.cursors.transcript = data.transcript_after ?? state.cursors.transcript;
              setServerTime(data.server_time);
            } else if (event === 'events') {
              applyEvents(data.events);
              if (Number.isFinite(data.events_after)) state.cursors.events = Math.max(state.cursors.events || 0, data.events_after);
            } else if (event === 'transcript') {
              applyTranscript(data.entries, { fromStream: true });
              if (Number.isFinite(data.transcript_after)) state.cursors.transcript = Math.max(state.cursors.transcript || 0, data.transcript_after);
            } else if (event === 'live') applyLive(data);
          },
        });
        // Normal end (the server closes after ~5 minutes): reconnect at once with our cursors.
      } catch (error) {
        if (control.stopped) return;
        if (error instanceof ApiError && error.notFound) { control.mode = 'poll'; return pollLoop(); }
        if (error instanceof ApiError && error.unauthenticated) { setConn('offline', false, 'Signed out'); return; }
        setConn('stream', false, navigator.onLine === false ? 'Offline' : 'Reconnecting…');
        await sleep(control.backoff);
        control.backoff = Math.min(control.backoff * 2, 30000);
      }
    }
  }

  async function findEventTail() {
    let low = 0, probe = 1024;
    for (let i = 0; i < 20; i++) {
      const { events = [] } = await get('/events?after=' + probe);
      if (events.length >= 500) { low = events.at(-1).id; probe = low * 2; continue; }
      if (events.length) return events.at(-1).id;
      let high = probe;
      while (high - low > 400) {
        const mid = Math.floor((low + high) / 2);
        const page = (await get('/events?after=' + mid)).events || [];
        if (!page.length) high = mid; else if (page.length < 500) return page.at(-1).id; else low = page.at(-1).id;
      }
      const tail = (await get('/events?after=' + low)).events || [];
      return tail.length ? tail.at(-1).id : low;
    }
    return low;
  }

  async function pollLoop() {
    setConn('poll', false, 'Connecting…');
    while (!control.stopped) {
      try {
        if (state.cursors.events === null) state.cursors.events = await findEventTail();
        for (let page = 0; page < 4; page++) {
          const { events = [] } = await get('/events?after=' + state.cursors.events);
          applyEvents(events);
          if (events.length < 500) break;
        }
        await loadLive();
        for (const [jobId, rec] of state.transcripts) if (rec.refs && !rec.unavailable && rec.loaded) await fetchTranscript(jobId);
        setConn('poll', true, 'Updating every few seconds');
        control.backoff = 1000;
        await sleep(document.hidden ? 15000 : 2500);
      } catch (error) {
        if (error instanceof ApiError && error.unauthenticated) { setConn('offline', false, 'Signed out'); return; }
        setConn('poll', false, 'Reconnecting…');
        await sleep(control.backoff);
        control.backoff = Math.min(control.backoff * 2, 30000);
      }
    }
  }

  // Coming back to the tab or the network: reconnect right away instead of waiting out the backoff.
  const wake = () => { control.backoff = 1000; control.wake?.(); if (control.mode === 'stream' && !state.conn.ok) control.abort?.abort(); };
  window.addEventListener('online', wake);
  document.addEventListener('visibilitychange', () => { if (!document.hidden) { wake(); loadBoard(); loadLive(); } });
  window.addEventListener('offline', () => setConn(state.conn.mode, false, 'Offline'));
  // A slow safety refresh catches anything a missed frame could leave stale.
  setInterval(() => { if (!document.hidden) { loadBoard(); if (state.liveAvailable === false || control.mode === 'poll') loadSnapshot(); } }, 60000);

  streamLoop();
  return control;
}

export function stopRealtime() {
  if (!realtime) return;
  realtime.stopped = true; realtime.abort?.abort(); realtime.wake?.();
  realtime = null;
}

/** First load after sign-in. */
export async function bootstrap() {
  await Promise.allSettled([loadProjects(), loadBoard(), loadLive(), loadSnapshot()]);
  startRealtime();
}

export function resetState() {
  stopRealtime();
  state.cards = new Map(); state.brainstorms = []; state.boardLoaded = false;
  state.runs.clear(); state.drafts.clear(); state.transcripts.clear(); state.lastByJob.clear();
  state.pendingMessages.clear(); state.localSteers.clear();
  state.cursors = { events: null, transcript: null };
}

export { isActiveCard };
