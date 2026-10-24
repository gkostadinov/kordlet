// Shared building blocks: task cards, stage steppers, live tiles, activity tickers, needs-you rows.

import { h, fill, icon, pill, statusDot, elapsed, harnessLabel, chip, fmtDuration, short, stageIcon, ago } from './ui.js';
import { state, on, latestActivity, projectName, workerMachine } from './store.js';
import { cardState, stageSteps, activityLine, eventActivity, isActiveCard, laneLabel, transitionLabel, stageLabel, deploymentChips } from './model.js';
import { moveCard, retryStage, decideApproval } from './actions.js';

// ---------------------------------------------------------------- activity ticker
function activityFor(jobId, fallbackText = '') {
  const line = activityLine(latestActivity(jobId)) || eventActivity(state.lastEventByJob.get(jobId));
  if (line) return line;
  const job = state.live.active.find((item) => item.id === jobId);
  if (job?.activity) return { kind: 'system', label: '', text: job.activity };
  return { kind: 'system', label: '', text: fallbackText || 'Waiting for first activity…' };
}

/** One-line terminal-style ticker that follows a job's newest activity. */
export function ticker(jobId, { fallback = '' } = {}) {
  const node = h('div', { class: 'ticker', data: { ticker: jobId }, 'aria-live': 'off' });
  paintTicker(node, fallback);
  return node;
}
function paintTicker(node, fallback = node.dataset.fallback || '') {
  const line = activityFor(node.dataset.ticker, fallback);
  const sig = line.kind + '|' + line.status + '|' + line.label + '|' + line.text;
  if (node.dataset.sig === sig) return;
  node.dataset.sig = sig;
  node.className = 'ticker kind-' + line.kind + (line.status ? ' ' + line.status : '');
  fill(node,
    h('span', { class: 'ticker-mark', 'aria-hidden': 'true', text: line.kind === 'tool' ? (line.status === 'running' ? '●' : line.status === 'error' ? '✗' : '✓') : line.kind === 'message' ? '›' : line.kind === 'error' ? '!' : '·' }),
    line.label ? h('span', { class: 'ticker-label', text: line.label }) : null,
    h('span', { class: 'ticker-text', text: line.text }));
}
/** Keep every ticker inside `root` current; returns an unsubscribe function. */
export function bindTickers(root) {
  const refresh = (jobs) => {
    for (const node of root.querySelectorAll('[data-ticker]')) if (!jobs || jobs.has(node.dataset.ticker)) paintTicker(node);
  };
  const offs = [on('ticker', refresh), on('live', () => refresh(null))];
  return () => offs.forEach((off) => off());
}

// ---------------------------------------------------------------- stepper
const STEP_TONE = { done: 'success', running: 'running', queued: 'queued', failed: 'failed', attention: 'attention', current: 'current', pending: 'pending', skipped: 'skipped' };

export function stepper(card, run = null, { compact = false } = {}) {
  const steps = stageSteps(card, run);
  const chips = deploymentChips(card);
  const list = h('ol', { class: 'stepper' + (compact ? ' compact' : ''), 'aria-label': 'Stages' });
  for (const step of steps) {
    const tone = STEP_TONE[step.state] || 'pending';
    const duration = step.start ? ((step.end || Date.now()) - step.start) / 1000 : null;
    const label = step.label + ': ' + step.state + (step.workers.length ? ' · ' + step.workers.join(', ') : '');
    const item = h('li', { class: 'step ' + tone, title: label, 'aria-label': label },
      h('span', { class: 'step-dot' }, step.state === 'done' ? icon('check') : step.state === 'failed' ? icon('x') : step.state === 'attention' ? icon('alert') : null),
      compact ? null : h('span', { class: 'step-text' },
        h('span', { class: 'step-label', text: step.label }),
        h('span', { class: 'step-meta' },
          step.state === 'running' && step.start ? elapsed(step.start) : duration && step.state === 'done' ? fmtDuration(duration) : step.state === 'skipped' ? 'not used' : step.state === 'queued' ? 'queued' : step.state === 'attention' ? 'needs you' : step.state === 'failed' ? 'failed' : '',
          step.workers.length && !compact ? ' · ' + step.workers.slice(0, 2).join(', ') : '')));
    if (!compact && step.id === 'publish' && chips.length) item.querySelector('.step-meta').append(...chips.map((c) => h('span', { class: 'chip xs ' + c.tone, title: c.title, text: c.label })));
    list.append(item);
  }
  return list;
}

/** Tiny dot row for board cards. */
export function stageDots(card) {
  const steps = stageSteps(card).filter((step) => step.id !== 'backlog');
  return h('span', { class: 'stage-dots', 'aria-hidden': 'true' }, steps.map((step) => h('span', { class: 'sd ' + (STEP_TONE[step.state] || 'pending'), title: step.label + ': ' + step.state })));
}

// ---------------------------------------------------------------- task card
export function taskCard(card, { showProject = !state.project, draggable = false } = {}) {
  const status = cardState(card);
  const running = (card.active_jobs || []).filter((job) => job.status === 'running');
  const harnesses = [...new Set((card.active_jobs?.length ? card.active_jobs : [card.assignee]).map((item) => item?.harness).filter(Boolean))];
  const machines = [...new Set((card.active_jobs || []).map((job) => workerMachine(job.worker_id)).filter(Boolean))];
  const link = h('a', { class: 'task-card tone-' + status.tone, href: '#/task/' + encodeURIComponent(card.id), data: { navItem: '', id: card.id }, draggable: draggable ? 'true' : null },
    h('div', { class: 'task-card-top' }, pill(status.tone, status.label), stageDots(card)),
    h('div', { class: 'task-card-title', text: card.title }),
    running.length ? ticker(running[0].id) : null,
    h('div', { class: 'task-card-meta' },
      showProject ? chip(projectName(card.project), 'project') : null,
      ...harnesses.map((name) => chip(harnessLabel(name), 'harness ' + name)),
      ...machines.map((name) => chip(name, 'chip-machine')),
      ...deploymentChips(card).map((c) => h('span', { class: 'chip xs ' + c.tone, title: c.title, text: c.label })),
      card.autopilot ? null : chip('Manual', 'muted'),
      h('span', { class: 'spacer' }),
      running.length && running[0].started_at ? elapsed(running[0].started_at, null, 'elapsed mono small') : ago(card.updated_at, 'ago small')));
  return link;
}

// ---------------------------------------------------------------- live tile
export function liveTile(job) {
  const tile = h('a', { class: 'live-tile', href: job.card_id ? '#/task/' + encodeURIComponent(job.card_id) + '?job=' + encodeURIComponent(job.id) : '#/live', data: { navItem: '', job: job.id } },
    h('div', { class: 'live-tile-head' },
      h('span', { class: 'live-stage', title: stageLabel(job.stage) }, icon(stageIcon(job.stage)), h('span', { text: stageLabel(job.stage) })),
      h('span', { class: 'spacer' }),
      job.started_at ? elapsed(job.started_at, null, 'elapsed mono') : null),
    h('div', { class: 'live-tile-title', text: job.task_title || job.title || 'Agent task' }),
    h('div', { class: 'live-tile-sub muted small', text: [job.title && job.title !== job.task_title && job.title !== stageLabel(job.stage) ? job.title : '', job.harness ? harnessLabel(job.harness) : 'Trusted checks', job.machine || workerMachine(job.worker_id)].filter(Boolean).join(' · ') }),
    ticker(job.id, { fallback: job.derived ? 'Running — live activity needs the updated controller' : '' }));
  return tile;
}

// ---------------------------------------------------------------- needs-you row
export function needsRow(item) {
  const target = item.card ? '#/task/' + encodeURIComponent(item.card.id) : '#/brainstorms/' + encodeURIComponent(item.draft.id);
  const actions = h('div', { class: 'needs-actions' });
  if (item.approval) {
    const approve = h('button', { class: 'btn primary sm', type: 'button', text: 'Approve' });
    const decline = h('button', { class: 'btn sm', type: 'button', text: 'Decline' });
    approve.addEventListener('click', async (event) => { event.preventDefault(); approve.disabled = decline.disabled = true; await decideApproval(item.card.run_id, item.approval, 'approve'); approve.disabled = decline.disabled = false; });
    decline.addEventListener('click', async (event) => { event.preventDefault(); approve.disabled = decline.disabled = true; await decideApproval(item.card.run_id, item.approval, 'reject'); approve.disabled = decline.disabled = false; });
    actions.append(approve, decline);
  } else if (item.retry) {
    const button = h('button', { class: 'btn sm', type: 'button' }, icon('refresh'), h('span', { text: 'Retry ' + laneLabel(item.retry.stage || item.card.lane) }));
    button.addEventListener('click', async (event) => { event.preventDefault(); button.disabled = true; await retryStage(item.card, item.retry); button.disabled = false; });
    actions.append(button);
  } else if (item.transition) {
    const button = h('button', { class: 'btn primary sm', type: 'button', text: transitionLabel(item.transition, item.card) });
    button.addEventListener('click', async (event) => { event.preventDefault(); button.disabled = true; await moveCard(item.card, item.transition); button.disabled = false; });
    actions.append(button);
  }
  actions.append(h('a', { class: 'btn ghost sm', href: target, text: 'Open' }));
  return h('div', { class: 'needs-row tone-' + item.tone, data: { navItem: '' }, tabIndex: 0 },
    statusDot(item.tone),
    h('div', { class: 'needs-main' },
      h('a', { class: 'needs-title', href: target, text: (item.card || item.draft).title }),
      h('div', { class: 'needs-reason' }, h('strong', { text: item.title }), item.reason ? h('span', { class: 'muted', text: ' — ' + short(item.reason, 220) }) : null),
      h('div', { class: 'muted small' }, projectName((item.card || item.draft).project))),
    actions);
}

export { isActiveCard };
