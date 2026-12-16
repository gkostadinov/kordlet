// Shared building blocks: task cards, stage steppers, live tiles, activity tickers, needs-you rows.

import { h, fill, icon, pill, statusDot, elapsed, harnessLabel, chip, fmtDuration, short, stageIcon, ago, withMenu } from './ui.js';
import { state, on, latestActivity, projectName, workerMachine } from './store.js';
import { cardState, stageSteps, activityLine, eventActivity, isActiveCard, stageLabel, deploymentChips, cardAttention, cardIdea, ideaChipText, ideaState } from './model.js';
import { renderAttention, actionButton } from './attention.js';
import { cardMenuItems, draftMenuItems } from './menus.js';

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

// ---------------------------------------------------------------- idea chip
/**
 * The idea a card belongs to (docs/v2/ideas.md): its branch and how many of its cards landed. A link to the brainstorm
 * when `link` is set; nothing for a card of no idea.
 */
export function ideaChip(card, { link = false } = {}) {
  const summary = cardIdea(card, state.drafts.get(card?.idea_id)?.data, state.cards);
  if (!summary) return null;
  const text = ideaChipText(summary);
  const status = summary.status ? ideaState(summary.status) : null;
  const title = 'Idea branch ' + (summary.branch || '') + (Number.isInteger(summary.total) ? ': ' + summary.landed + ' of ' + summary.total + ' cards landed' : '') + (status ? ' · ' + status.label : '');
  const cls = 'chip idea' + (status && status.tone !== 'queued' ? ' ' + status.tone : '');
  return link ? h('a', { class: cls, href: '#/brainstorms/' + encodeURIComponent(summary.draftId), title }, icon('branch'), h('span', { text }))
    : h('span', { class: cls + ' xs', title, text });
}

// ---------------------------------------------------------------- task card
/**
 * Board card: the title is a stretched link (whole card opens the task) while the ⋯ menu and the
 * attention action stay real buttons above it. Right-click / ContextMenu key open the same menu.
 */
export function taskCard(card, { showProject = !state.project, draggable = false } = {}) {
  const status = cardState(card);
  const attention = cardAttention(card);
  const running = (card.active_jobs || []).filter((job) => job.status === 'running');
  const harnesses = [...new Set((card.active_jobs?.length ? card.active_jobs : [card.assignee]).map((item) => item?.harness).filter(Boolean))];
  const machines = [...new Set((card.active_jobs || []).map((job) => workerMachine(job.worker_id)).filter(Boolean))];
  const link = h('a', { class: 'task-card-title stretched', href: '#/task/' + encodeURIComponent(card.id), data: { navItem: '' }, text: card.title });
  link.draggable = false;
  const node = h('div', { class: 'task-card tone-' + status.tone + (attention && attention.level !== 'info' ? ' has-attention' : ''), data: { id: card.id }, draggable: draggable ? 'true' : null });
  const menu = withMenu(node, () => cardMenuItems(card));
  fill(node, 
    h('div', { class: 'task-card-top' }, pill(status.tone, status.label), stageDots(card), menu),
    link,
    running.length ? ticker(running[0].id) : null,
    attention && attention.level !== 'info' ? renderAttention(attention, { card }, { variant: 'badge' }) : null,
    h('div', { class: 'task-card-meta' },
      showProject ? chip(projectName(card.project), 'project') : null,
      ...harnesses.map((name) => chip(harnessLabel(name), 'harness ' + name)),
      ...machines.map((name) => chip(name, 'chip-machine')),
      ...deploymentChips(card).map((c) => h('span', { class: 'chip xs ' + c.tone, title: c.title, text: c.label })),
      ideaChip(card),
      card.autopilot ? null : chip('Manual', 'muted'),
      h('span', { class: 'spacer' }),
      running.length && running[0].started_at ? elapsed(running[0].started_at, null, 'elapsed mono small') : ago(card.updated_at, 'ago small')));
  return node;
}

// ---------------------------------------------------------------- live tile
export function liveTile(job) {
  const href = job.card_id ? '#/task/' + encodeURIComponent(job.card_id) + '?job=' + encodeURIComponent(job.id) : '#/live';
  const tile = h('div', { class: 'live-tile', data: { job: job.id } });
  const card = job.card_id ? state.cards.get(job.card_id) : null;
  const menu = card ? withMenu(tile, () => cardMenuItems(card)) : null;
  fill(tile, 
    h('div', { class: 'live-tile-head' },
      h('span', { class: 'live-stage', title: stageLabel(job.stage) }, icon(stageIcon(job.stage)), h('span', { text: stageLabel(job.stage) })),
      h('span', { class: 'spacer' }),
      job.started_at ? elapsed(job.started_at, null, 'elapsed mono') : null, menu),
    h('a', { class: 'live-tile-title stretched', href, data: { navItem: '' }, text: job.task_title || job.title || 'Agent task' }),
    h('div', { class: 'live-tile-sub muted small', text: [job.title && job.title !== job.task_title && job.title !== stageLabel(job.stage) ? job.title : '', job.harness ? harnessLabel(job.harness) : 'Trusted checks', job.machine || workerMachine(job.worker_id)].filter(Boolean).join(' · ') }),
    ticker(job.id, { fallback: job.derived ? 'Running — live activity needs the updated controller' : '' }));
  return tile;
}

// ---------------------------------------------------------------- needs-you row
/** Home "Needs you" row: what it is, what happened in plain words, and the fix right there. */
export function needsRow(item) {
  const record = item.card || item.draft;
  const ctx = item.card ? { card: item.card, jobId: item.attention.job_id } : { draft: item.draft };
  const target = item.card ? '#/task/' + encodeURIComponent(item.card.id) : '#/brainstorms/' + encodeURIComponent(item.draft.id);
  const attention = item.attention;
  const row = h('div', { class: 'needs-row tone-' + item.tone });
  const primary = attention.actions.filter((action) => action.primary);
  const inline = (primary.length ? primary : attention.actions.filter((action) => !action.danger).slice(0, 1));
  const menu = withMenu(row, () => [...(item.card ? cardMenuItems(item.card) : draftMenuItems(item.draft))]);
  fill(row, 
    statusDot(item.tone),
    h('div', { class: 'needs-main' },
      h('a', { class: 'needs-title', href: target, data: { navItem: '' }, text: record.title }),
      h('div', { class: 'needs-reason' }, h('strong', { text: attention.title }), attention.explanation ? h('span', { class: 'muted', text: ' — ' + short(attention.explanation, 240) }) : null),
      h('div', { class: 'muted small' }, projectName(record.project))),
    h('div', { class: 'needs-actions' }, inline.map((action) => actionButton(action, ctx)), menu));
  return row;
}

export { isActiveCard };
