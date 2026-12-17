// Item lists for the ⋯ / right-click menus of tasks, brainstorms and projects.
// Items are rebuilt on every open from the latest state, and every lane move is server-checked.

import { state, setProject } from './store.js';
import { transitionLabel, laneLabel, cardAttention, draftAttention, isExternal, isHistory, stageLabel, canStopRun, restartableSteps, restartNoun } from './model.js';
import { stageIcon } from './ui.js';
import { moveCard, retryStage } from './actions.js';
import { editTaskDialog, renameDraftDialog, confirmDeleteCard, confirmDeleteDraft, confirmDeleteProject, confirmStopRun, confirmRestartStep } from './dialogs.js';
import { runAction } from './attention.js';

const ACTIVE = new Set(['planning', 'implementing', 'testing', 'reviewing', 'merging', 'deploying', 'queued']);

/** Open / Edit… / Move to ▸ / Retry / Restart on current settings / Stop this run / Delete for a task card. */
export function cardMenuItems(input, { onOpenPage = false, client = null } = {}) {
  const card = state.cards.get(input.id) || input;
  const items = [];
  if (!onOpenPage) items.push({ label: 'Open', icon: 'right', run: () => { location.hash = '#/task/' + encodeURIComponent(card.id); } });
  const readOnly = card.read_only || isExternal(card) || isHistory(card) || card.deleted_at;
  if (!readOnly) items.push({ label: 'Edit…', icon: 'file', run: () => editTaskDialog(card), disabled: card.lane === 'done', title: card.lane === 'done' ? 'Completed tasks can’t change' : '' });
  const lanes = (card.available_transitions || []).filter((lane) => lane !== card.lane || card.status === 'failed');
  // The controller explains every lane it refuses; the menu shows the ones an owner picks by hand (To do and Plan,
  // and Done once the work is verified), with the reason as their tooltip.
  const blocked = Object.entries(card.transition_blocked || {}).filter(([lane]) => !lanes.includes(lane) && lane !== card.lane
    && (lane === 'backlog' || lane === 'plan' || (lane === 'done' && card.status === 'verified')));
  if (!readOnly && (lanes.length || blocked.length)) {
    items.push('sep', { header: 'Move to' });
    for (const lane of lanes) items.push({ label: lane === card.lane ? transitionLabel(lane, card) : laneLabel(lane), icon: stageIcon(lane), indent: true, run: () => moveCard(card, lane) });
    for (const [lane, reason] of blocked.slice(0, 3)) items.push({ label: laneLabel(lane), icon: stageIcon(lane), indent: true, disabled: true, title: reason, run: () => {} });
  }
  const attention = cardAttention(card);
  const extra = (attention?.actions || []).filter((action) => action.path && !['retry', 'restart'].includes(action.id));
  const stoppable = !readOnly && card.run_id && (canStopRun(card) || ACTIVE.has(card.status));
  // RESTART-STEP-01: a running plan, implementation or review restarts on the current settings and keeps its work.
  // With the card's run loaded, every running agent step of it is offered, not only the one the card shows.
  const restartable = readOnly ? [] : restartableSteps(card, card.run_id ? state.runs.get(card.run_id)?.data : null);
  if (card.retry?.available || extra.length || stoppable || restartable.length) items.push('sep');
  if (card.retry?.available) items.push({ label: 'Retry ' + stageLabel(card.retry.stage || card.lane), icon: 'refresh', run: () => retryStage(card) });
  for (const action of extra) items.push({ label: action.label, icon: 'spark', run: () => runAction(action, { card, client }) });
  for (const step of restartable) {
    items.push({ label: 'Restart ' + (restartable.length > 1 ? (step.title ? '“' + step.title + '” ' : restartNoun(step.stage) + ' ') : '') + 'on current settings', icon: 'refresh',
      title: 'Stop the running ' + restartNoun(step.stage) + ', keep its work, and start it again with the current execution settings',
      run: () => confirmRestartStep(state.cards.get(card.id) || card, step) });
  }
  if (stoppable) items.push({ label: 'Stop this run', icon: 'stop', tone: 'danger', run: () => confirmStopRun(state.cards.get(card.id) || card) });
  if (!card.deleted_at) items.push('sep', { label: isExternal(card) || isHistory(card) ? 'Hide' : 'Delete', icon: 'trash', tone: 'danger', run: () => confirmDeleteCard(card) });
  return items;
}

/** Open / Rename… / attention actions / Delete for a brainstorm draft. */
export function draftMenuItems(input, { onOpenPage = false, client = null } = {}) {
  const draft = state.drafts.get(input.id)?.data || input;
  const items = [];
  if (!onOpenPage) items.push({ label: 'Open', icon: 'right', run: () => { location.hash = '#/brainstorms/' + encodeURIComponent(draft.id); } });
  if (draft.status !== 'committed') items.push({ label: 'Rename…', icon: 'file', run: () => renameDraftDialog(draft) });
  const attention = draftAttention(draft);
  // Attention actions; client ones (answer, reply, edit plan) open the brainstorm page and run there.
  const actions = (attention?.actions || []).filter((action) => !action.danger);
  if (actions.length) items.push('sep', ...actions.map((action) => ({ label: action.label, icon: 'spark', run: () => runAction(action, { draft, client }) })));
  items.push('sep', { label: 'Delete', icon: 'trash', tone: 'danger', run: () => confirmDeleteDraft(draft) });
  return items;
}

/** Edit… / Delete project for a Settings › Projects row. */
export function projectMenuItems(project) {
  const items = [];
  if (project.managed) items.push({ label: 'Edit…', icon: 'file', run: () => { location.hash = '#/settings/projects/' + encodeURIComponent(project.id); } });
  else if (project.catalog || project.history_only) items.push({ label: 'Connect repository…', icon: 'branch', run: () => { location.hash = '#/settings/projects/new'; } });
  items.push({ label: 'Show its tasks', icon: 'board', run: () => { setProject(project.id); location.hash = '#/board'; } });
  items.push('sep', { label: 'Delete project', icon: 'trash', tone: 'danger', run: () => confirmDeleteProject(project) });
  return items;
}

