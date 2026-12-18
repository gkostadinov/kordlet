// Owner actions. Each one is server-authoritative: the UI renders the controller's response
// (never an optimistic lane move) and keeps the idempotency key until a response confirms it,
// so retrying after an uncertain failure cannot duplicate work.

import { post, get, api, idemKey, settleKey, ApiError } from './api.js';
import { state, emit, putCard, loadBoard, loadCard, loadRun, loadSnapshot, putDraft, loadDraft, loadNodes, loadProjects, applyTranscript } from './store.js';
import { toast, uid } from './ui.js';
import { laneLabel, transitionLabel } from './model.js';

async function keyed(scope, signature, run) {
  const key = idemKey(scope, signature);
  const result = await run(key);
  settleKey(scope, signature);
  return result;
}

// ---------------------------------------------------------------- tasks
/**
 * mode: 'auto' (start now) · 'todo' (Add to To do, manual). `settings` are the Advanced choices the owner changed
 * (`publish_mode`, `pr_auto_merge`, `subagents`; docs/v2/ideas.md), sent only when present.
 */
export async function createTask({ project, text, mode = 'auto', harness = null, ciAutofix = null, title = null, targetBranch = null, settings = null }) {
  const description = text.trim();
  const body = {
    project, description,
    autopilot: mode === 'auto', start_immediately: mode === 'auto', lane: 'backlog',
  };
  // AUTO-TITLE-01: only a title the owner typed is sent; without one the controller makes a placeholder from the
  // description, and the task's plan names it.
  if (title && title.trim()) body.title = title.trim();
  if (harness) body.assignee = { harness };
  if (typeof ciAutofix === 'boolean') body.ci_autofix = ciAutofix;
  if (targetBranch) body.target_branch = targetBranch;
  for (const key of ['publish_mode', 'pr_auto_merge', 'subagents']) if (settings && key in settings) body[key] = settings[key];
  const card = await keyed('card', JSON.stringify(body), (idempotency_key) => post('/cards', { ...body, idempotency_key }));
  const value = card.card || card;
  putCard(value);
  loadBoard();
  return value;
}

export async function moveCard(card, lane) {
  if (!(card.available_transitions || []).includes(lane)) {
    const reason = card.transition_blocked?.[lane] || card.mutation_blocked || 'That move is not available right now.';
    toast(reason, 'warn');
    return null;
  }
  try {
    const result = await post('/cards/' + encodeURIComponent(card.id) + '/move', { lane });
    const value = result.card || result;
    putCard(value);
    if (value.run_id) loadRun(value.run_id);
    toast(lane === card.lane ? transitionLabel(lane, card) + ' requested' : 'Moved to ' + laneLabel(value.lane || lane), 'success');
    return value;
  } catch (error) {
    toast(error.message, 'error');
    loadBoard();
    return null;
  }
}

export async function updateCard(card, fields) {
  try {
    const result = await post('/cards/' + encodeURIComponent(card.id), fields);
    putCard(result.card || result);
    return result.card || result;
  } catch (error) { toast(error.message, 'error'); return null; }
}

export async function retryStage(card, retry = card.retry) {
  const runId = card.run_id;
  if (!runId || !retry?.job_id) return null;
  try {
    const result = await keyed('retry', runId + ':' + retry.job_id, (idempotency_key) =>
      post('/runs/' + encodeURIComponent(runId) + '/retry', { job_id: retry.job_id, idempotency_key }));
    if (result.ok !== true) throw new ApiError('The controller did not confirm the retry.');
    toast('Retry accepted for ' + laneLabel(retry.stage || card.lane) + '. Follow its progress live.', 'success');
    loadBoard(); loadRun(runId);
    return result;
  } catch (error) {
    toast(error.message + ' Retrying reuses the same request and will not duplicate work.', 'error');
    return null;
  }
}

export async function repairStage(runId, jobId) {
  try {
    const result = await keyed('repair', runId + ':' + jobId, (idempotency_key) =>
      post('/runs/' + encodeURIComponent(runId) + '/repair', { job_id: jobId, idempotency_key }));
    toast('Repair in Implement accepted.', 'success');
    loadBoard(); loadRun(runId);
    return result;
  } catch (error) { toast(error.message, 'error'); return null; }
}

/** Approve or decline a pending deploy approval. decision: 'approve' | 'reject' */
export async function decideApproval(runId, approval, decision) {
  try {
    const result = await post('/runs/' + encodeURIComponent(runId) + '/approvals/' + encodeURIComponent(approval.id), { decision });
    toast(decision === 'approve' ? 'Approved. Deploying to ' + approval.environment + '.' : 'Declined the ' + approval.environment + ' deploy.', 'success');
    loadBoard(); loadRun(runId);
    return result;
  } catch (error) { toast(error.message, 'error'); return null; }
}

/** Stop a run (owner only). With its card, the toast says what the card offers next and the card is re-read. */
export async function cancelRun(runId, { card = null } = {}) {
  try {
    await post('/runs/' + encodeURIComponent(runId) + '/cancel', {});
    toast(card ? 'Run stopped. You can change the target branch, move the task to To do, or start it again with Plan.'
      : 'Stop requested. Queued jobs are cancelled; running agents stop when they receive it.', 'success', card ? { timeout: 9000 } : undefined);
    loadBoard(); loadRun(runId);
    if (card) await loadCard(card.id).catch(() => null);
    return true;
  } catch (error) { toast(error.message, 'error'); return false; }
}

/**
 * RESTART-STEP-01: restart a running agent step on the current execution settings, keeping its work
 * (POST /runs/<id>/restart-step). The step goes back to the queue once its agent has stopped and saved its work.
 */
export async function restartStep(runId, step, { card = null } = {}) {
  try {
    const result = await post('/runs/' + encodeURIComponent(runId) + '/restart-step', { job_id: step.id });
    toast(result?.already ? 'This step is already restarting.'
      : 'Restart requested. The step keeps its work and starts again on the current settings once its agent stops.', 'success', { timeout: 9000 });
    loadBoard(); loadRun(runId);
    if (card) await loadCard(card.id).catch(() => null);
    return true;
  } catch (error) { toast(error.message, 'error'); return false; }
}

/**
 * CHAT-PROPOSALS-01: apply a task change an answer proposed (POST /runs/<id>/proposals/<proposal_id>/apply, owner
 * only). The controller checks it again first and refuses a stale one with the reason; nothing is applied then.
 */
export async function applyProposal(runId, proposal, { card = null } = {}) {
  try {
    const result = await post('/runs/' + encodeURIComponent(runId) + '/proposals/' + encodeURIComponent(proposal.id) + '/apply', {});
    toast(proposal.stops_running ? 'Applied. Running work stops as described; a moved step keeps its work.' : 'Applied.', 'success', { timeout: 7000 });
    return result;
  } catch (error) {
    toast(error.message, 'error');
    return null;
  } finally {
    loadBoard(); loadRun(runId);
    if (card) await loadCard(card.id).catch(() => null);
  }
}

/** CHAT-PROPOSALS-01: dismiss a pending proposal (POST /runs/<id>/proposals/<proposal_id>/cancel); nothing changes. */
export async function dismissProposal(runId, proposal) {
  try {
    const result = await post('/runs/' + encodeURIComponent(runId) + '/proposals/' + encodeURIComponent(proposal.id) + '/cancel', {});
    loadRun(runId);
    return result;
  } catch (error) { toast(error.message, 'error'); return null; }
}

export async function deleteCard(card) {
  try {
    const result = await keyed('delete', card.id, (idempotency_key) => post('/cards/' + encodeURIComponent(card.id) + '/delete', { idempotency_key }));
    const value = result.card || result;
    state.cards.delete(card.id);
    emit('board'); emit('needs');
    toast(value.deletion?.status === 'cancellation_requested' ? 'Moved to Trash. Running agents were asked to stop.' : 'Moved to Trash. Evidence is kept.', 'success',
      { action: { label: 'Undo', run: () => restoreCard(value) } });
    return value;
  } catch (error) { toast(error.message, 'error'); return null; }
}

/** Brainstorm Trash: hide or bring back a draft (its tasks already on the board are unaffected). */
export async function deleteDraft(draft) {
  try {
    const result = await keyed('bs-delete', draft.id, (idempotency_key) => post('/brainstorms/' + encodeURIComponent(draft.id) + '/delete', { idempotency_key }));
    state.brainstorms = state.brainstorms.filter((item) => item.id !== draft.id);
    state.drafts.delete(draft.id);
    emit('board'); emit('needs'); emit('drafts');
    toast('Brainstorm moved to Trash.', 'success', { action: { label: 'Undo', run: () => restoreDraft(result.draft || result || draft) } });
    return result;
  } catch (error) {
    toast(error.notFound ? 'Deleting brainstorms needs the updated controller.' : error.message, 'error');
    return null;
  }
}
export async function restoreDraft(draft) {
  try {
    const result = await keyed('bs-restore', draft.id, (idempotency_key) => post('/brainstorms/' + encodeURIComponent(draft.id) + '/restore', { idempotency_key }));
    putDraft(result.draft || result);
    toast('Brainstorm restored.', 'success');
    loadBoard(); emit('drafts');
    return result;
  } catch (error) { toast(error.message, 'error'); return null; }
}
export const loadDeletedDrafts = () => get('/brainstorms?deleted=1');

/** Project archive: hide a project and its tasks; workers stop using it. 409 = it still has active jobs. */
export async function deleteProject(project) {
  try {
    const result = await keyed('project-delete', project.id, (idempotency_key) => post('/projects/' + encodeURIComponent(project.id) + '/delete', { idempotency_key }));
    toast((project.name || project.id) + ' moved to Trash.', 'success', { action: { label: 'Undo', run: () => restoreProject(project) } });
    await loadProjects(); loadBoard();
    return result;
  } catch (error) {
    toast(error.notFound ? 'Deleting projects needs the updated controller.' : error.status === 409 ? 'Can’t delete yet: ' + error.message : error.message, 'error', { timeout: 12000 });
    return null;
  }
}
export async function restoreProject(project) {
  try {
    const result = await keyed('project-restore', project.id, (idempotency_key) => post('/projects/' + encodeURIComponent(project.id) + '/restore', { idempotency_key }));
    toast((project.name || project.id) + ' restored.', 'success');
    await loadProjects(); loadBoard();
    return result;
  } catch (error) { toast(error.message, 'error'); return null; }
}
export const loadArchivedProjects = () => get('/projects?archived=1');

export async function restoreCard(card) {
  try {
    const result = await keyed('restore', card.id, (idempotency_key) => post('/cards/' + encodeURIComponent(card.id) + '/restore', { idempotency_key }));
    const value = result.card || result;
    putCard(value);
    toast('Restored (paused). Restart it with a new Plan when ready.', 'success');
    loadBoard();
    return value;
  } catch (error) { toast(error.message, 'error'); return null; }
}

// ---------------------------------------------------------------- conversation
/**
 * Send a follow-up on a run. The message renders at once as pending, then reconciles
 * with the controller response (instant controller_live reply, or a queued answer job).
 */
export async function sendMessage(runId, text, kind = 'auto') {
  const value = text.trim();
  if (!value) return null;
  const list = state.pendingMessages.get(runId) || [];
  let item = list.find((entry) => entry.text === value && entry.status === 'failed');
  if (!item) { item = { localId: uid('msg'), text: value, status: 'sending', at: Date.now(), kind }; list.push(item); }
  item.status = 'sending'; item.error = null;
  state.pendingMessages.set(runId, list);
  emit('run:' + runId, state.runs.get(runId));
  try {
    const result = await keyed('message:' + runId, kind + '\u0000' + value, (idempotency_key) =>
      post('/runs/' + encodeURIComponent(runId) + '/messages', { text: value, kind, idempotency_key }));
    item.status = 'sent'; item.reply = result.message || null; item.job = result.job || null;
    const action = result.message?.action;
    if (action) toast(action.reason || (action.kind === 'merge' ? 'Merge request recorded.' : 'Follow-up task recorded.'), action.status === 'blocked' ? 'warn' : 'success');
    await loadRun(runId);
    return result;
  } catch (error) {
    item.status = 'failed'; item.error = error.message;
    emit('run:' + runId, state.runs.get(runId));
    return null;
  }
}

export function discardPending(runId, localId) {
  state.pendingMessages.set(runId, (state.pendingMessages.get(runId) || []).filter((item) => item.localId !== localId));
  emit('run:' + runId, state.runs.get(runId));
}

/** Steer a running agent. mode: 'queue' (at the agent's next step) · 'interrupt' (stop and redirect). */
export async function steerJob(jobId, text, mode = 'queue') {
  const value = text.trim();
  if (!value) return null;
  const list = state.localSteers.get(jobId) || [];
  let item = list.find((entry) => entry.text === value && entry.mode === mode && entry.status === 'failed');
  if (!item) { item = { localId: uid('steer'), text: value, mode, status: 'sending', at: Date.now() / 1000 }; list.push(item); }
  item.status = 'sending'; item.error = null;
  state.localSteers.set(jobId, list);
  emit('steers:' + jobId);
  try {
    const result = await keyed('steer:' + jobId, mode + '\u0000' + value, (idempotency_key) =>
      post('/jobs/' + encodeURIComponent(jobId) + '/steer', { text: value, mode, idempotency_key }));
    const steer = result.steer || {};
    // The controller records a pending bubble in the transcript; show it now (seq 0 lets the real entry win).
    applyTranscript([{ id: 'steer-' + steer.id, kind: 'user', job_id: jobId, steer_id: steer.id, text: steer.text || value, mode: steer.mode || mode,
      status: steer.status || 'pending', ts: item.at, seq: 0 }]);
    state.localSteers.set(jobId, (state.localSteers.get(jobId) || []).filter((entry) => entry !== item));
    emit('steers:' + jobId);
    return result;
  } catch (error) {
    item.status = 'failed';
    item.error = error.notFound ? 'Steering is not available on this controller yet.' : error.message;
    emit('steers:' + jobId);
    return null;
  }
}

export function discardSteer(jobId, localId) {
  state.localSteers.set(jobId, (state.localSteers.get(jobId) || []).filter((item) => item.localId !== localId));
  emit('steers:' + jobId);
}

/** Workspace-wide question with an instant controller answer. */
export async function askHub(text, project = null) {
  const body = { text: text.trim() };
  if (project) body.project = project;
  return keyed('ask', JSON.stringify(body) + '\u0000' + Math.floor(Date.now() / 600000), (idempotency_key) => post('/ask', { ...body, idempotency_key }));
}

// ---------------------------------------------------------------- dispatch
export async function setPaused(paused) {
  try {
    await post('/control', { paused });
    state.snapshot.paused = paused;
    emit('snapshot');
    toast(paused ? 'Dispatch paused. Running agents can finish; new jobs wait.' : 'Dispatch resumed.', 'success');
    loadSnapshot();
    return true;
  } catch (error) { toast(error.message, 'error'); return false; }
}

// ---------------------------------------------------------------- brainstorms
/** `settings` are the Advanced choices the owner changed from the project's (`advancedChanges`), sent only when present. */
export async function createBrainstorm({ project, idea, harness = null, settings = null }) {
  const body = { project, idea: idea.trim(), ...(settings || {}) };
  if (harness) body.brain_harness = harness;
  const draft = await keyed('brainstorm', JSON.stringify(body), (idempotency_key) => post('/brainstorms', { ...body, idempotency_key }));
  putDraft(draft);
  loadBoard();
  return draft;
}

export async function brainstormMessage(draft, { text = '', answers = {} }) {
  const body = { text, revision: draft.revision };
  if (Object.keys(answers).length) body.answers = answers;
  const result = await keyed('bs-message:' + draft.id, JSON.stringify(body), (idempotency_key) =>
    post('/brainstorms/' + encodeURIComponent(draft.id) + '/messages', { ...body, idempotency_key }));
  putDraft(result);
  loadBoard();
  return result;
}

export async function brainstormUpdate(draft, fields) {
  const body = { ...fields, revision: draft.revision };
  const result = await keyed('bs-update:' + draft.id, JSON.stringify(body), (idempotency_key) =>
    post('/brainstorms/' + encodeURIComponent(draft.id), { ...body, idempotency_key }));
  putDraft(result);
  return result;
}

export async function brainstormRetry(draft) {
  const body = { revision: draft.revision };
  const result = await keyed('bs-retry:' + draft.id, JSON.stringify(body), (idempotency_key) =>
    post('/brainstorms/' + encodeURIComponent(draft.id) + '/retry', { ...body, idempotency_key }));
  putDraft(result.draft || result);
  return result;
}

/**
 * The owner's change to a committed plan's idea (`POST /brainstorms/<id>/idea`): `{pr_auto_merge}` or `{ci_autofix}`,
 * or `{action}` (`retry` or `finish_without` with the `card_id`, `replan`, `abandon`).
 */
export async function ideaUpdate(draft, fields) {
  const body = { ...fields };
  const result = await keyed('idea:' + draft.id, JSON.stringify(body), (idempotency_key) =>
    post('/brainstorms/' + encodeURIComponent(draft.id) + '/idea', { ...body, idempotency_key }));
  if (result?.draft?.id || result?.id === draft.id) putDraft(result.draft || result);
  else loadDraft(draft.id);
  for (const card of result?.cards || []) putCard(card);
  loadBoard();
  return result;
}

export async function brainstormCommit(draft) {
  const body = { revision: draft.revision };
  const result = await keyed('bs-commit:' + draft.id, JSON.stringify(body), (idempotency_key) =>
    post('/brainstorms/' + encodeURIComponent(draft.id) + '/commit', { ...body, idempotency_key }));
  putDraft(result.draft);
  for (const card of result.created_cards || []) putCard(card);
  loadBoard();
  return result;
}

// ---------------------------------------------------------------- machines & settings
export async function setNodeEnabled(node, enabled) {
  try {
    await post('/nodes/' + encodeURIComponent(node.id), { enabled });
    toast(enabled ? 'New work allowed on ' + (node.machine || node.id) + '.' : (node.machine || node.id) + ' will stop taking new work; running jobs can finish.', 'success');
    loadNodes();
    return true;
  } catch (error) { toast(error.message, 'error'); return false; }
}

export async function removeNode(node) {
  try {
    await api('/nodes/' + encodeURIComponent(node.id), { method: 'DELETE' });
    toast('Enrollment revoked for ' + (node.machine || node.id) + '. Its history stays recorded.', 'success');
    loadNodes();
    return true;
  } catch (error) { toast(error.message, 'error'); return false; }
}

export async function enrollNode({ id, machine, projects }) {
  const body = { id, machine, projects };
  return post('/nodes', body);
}

/** The most jobs a machine runs at once (1-8), or null for as many as its worker offers. */
export async function setNodeMaxJobs(node, maxJobs) {
  try {
    await post('/nodes/' + encodeURIComponent(node.id), { max_jobs: maxJobs });
    toast((node.machine || node.id) + (maxJobs ? ' runs at most ' + maxJobs + (maxJobs === 1 ? ' job' : ' jobs') + ' at once.' : ' runs as many jobs as its worker offers.'), 'success');
    loadNodes();
    return true;
  } catch (error) { toast(error.message, 'error'); return false; }
}

export async function saveNodeProfile(node, { modes, profiles }) {
  const body = { modes, profiles };
  return keyed('node-profile:' + node.id, JSON.stringify(body), (idempotency_key) =>
    post('/nodes/' + encodeURIComponent(node.id) + '/permissions', { ...body, idempotency_key }));
}

export async function saveExecutionDefaults(defaults) {
  return keyed('exec-defaults', JSON.stringify(defaults), (idempotency_key) => post('/execution/defaults', { defaults, idempotency_key }));
}

export const loadExecutionDefaults = () => get('/execution/defaults');

export async function previewProject(repository) { return post('/projects/preview', { github_repo: repository }); }

export async function saveProject(existing, body) {
  const path = existing ? '/projects/' + encodeURIComponent(existing.id) : '/projects';
  return keyed('project:' + (existing?.id || 'new'), JSON.stringify(body), (idempotency_key) => post(path, { ...body, idempotency_key }));
}

export const loadTrash = (project) => get('/trash' + (project ? '?project=' + encodeURIComponent(project) : ''));
