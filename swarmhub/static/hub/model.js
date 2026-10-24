// Domain semantics derived from controller records: card status, stage steppers, "needs you",
// transition labels and one-line activity summaries. Pure functions; no DOM, no fetching.

import { firstSentence, short, harnessLabel, human, epochMs, fmtTokens } from './ui.js';

export const LANES = [
  { id: 'backlog', label: 'To do' },
  { id: 'plan', label: 'Plan' },
  { id: 'implement', label: 'Implement' },
  { id: 'test', label: 'Test' },
  { id: 'review', label: 'Review' },
  { id: 'done', label: 'Done' },
];
export const laneLabel = (id) => LANES.find((lane) => lane.id === id)?.label || (id === 'brainstorm' ? 'Brainstorming' : human(id));

export const STAGE_LABEL = { plan: 'Plan', implement: 'Implement', test: 'Test', review: 'Review', merge: 'Merge', deploy: 'Deploy', answer: 'Answer', health: 'Health' };
export const stageLabel = (stage) => STAGE_LABEL[stage] || human(stage);

const ACTIVE = { planning: 'Planning', implementing: 'Implementing', testing: 'Testing', reviewing: 'Reviewing', merging: 'Merging', deploying: 'Deploying' };
const STAGE_DONE = { planned: 'implement', implemented: 'test', tested: 'review', verified: 'done' };
export const TERMINAL_JOB = new Set(['succeeded', 'failed', 'cancelled', 'blocked', 'lost', 'skipped']);
export const TERMINAL_RUN = new Set(['completed', 'failed', 'cancelled', 'blocked']);

export const isHistory = (card) => card?.origin?.source === 'session_history' || card?.kind === 'session_history';
export const isExternal = (card) => !!card?.managed_externally;
export const isBrainstorm = (item) => item?.type === 'brainstorm' || item?.lane === 'brainstorm';
export const isActiveCard = (card) => !!ACTIVE[card?.status] || (card?.active_jobs || []).some((job) => job.status === 'running');

/** Tone vocabulary used everywhere: running · success · attention · failed · queued · idle · muted */
export function completionText(card) {
  const receipt = card?.completion;
  if (card?.publication?.status === 'merged') return card.publication.target_branch ? 'Merged into ' + card.publication.target_branch : 'Merged';
  if (receipt?.action === 'verify') return 'Verified';
  if (receipt?.action === 'merge') return receipt.target_branch ? 'Merged · ' + receipt.target_branch : 'Merged';
  if (receipt?.action === 'deploy') return 'Deployed';
  if (receipt?.action === 'externally_reported') return 'Reported done';
  return 'Done';
}

export function draftState(draft) {
  switch (draft?.status) {
    case 'thinking': return { tone: 'running', label: 'Thinking' };
    case 'needs_answers': return { tone: 'attention', label: 'Needs answers' };
    case 'needs_plan': return { tone: 'attention', label: 'Needs a plan' };
    case 'ready': return { tone: 'attention', label: 'Plan ready' };
    case 'committed': return { tone: 'success', label: 'Added to To do' };
    case 'blocked': return { tone: 'failed', label: 'Needs attention' };
    case 'failed': return { tone: 'failed', label: 'Failed' };
    default: return { tone: 'queued', label: human(draft?.status || 'draft') };
  }
}

/** { tone, label } for a card's current state. */
export function cardState(card) {
  if (!card) return { tone: 'idle', label: '' };
  if (card.deleted_at) return { tone: 'muted', label: 'In Trash' };
  if (card.restore_paused) return { tone: 'attention', label: 'Restored · paused' };
  if (isBrainstorm(card)) return draftState(card);
  if (card.status === 'waiting_dependencies') return { tone: 'queued', label: 'Waiting for prerequisite' };
  if (isHistory(card)) return { tone: 'muted', label: 'Imported history' };
  if (isExternal(card)) {
    if (card.status === 'externally_reported' || card.external_status === 'done') return { tone: 'success', label: 'Reported done · unverified' };
    if (card.external_status === 'active') return { tone: 'running', label: (ACTIVE[{ plan: 'planning', implement: 'implementing', test: 'testing', review: 'reviewing' }[card.external_stage]] || 'Working') + ' · external' };
    if (card.external_status === 'queued') return { tone: 'queued', label: 'Queued in Agent Hub' };
    return { tone: card.status === 'failed' ? 'failed' : 'attention', label: human(card.external_status || card.status) + ' · external' };
  }
  const recovery = card.recovery;
  if (recovery && recovery.status !== 'recovered' && card.status !== 'completed') {
    if (recovery.status === 'needs_owner') return { tone: 'attention', label: 'Needs your attention' };
    if (['queued', 'running', 'waiting'].includes(recovery.status)) return { tone: 'running', label: 'Recovering automatically' };
  }
  const ci = card.ci_recovery;
  if (ci && ci.status !== 'recovered' && card.status !== 'completed') {
    if (ci.status === 'needs_owner') return { tone: 'attention', label: 'CI needs attention' };
    if (['queued', 'running', 'waiting'].includes(ci.status)) return { tone: 'running', label: 'Repairing CI' };
  }
  if (ACTIVE[card.status]) {
    if (card.current_stage_started_at || (card.active_jobs || []).some((job) => job.status === 'running')) return { tone: 'running', label: ACTIVE[card.status] };
    if (card.current_stage_dispatched_at) return { tone: 'running', label: 'Starting agent' };
    return { tone: 'queued', label: 'Waiting for a worker' };
  }
  if (STAGE_DONE[card.status]) {
    const next = STAGE_DONE[card.status];
    if (card.status === 'verified' && card.transition_blocked?.done) return { tone: 'attention', label: 'Done is blocked' };
    return card.autopilot ? { tone: 'queued', label: 'Continuing to ' + laneLabel(next) } : { tone: 'attention', label: 'Ready for ' + laneLabel(next) };
  }
  if (card.status === 'queued' || card.queued_for_auto) return { tone: 'queued', label: 'Waiting for a worker' };
  if (card.status === 'blocked') return { tone: 'attention', label: 'Blocked' };
  if (card.status === 'failed') return { tone: 'failed', label: 'Failed' };
  if (card.status === 'completed') return { tone: 'success', label: completionText(card) };
  if (card.status === 'cancelled') return { tone: 'muted', label: 'Stopped' };
  return { tone: 'idle', label: 'Not started' };
}

// ---------------------------------------------------------------- transitions
export function transitionLabel(lane, card) {
  switch (lane) {
    case 'backlog': return 'Move to To do';
    case 'plan': return card?.run_id && !card?.restore_paused ? 'Restart from Plan' : card?.restore_paused ? 'Restart with a new Plan' : 'Start planning';
    case 'implement': return card?.lane === 'implement' ? 'Re-run Implement' : 'Implement';
    case 'test': return card?.lane === 'test' ? 'Re-run tests' : 'Run tests';
    case 'review': return card?.lane === 'review' ? 'Re-run review' : 'Request review';
    case 'done': return card?.completion_action === 'verify' ? 'Mark done' : card?.completion_action === 'deploy' ? 'Merge & deploy' : 'Merge';
    default: return 'Move to ' + laneLabel(lane);
  }
}

/** The forward-most allowed transition, i.e. the button the owner most likely wants. */
export function primaryTransition(card) {
  const allowed = card?.available_transitions || [];
  if (STAGE_DONE[card?.status] && allowed.includes(STAGE_DONE[card.status])) return STAGE_DONE[card.status];
  if ((!card?.run_id || card?.restore_paused) && allowed.includes('plan')) return 'plan';
  return null;
}

// ---------------------------------------------------------------- stage stepper
export const STEPS = ['backlog', 'plan', 'implement', 'test', 'review', 'publish', 'done'];
const LANE_INDEX = { backlog: 0, plan: 1, implement: 2, test: 3, review: 4, done: 6 };
const JOB_STEP = { plan: 'plan', implement: 'implement', test: 'test', review: 'review', merge: 'publish', deploy: 'publish' };

export function publishLabel(card) {
  return card?.completion_action === 'verify' ? 'Verify' : card?.completion_action === 'deploy' ? 'Deploy' : 'Merge';
}

/**
 * Stepper model for a card (+ optional run detail with jobs).
 * state: done · running · queued · failed · attention · current · pending · skipped
 */
export function stageSteps(card, run = null) {
  const labels = { backlog: 'To do', plan: 'Plan', implement: 'Implement', test: 'Test', review: 'Review', publish: publishLabel(card), done: 'Done' };
  const steps = STEPS.map((id) => ({ id, label: labels[id], state: 'pending', jobs: [], start: null, end: null, workers: [] }));
  const byId = Object.fromEntries(steps.map((step) => [step.id, step]));
  if (!card) return steps;
  const lane = card.lane || 'backlog';
  const index = LANE_INDEX[lane] ?? 0;
  const status = card.status;
  const set = (id, value) => { if (byId[id]) byId[id].state = value; };
  for (let i = 0; i < index; i++) steps[i].state = 'done';
  if (card.completion_action === 'verify') byId.publish.state = 'skipped';

  if (status === 'completed' || lane === 'done') {
    for (const step of steps) if (step.state !== 'skipped') step.state = 'done';
  } else if (status === 'merging' || status === 'deploying') {
    for (let i = 0; i <= 4; i++) steps[i].state = 'done';
    set('publish', 'running');
  } else if (ACTIVE[status]) {
    const stepId = { planning: 'plan', implementing: 'implement', testing: 'test', reviewing: 'review' }[status];
    set(stepId, cardState(card).tone === 'queued' ? 'queued' : 'running');
  } else if (STAGE_DONE[status]) {
    const current = { planned: 'plan', implemented: 'implement', tested: 'test', verified: 'review' }[status];
    for (let i = 0; i <= STEPS.indexOf(current); i++) if (steps[i].state !== 'skipped') steps[i].state = 'done';
    const next = STAGE_DONE[status] === 'done' ? (card.completion_action === 'verify' ? 'done' : 'publish') : STAGE_DONE[status];
    set(next, card.autopilot ? 'queued' : 'attention');
  } else if (status === 'failed') {
    set(lane === 'backlog' ? 'plan' : lane, 'failed');
  } else if (status === 'blocked' || card.recovery?.status === 'needs_owner') {
    const stage = JOB_STEP[card.recovery?.stage] || lane;
    // A block in a later stage (e.g. merge while the card sits in Review) implies earlier stages passed.
    for (let i = 0; i < STEPS.indexOf(stage); i++) if (steps[i].state === 'pending') steps[i].state = 'done';
    set(stage, 'attention');
  } else if (lane === 'backlog') {
    set('backlog', 'current');
  } else {
    set(lane, 'current');
  }

  // Enrich with real jobs of the current cycle when the run is loaded.
  if (run?.jobs?.length) {
    const cycle = run.cycle || 0;
    for (const job of run.jobs) {
      const stepId = JOB_STEP[job.stage];
      if (!stepId) continue;
      const step = byId[stepId];
      step.jobs.push(job);
      if ((job.cycle || 0) !== cycle) continue;
      const start = epochMs(job.started_at), end = epochMs(job.completed_at);
      if (start && (!step.start || start < step.start)) step.start = start;
      if (end && (!step.end || end > step.end)) step.end = end;
      const who = job.machine || job.worker_id;
      if (who && !step.workers.includes(who)) step.workers.push(who);
    }
    for (const step of steps) {
      const current = step.jobs.filter((job) => (job.cycle || 0) === cycle);
      if (current.some((job) => job.status === 'running')) { step.state = 'running'; step.end = null; }
      else if (current.length && current.some((job) => job.status === 'queued') && step.state === 'pending') step.state = 'queued';
      if (current.some((job) => job.status === 'running' || job.status === 'queued')) step.end = null;
    }
  }
  return steps;
}

// ---------------------------------------------------------------- needs you
/** Items that wait on the owner: failures, blocks, manual approvals, brainstorm questions. */
export function needsYou(cards, drafts = []) {
  const items = [];
  for (const card of cards) {
    if (card.deleted_at || isExternal(card) || isHistory(card)) continue;
    for (const approval of card.pending_approvals || []) {
      items.push({ card, tone: 'attention', title: 'Approve ' + human(approval.environment) + ' deploy', reason: 'Deploy ' + String(approval.head || '').slice(0, 8) + ' to ' + approval.environment + '?', approval });
    }
    if (card.status === 'completed') continue;
    const state = cardState(card);
    const primary = primaryTransition(card);
    if (card.restore_paused) { items.push({ card, tone: 'attention', title: 'Restored paused', reason: 'Restart it with a new Plan when ready.', transition: 'plan' }); continue; }
    if (card.recovery?.status === 'needs_owner') {
      items.push({ card, tone: 'attention', title: stageLabel(card.recovery.stage || card.lane) + ' needs you', reason: card.recovery.summary || card.summary, retry: card.retry?.available ? card.retry : null });
      continue;
    }
    if (card.ci_recovery?.status === 'needs_owner') { items.push({ card, tone: 'attention', title: 'CI needs attention', reason: card.ci_recovery.summary }); continue; }
    if (card.status === 'failed') { items.push({ card, tone: 'failed', title: laneLabel(card.lane) + ' failed', reason: card.summary, retry: card.retry?.available ? card.retry : null }); continue; }
    if (card.status === 'blocked') { items.push({ card, tone: 'attention', title: 'Blocked in ' + laneLabel(card.lane), reason: card.summary || card.dependency_blocked_reason, retry: card.retry?.available ? card.retry : null }); continue; }
    if (card.status === 'verified' && card.transition_blocked?.done) { items.push({ card, tone: 'attention', title: 'Ready, but Done is blocked', reason: card.transition_blocked.done }); continue; }
    if (state.tone === 'attention' && primary) items.push({ card, tone: 'attention', title: state.label, reason: card.summary, transition: primary });
  }
  for (const draft of drafts) {
    if (draft.status === 'needs_answers') items.push({ draft, tone: 'attention', title: 'Brainstorm has questions', reason: draft.commit_blocked_reason || 'Answer the clarification questions to continue.' });
    else if (draft.status === 'ready' || draft.can_commit) items.push({ draft, tone: 'attention', title: 'Plan ready to add', reason: (draft.task_count ? draft.task_count + ' tasks · ' : '') + 'Review the plan and add it to To do.' });
    else if (draft.status === 'blocked' || draft.status === 'failed') items.push({ draft, tone: 'failed', title: 'Brainstorm needs attention', reason: draft.commit_blocked_reason || 'The planning round did not finish.' });
  }
  return items;
}

// ---------------------------------------------------------------- activity lines
/** Pretty tool name: "shell" → "Bash"-like labels stay as reported, edits read "Edit". */
export function toolName(entry) {
  const name = entry?.tool?.name || (entry?.kind === 'command' ? 'Run' : 'Tool');
  return { shell: 'Shell', edit: 'Edit', web_search: 'Search' }[name] || name;
}

/** Compact one-line summary of a transcript entry, for tickers and tiles. */
export function activityLine(entry) {
  if (!entry) return null;
  switch (entry.kind) {
    case 'tool': {
      const files = entry.files?.length ? entry.files.map((file) => file.path).join(', ') : '';
      return { kind: 'tool', status: entry.status, label: toolName(entry), text: short(entry.tool?.title || files || '', 160) };
    }
    case 'command': return { kind: 'tool', status: entry.status, label: 'Run', text: short(entry.tool?.title || entry.text || '', 160) };
    case 'message': return { kind: 'message', label: '', text: firstSentence(entry.text) };
    case 'reasoning': return { kind: 'reasoning', label: 'Thinking', text: firstSentence(entry.text, 120) };
    case 'todo': {
      const items = entry.items || [];
      const done = items.filter((item) => item.done).length;
      const next = items.find((item) => !item.done);
      return { kind: 'todo', label: 'Todo ' + done + '/' + items.length, text: next ? short(next.text, 120) : 'All done' };
    }
    case 'user': return { kind: 'user', label: 'You →', text: short(entry.text, 140) };
    case 'result': return { kind: 'result', label: 'Turn finished', text: usageText(entry.usage) };
    case 'error': return { kind: 'error', label: 'Error', text: short(entry.text, 160) };
    case 'system': return { kind: 'system', label: '', text: short(entry.text, 160) };
    default: return { kind: 'system', label: human(entry.kind), text: short(entry.text, 140) };
  }
}

export function usageText(usage) {
  if (!usage) return '';
  const parts = [];
  if (Number.isFinite(usage.input_tokens)) parts.push(fmtTokens(usage.input_tokens) + ' in');
  if (Number.isFinite(usage.output_tokens)) parts.push(fmtTokens(usage.output_tokens) + ' out');
  if (Number.isFinite(usage.total_cost_usd)) parts.push('$' + usage.total_cost_usd.toFixed(usage.total_cost_usd < 1 ? 3 : 2));
  return parts.join(' · ');
}

/** When the controller has no transcript feed, summarize the newest recorded event for a job. */
export function eventActivity(event) {
  if (!event) return null;
  const data = event.data || {};
  switch (event.kind) {
    case 'worker.command.started': return { kind: 'tool', status: 'running', label: 'Run', text: [data.stage, data.manager, data.path].filter(Boolean).join(' · ') };
    case 'worker.command.completed': return { kind: 'tool', status: data.returncode === 0 ? 'ok' : 'error', label: 'Run', text: [data.stage, data.manager].filter(Boolean).join(' · ') + (Number.isInteger(data.returncode) ? ' · exit ' + data.returncode : '') };
    case 'worker.session.started': return { kind: 'system', label: '', text: harnessLabel(data.harness) + ' session started' };
    case 'worker.progress': return { kind: 'system', label: '', text: 'Working · ' + (data.events_seen ? data.events_seen + ' agent events' : human(data.event_type || 'progress')) };
    case 'job.started': return { kind: 'system', label: '', text: 'Started on ' + (data.machine || data.worker_id || 'a worker') };
    default: return { kind: 'system', label: '', text: human(event.kind.replaceAll('.', ' ')) };
  }
}

// ---------------------------------------------------------------- jobs
export function jobTone(status) {
  return { running: 'running', succeeded: 'success', failed: 'failed', lost: 'failed', blocked: 'attention', cancelled: 'muted', queued: 'queued', skipped: 'muted' }[status] || 'queued';
}
export const jobStatusLabel = (status) => ({ running: 'Running', succeeded: 'Succeeded', failed: 'Failed', lost: 'Lost', blocked: 'Blocked', cancelled: 'Cancelled', queued: 'Queued' }[status] || human(status));

/** Session resume details from a job result or ActiveJob. */
export function sessionInfo(job, active = null) {
  const session = job?.result?.data?.session || null;
  const links = active?.links || job?.links || {};
  const id = session?.session_id || session?.id || active?.session_id || job?.result?.session_id || job?.session_id || null;
  if (!id && !links.remote_url) return null;
  const harness = session?.harness || active?.harness || job?.harness;
  const command = session?.copy_command || links.resume_command || (session?.resume_argv ? session.resume_argv.join(' ') : !id ? '' : harness === 'claude' ? 'claude --resume ' + id : 'codex resume ' + id);
  return { id, harness, command, machine: links.machine || session?.machine || active?.machine || job?.machine || job?.worker_id || '',
    hint: session?.desktop_hint || '', appUrl: links.app_url || null, remoteUrl: links.remote_url || null };
}

export function deploymentChips(card) {
  const byEnv = new Map();
  for (const deployment of card?.deployments || []) byEnv.set(deployment.environment, deployment);
  const chips = [...byEnv.values()].map((deployment) => ({
    environment: deployment.environment,
    tone: deployment.status === 'healthy' ? 'success' : deployment.status === 'failed' ? 'failed' : deployment.status === 'running' || deployment.status === 'deploying' ? 'running' : 'attention',
    label: human(deployment.environment) + ' ' + (deployment.status === 'healthy' ? '✓' : deployment.status === 'failed' ? '✗' : '…'),
    title: human(deployment.environment) + ': ' + human(deployment.status || 'unknown'),
  }));
  for (const approval of card?.pending_approvals || card?.approvals?.filter((item) => item.status === 'pending') || []) {
    if (!chips.some((chip) => chip.environment === approval.environment && chip.tone === 'success')) {
      chips.push({ environment: approval.environment, tone: 'attention', label: human(approval.environment) + ' ⏳', title: human(approval.environment) + ': awaiting your approval' });
    }
  }
  return chips;
}
