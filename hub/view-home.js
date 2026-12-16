// Home · mission control: composer, Needs you, Live now, In progress, Recently finished,
// and a persistent "Ask the hub" thread.

import { h, icon, pill, loadingState, errorState, renderIfChanged, ago, plural, markdown, spinner, uid, withMenu, fill } from './ui.js';
import { state, on, visibleCards, attentionDrafts, activeJobs, loadRun, watchRun, projectName } from './store.js';
import { needsYou, cardState, isActiveCard, completionText, isExternal, isHistory } from './model.js';
import { createComposer } from './composer.js';
import { liveTile, needsRow, stepper, ticker, bindTickers } from './cards.js';
import { askHub } from './actions.js';
import { messageView, thinkingBubble } from './chat.js';
import { cardMenuItems } from './menus.js';

const ASK_KEY = 'kordlet.hub.ask-runs';
const askLocal = [];   // instant answers that are not stored on a run (memory only)
function askRuns() { try { return JSON.parse(localStorage.getItem(ASK_KEY) || '{}'); } catch { return {}; } }
function rememberAskRun(project, runId) {
  const runs = askRuns(); runs[project || '*'] = runId;
  try { localStorage.setItem(ASK_KEY, JSON.stringify(runs)); } catch { /* ignore */ }
}

function section(title, count, body, extra = null) {
  return h('section', { class: 'home-section' },
    h('div', { class: 'section-head' }, h('h2', { text: title }), count !== null ? h('span', { class: 'count', text: String(count) }) : null, h('span', { class: 'spacer' }), extra),
    body);
}

export function mount(root, route, { setTitle }) {
  setTitle('Home');
  const cleanups = [];
  const askThread = h('div', { class: 'ask-thread', 'aria-live': 'polite' });
  const composer = createComposer({ mode: route.params.get('mode') || 'auto', onAsk: (text, project) => ask(text, project) });
  cleanups.push(composer.destroy);
  const needs = h('div', { class: 'needs-list' });
  const liveGrid = h('div', { class: 'live-grid' });
  const progress = h('div', { class: 'progress-list' });
  const finished = h('div', { class: 'finished-list' });
  const needsCount = h('span', { class: 'count' });
  const liveCount = h('span', { class: 'count' });

  root.append(h('div', { class: 'page home' },
    h('section', { class: 'home-composer' }, composer.el, askThread),
    h('div', { class: 'home-grid' },
      h('div', { class: 'home-col' },
        h('section', { class: 'home-section' }, h('div', { class: 'section-head' }, h('h2', { text: 'Needs you' }), needsCount), needs),
        h('section', { class: 'home-section' }, h('div', { class: 'section-head' }, h('h2', null, h('span', { class: 'dot running pulse' }), ' Live now'), liveCount, h('span', { class: 'spacer' }), h('a', { class: 'link-btn', href: '#/live', text: 'Open live wall →' })), liveGrid),
        section('In progress', null, progress, h('a', { class: 'link-btn', href: '#/board', text: 'Board →' }))),
      h('div', { class: 'home-col side' }, section('Recently finished', null, finished)))));

  // ---------------------------------------------------------------- ask thread
  let askRunId = null, offAskRun = null, releaseAsk = null;
  function followAskRun(runId) {
    offAskRun?.(); releaseAsk?.();
    askRunId = runId || null; offAskRun = null; releaseAsk = null;
    if (askRunId) { offAskRun = on('run:' + askRunId, renderAsk); releaseAsk = watchRun(askRunId); loadRun(askRunId); }
  }
  const askCleanups = [];
  // The thread merges the recorded workspace conversation (run messages) with local items:
  // instant progress answers (never stored on a run) and pending questions whose brain reply
  // has not arrived yet (shown with the instant status summary and a live "Thinking…" line).
  function renderAsk() {
    for (const off of askCleanups.splice(0)) off();
    const run = askRunId ? state.runs.get(askRunId)?.data : null;
    const messages = run?.messages || [];
    const answered = new Set(messages.filter((m) => m.role === 'assistant' && m.in_reply_to && m.status !== 'queued').map((m) => m.in_reply_to));
    for (let i = askLocal.length - 1; i >= 0; i--) if (askLocal[i].questionId && answered.has(askLocal[i].questionId)) askLocal.splice(i, 1);
    const items = [];
    for (const message of messages.slice(-8)) {
      items.push({ at: Date.parse(message.created_at) || 0, node: () => messageView(message, run, askCleanups) });
      const pending = askLocal.find((item) => item.questionId === message.id);
      if (pending) items.push({ at: (Date.parse(message.created_at) || 0) + 1, node: () => pendingAnswer(pending, run) });
    }
    for (const item of askLocal) if (!item.questionId || !messages.some((m) => m.id === item.questionId)) items.push({ at: item.at, node: () => localAsk(item, run) });
    items.sort((a, b) => a.at - b.at);
    const shown = items.slice(-10);
    askThread.hidden = !shown.length;
    askThread.replaceChildren(...(shown.length ? [h('div', { class: 'ask-head' }, h('span', { class: 'eyebrow', text: 'Ask the hub' }),
      h('button', { class: 'link-btn small', type: 'button', text: 'Clear', on: { click: () => { askLocal.length = 0; rememberAskRun(state.project, null); followAskRun(null); renderAsk(); } } })),
      ...shown.map((item) => item.node())] : []));
    askThread.scrollTop = askThread.scrollHeight;
  }
  function pendingAnswer(item, run) {
    const job = run?.jobs?.find((entry) => entry.id === item.job?.id) || item.job;
    return h('div', { class: 'ask-pair' },
      item.statusAnswer ? h('div', { class: 'msg assistant' }, h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'Kordlet' }), h('span', { class: 'msg-source', text: 'Quick status' })), markdown(item.statusAnswer)) : null,
      thinkingBubble(job, askCleanups, ''),
      job?.status !== 'running' && item.waiting ? h('p', { class: 'muted small', text: item.waiting }) : null);
  }
  function localAsk(item, run) {
    return h('div', { class: 'ask-pair' },
      h('div', { class: 'msg user' }, h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'You' })), h('div', { class: 'msg-text', text: item.text })),
      item.error ? h('div', { class: 'msg assistant failed' }, h('p', { class: 'error', text: item.error }))
        : item.answer ? h('div', { class: 'msg assistant' }, h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'Kordlet' }), h('span', { class: 'msg-source', text: 'Live status' })), markdown(item.answer))
          : item.questionId ? pendingAnswer(item, run)
            : h('div', { class: 'msg assistant thinking' }, h('div', { class: 'thinking-line' }, spinner(), h('span', { text: 'Thinking…' }))));
  }
  async function ask(text, project) {
    const item = { id: uid('ask'), text, at: Date.now() };
    askLocal.push(item);
    renderAsk();
    try {
      const result = await askHub(text, project);
      if (result.answer) item.answer = result.answer;
      else {
        item.statusAnswer = result.status_answer || '';
        item.questionId = result.message?.in_reply_to || null;
        item.job = result.job ? { id: result.job.id, status: result.job.status, harness: result.job.harness, worker_id: result.job.worker_id } : null;
        item.waiting = result.message?.text || '';
        if (result.run_id) {
          if (result.run_id !== askRunId) { followAskRun(result.run_id); rememberAskRun(state.project, result.run_id); }
          await loadRun(result.run_id);
        }
      }
    } catch (error) {
      item.error = error.notFound ? 'Ask the hub is not available on this controller yet.' : error.message;
    }
    renderAsk();
  }
  cleanups.push(() => { followAskRun(null); for (const off of askCleanups) off(); });
  followAskRun(askRuns()[state.project || '*']);

  // ---------------------------------------------------------------- sections
  function renderNeeds() {
    if (!state.boardLoaded) { renderIfChanged(needs, 'loading', () => state.boardError ? errorState(state.boardError) : loadingState('Loading your work…')); return; }
    const items = needsYou(visibleCards(), attentionDrafts());
    needsCount.textContent = String(items.length);
    needsCount.className = 'count' + (items.length ? ' attention' : '');
    const sig = JSON.stringify(items.map((item) => [item.card?.id || item.draft?.id, item.attention, item.card?.updated_at, (item.card || item.draft).title]));
    renderIfChanged(needs, sig, () => items.length ? items.map(needsRow)
      : h('div', { class: 'calm' }, icon('check'), h('span', { text: 'Nothing needs you right now.' })));
  }
  function renderLive() {
    const jobs = activeJobs();
    liveCount.textContent = String(jobs.length);
    const queued = state.live.queue?.queued ?? state.snapshot.queue?.queued;
    const sig = JSON.stringify([jobs.map((job) => [job.id, job.status, job.title, job.task_title, job.machine]), queued, state.liveAvailable]);
    renderIfChanged(liveGrid, sig, () => jobs.length ? jobs.map(liveTile)
      : h('div', { class: 'calm' }, icon('clock'), h('span', { text: 'No agents running' + (queued ? ' · ' + plural(queued, 'job') + ' waiting for a worker' : '.') })));
  }
  function renderProgress() {
    const cards = visibleCards().filter((card) => !isExternal(card) && !isHistory(card) && card.lane !== 'done' && card.lane !== 'backlog' && !card.deleted_at)
      .sort((a, b) => (isActiveCard(b) - isActiveCard(a)) || String(b.updated_at).localeCompare(String(a.updated_at)));
    const sig = JSON.stringify(cards.map((card) => [card.id, card.status, card.lane, card.updated_at, (card.active_jobs || []).map((job) => job.id + job.status)]));
    renderIfChanged(progress, sig, () => cards.length ? cards.slice(0, 12).map((card) => {
      const status = cardState(card);
      const running = (card.active_jobs || []).find((job) => job.status === 'running');
      const row = h('div', { class: 'progress-row' });
      fill(row, 
        h('div', { class: 'progress-main' }, h('a', { class: 'progress-title stretched', href: '#/task/' + encodeURIComponent(card.id), data: { navItem: '' }, text: card.title }),
          h('span', { class: 'muted small', text: projectName(card.project) }), running ? ticker(running.id) : null),
        pill(status.tone, status.label), stepper(card, null, { compact: true }), withMenu(row, () => cardMenuItems(card)));
      return row;
    }) : h('div', { class: 'calm muted' }, h('span', { text: 'No tasks in flight. Start one above.' })));
  }
  function renderFinished() {
    const cards = visibleCards().filter((card) => card.lane === 'done' && !card.deleted_at)
      .sort((a, b) => String(b.completion?.completed_at || b.external_reported_at || b.updated_at).localeCompare(String(a.completion?.completed_at || a.external_reported_at || a.updated_at)));
    const sig = JSON.stringify(cards.slice(0, 8).map((card) => [card.id, card.updated_at]));
    renderIfChanged(finished, sig, () => cards.length ? cards.slice(0, 8).map((card) => {
      const status = cardState(card);
      const row = h('div', { class: 'finished-row' });
      fill(row, h('span', { class: 'dot ' + status.tone }), h('a', { class: 'finished-title stretched', href: '#/task/' + encodeURIComponent(card.id), data: { navItem: '' }, text: card.title }),
        withMenu(row, () => cardMenuItems(card)),
        h('span', { class: 'muted small finished-meta' }, completionText(card), ' · ', ago(card.completion?.completed_at || card.external_reported_at || card.updated_at)));
      return row;
    }) : h('p', { class: 'muted small', text: 'Finished tasks appear here.' }));
  }
  const renderAll = () => { renderNeeds(); renderLive(); renderProgress(); renderFinished(); };
  cleanups.push(on('board', renderAll), on('needs', renderNeeds), on('live', renderLive), bindTickers(root));
  renderAll();
  renderAsk();

  return {
    update(next) { if (next.params.get('mode')) composer.setMode(next.params.get('mode')); return true; },
    destroy() { for (const off of cleanups) off?.(); },
  };
}

