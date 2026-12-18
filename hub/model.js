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
  // EMPTY-TARGET-PR-01: a task without a target branch opened a pull request and merged nothing.
  if (receipt?.action === 'pull_request') return 'Pull request opened' + (receipt.pr_number ? ' · #' + receipt.pr_number : '');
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
  // A linked task carrying this one forward outranks the stop that started it.
  const ci = card.ci_recovery;
  const updating = String(ci?.reason_code || '').startsWith('destination_update');
  // DEST-UPDATE-01: another change merges into the same branch first; this one is brought up to date after it.
  if (ci && card.status !== 'completed' && ci.status === 'waiting' && ci.reason_code === 'destination_update_waiting') {
    return { tone: 'queued', label: 'Waiting for another merge' };
  }
  if (ci && card.status !== 'completed' && ['queued', 'running', 'waiting'].includes(ci.status)) {
    return { tone: 'running', label: updating ? 'Bringing up to date' : 'Repairing CI' };
  }
  const recovery = card.recovery;
  if (recovery && recovery.status !== 'recovered' && card.status !== 'completed') {
    if (recovery.status === 'needs_owner') return { tone: 'attention', label: 'Needs your attention' };
    if (['queued', 'running', 'waiting'].includes(recovery.status)) return { tone: 'running', label: 'Recovering automatically' };
  }
  if (ci && ci.status === 'needs_owner' && card.status !== 'completed') {
    return { tone: 'attention', label: updating ? 'Update needs attention' : 'CI needs attention' };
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

/**
 * The queued or running steps that hold a card's run (the controller's `active_step`, or every one in the loaded
 * run). While there is one only Auto/Manual can change, and the card moves only after it finishes or the run stops.
 */
export function holdingSteps(card, run = null) {
  const jobs = run && card?.run_id && run.id === card.run_id ? (run.jobs || []).filter((job) => job.status === 'running' || job.status === 'queued') : [];
  if (jobs.length) return [...jobs.filter((job) => job.status === 'running'), ...jobs.filter((job) => job.status === 'queued')];
  return card?.active_step ? [card.active_step] : [];
}

/** Whether the owner should be offered "Stop this run": a step holds it, and it is not one that publishes. */
export function canStopRun(card, run = null) {
  if (!card?.run_id || card.read_only || card.deleted_at || card.lane === 'done') return false;
  const steps = holdingSteps(card, run);
  return steps.length > 0 && !steps.some((step) => step.stage === 'merge' || step.stage === 'deploy');
}

/** RESTART-STEP-01: the stages the owner may restart: agent steps, which publish nothing. */
export const RESTARTABLE_STAGES = ['plan', 'implement', 'review'];
const RESTART_NOUN = { plan: 'plan', implement: 'implementation', review: 'review' };
/** RESTART-STEP-01: the step as a restart names it ("implementation", "plan", "review"). */
export const restartNoun = (stage) => RESTART_NOUN[stage] || 'step';

/**
 * RESTART-STEP-01: the running plan, implementation or review steps of a card's run the owner may restart on the
 * current execution settings (POST /runs/<id>/restart-step). The controller checks again and says why it refuses.
 */
export function restartableSteps(card, run = null) {
  if (!card?.run_id || card.read_only || card.deleted_at || card.lane === 'done') return [];
  return holdingSteps(card, run).filter((step) => step?.id && step.status === 'running' && RESTARTABLE_STAGES.includes(step.stage));
}

/** RESTART-STEP-01: what the restart confirmation says about one running step. */
export function restartStepLines(step, who = '') {
  const stage = stageLabel(step.stage);
  const running = stage + ' is running' + (who ? ' (' + who + ')' : '') + '.';
  const kept = step.stage === 'implement'
    ? 'It stops now, its unfinished changes are saved as a checkpoint, and it starts again from that checkpoint.'
    : 'It stops now and starts again. A ' + restartNoun(step.stage) + ' changes no files, so nothing is lost.';
  return [
    running + ' ' + kept,
    'The new attempt uses the current execution settings, such as a model you changed on the Machines page, with the same agent unless you pinned another one on the task. It does not use up one of the step’s attempts.',
    'If the step finishes before its agent stops, its result is kept and it does not restart.',
  ];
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

// ---------------------------------------------------------------- attention
// Every state that needs the owner carries its own fix. The controller sends
// `attention = {level, title, explanation, detail?, actions:[...]}` on cards and drafts; when an
// older controller omits it, an equivalent block is derived here from retry/recovery/transitions.
// Action shape: {id, label, primary?, danger?, confirm?, method?, path?, body?, client?}

const RECOVERY_EXPLANATION = {
  authority_required: 'The agent stopped because it needed a permission or shared lock it could not get (for example a lock left behind on a machine). Nothing was lost: retrying runs the stage again from its last checkpoint.',
  recovery_configuration_or_checkpoint_invalid: 'Automatic recovery could not find a valid checkpoint or configuration to resume from, so Kordlet stopped instead of guessing. Retry runs the stage again; if it fails the same way, check the project and machine setup.',
  login_required: 'The agent CLI on the worker is signed out. Sign it in on that machine, then retry.',
  harness_unavailable: 'No machine with the required agent is available right now. Bring a worker online (Machines), then retry.',
  worker_lost: 'The machine running this stage stopped responding. Retry runs the stage again on an available machine.',
  recovery_target_unavailable: 'Kordlet tried to hand the step to another machine, but none that can run it was free, so it paused the task. Retry runs it again.',
  budget_exhausted: 'Automatic retries used up their budget without success, so Kordlet needs you to decide what happens next.',
};
const RECOVERY_DEFAULT = 'Kordlet stopped retrying this stage automatically and needs you to decide what happens next.';

function cardActions(card, { retryLabel = true } = {}) {
  const actions = [];
  const id = encodeURIComponent(card.id);
  if (card.retry?.available && card.retry.job_id && card.run_id) {
    actions.push({ id: 'retry', label: retryLabel ? 'Retry ' + stageLabel(card.retry.stage || card.lane) : 'Retry', primary: true,
      method: 'POST', path: '/runs/' + encodeURIComponent(card.run_id) + '/retry', body: { job_id: card.retry.job_id } });
  }
  if (card.recovery?.next_action === 'repair' && card.recovery.job_id && card.run_id) {
    actions.push({ id: 'repair', label: 'Repair in Implement', primary: !actions.length, method: 'POST', path: '/runs/' + encodeURIComponent(card.run_id) + '/repair', body: { job_id: card.recovery.job_id } });
  }
  if (card.recovery?.next_action === 'settings') actions.push({ id: 'machines', label: 'Open Machines', client: 'open-machines', primary: !actions.length });
  if (card.run_id) actions.push({ id: 'agents', label: 'See what happened', client: 'open-agents' });
  if ((card.available_transitions || []).includes('plan') && card.run_id) {
    actions.push({ id: 'restart', label: 'Restart from Plan', method: 'POST', path: '/cards/' + id + '/move', body: { lane: 'plan' },
      confirm: 'Start a new run from Plan? The current run stops and stays in the task history.', primary: !actions.some((a) => a.primary) });
  }
  if (!card.read_only && card.lane !== 'done') actions.push({ id: 'edit', label: 'Edit task…', client: 'edit-task' });
  actions.push({ id: 'delete', label: isExternal(card) || isHistory(card) ? 'Hide' : 'Delete task', client: 'delete-task', danger: true });
  return actions;
}

/** Attention for a card (server-provided or derived), or null when nothing waits on the owner. */
export function cardAttention(card) {
  if (!card || card.deleted_at) return null;
  if (card.attention && typeof card.attention === 'object') return normalizeAttention(card.attention);
  if (isExternal(card) || isHistory(card)) return null;
  // A controller that sends `attention: null` has judged failures and approvals itself; only
  // informational next steps (restore, manual hand-off, blocked Done) are added client-side then.
  const serverJudged = Object.prototype.hasOwnProperty.call(card, 'attention');
  const id = encodeURIComponent(card.id);
  const approval = (card.pending_approvals || [])[0];
  if (approval && card.run_id && !serverJudged) {
    const path = '/runs/' + encodeURIComponent(card.run_id) + '/approvals/' + encodeURIComponent(approval.id);
    return { level: 'warning', title: 'Approve the ' + approval.environment + ' deploy',
      explanation: 'The verified commit ' + String(approval.head || '').slice(0, 8) + ' is ready for ' + approval.environment + '. Nothing deploys there until you approve.',
      actions: [{ id: 'approve', label: 'Approve', primary: true, method: 'POST', path, body: { decision: 'approve' } },
        { id: 'decline', label: 'Decline', method: 'POST', path, body: { decision: 'reject' } }] };
  }
  if (card.status === 'completed') return null;
  if (card.restore_paused) {
    return { level: 'info', title: 'Restored and paused', explanation: 'This task came back from Trash with automatic work off. Restart it with a new Plan when you are ready.',
      actions: [{ id: 'restart', label: 'Restart with a new Plan', primary: true, method: 'POST', path: '/cards/' + id + '/move', body: { lane: 'plan' } },
        { id: 'edit', label: 'Edit task…', client: 'edit-task' }, { id: 'delete', label: 'Delete task', client: 'delete-task', danger: true }] };
  }
  const recovery = card.recovery?.status === 'needs_owner' ? card.recovery : card.ci_recovery?.status === 'needs_owner' ? card.ci_recovery : null;
  if (recovery && !serverJudged) {
    const stage = stageLabel(recovery.stage || card.lane);
    return { level: card.status === 'failed' ? 'error' : 'warning', title: (card.ci_recovery === recovery ? 'CI repair' : stage) + ' stopped and needs you',
      explanation: RECOVERY_EXPLANATION[recovery.reason_code] || RECOVERY_DEFAULT,
      detail: [recovery.summary, recovery.reason_code ? 'Reason: ' + recovery.reason_code : '', recovery.last_failure_category ? 'Category: ' + recovery.last_failure_category : '',
        Number.isInteger(recovery.attempt) && recovery.limit ? 'Automatic attempts: ' + recovery.attempt + ' of ' + recovery.limit : ''].filter(Boolean).join('\n'),
      actions: cardActions(card) };
  }
  if (card.status === 'failed' && !serverJudged) {
    return { level: 'error', title: laneLabel(card.lane) + ' failed', explanation: card.summary ? firstSentence(card.summary, 240) : 'The stage failed.',
      detail: card.summary || '', actions: cardActions(card) };
  }
  if (card.status === 'blocked' && !serverJudged) {
    return { level: 'warning', title: 'Stopped in ' + laneLabel(card.lane), explanation: card.dependency_blocked_reason || (card.summary ? firstSentence(card.summary, 240) : 'Work stopped and needs a decision.'),
      detail: card.summary || '', actions: cardActions(card) };
  }
  if (card.status === 'verified' && card.transition_blocked?.done) {
    return { level: 'warning', title: 'Verified, but Done is blocked', explanation: card.transition_blocked.done,
      actions: [{ id: 'agents', label: 'See the evidence', client: 'open-evidence', primary: true }, { id: 'edit', label: 'Edit task…', client: 'edit-task' }] };
  }
  if (card.status === 'waiting_dependencies') {
    return { level: 'info', title: 'Waiting for a prerequisite', explanation: card.dependency_blocked_reason || 'This task starts after the tasks it depends on are verified.',
      actions: [{ id: 'dependency', label: 'Open prerequisite', client: 'open-dependency', primary: true }, { id: 'edit', label: 'Edit task…', client: 'edit-task' },
        { id: 'delete', label: 'Delete task', client: 'delete-task', danger: true }] };
  }
  const next = primaryTransition(card);
  if (next && STAGE_DONE[card.status] && !card.autopilot) {
    return { level: 'info', title: 'Ready for ' + laneLabel(next), explanation: 'This task is in Manual mode, so it waits for you after each stage.',
      actions: [{ id: 'next', label: transitionLabel(next, card), primary: true, method: 'POST', path: '/cards/' + id + '/move', body: { lane: next } },
        { id: 'agents', label: 'Review the work', client: 'open-agents' }] };
  }
  return null;
}

/** Attention for a brainstorm draft (server-provided or derived). */
export function draftAttention(draft) {
  if (!draft || draft.deleted_at) return null;
  if (draft.attention && typeof draft.attention === 'object') return normalizeAttention(draft.attention);
  const id = encodeURIComponent(draft.id);
  const tasks = draft.plan?.tasks?.length ?? draft.task_count ?? 0;
  if (draft.status === 'blocked' || draft.status === 'failed' || draft.failure) {
    const actions = [];
    if (draft.retry?.available) actions.push({ id: 'retry', label: 'Retry the reply', primary: true, method: 'POST', path: '/brainstorms/' + id + '/retry', body: { revision: draft.revision } });
    else if (draft.retry === undefined) actions.push({ id: 'open', label: 'Open to retry', primary: true, client: 'open' });   // thin board projection
    actions.push({ id: 'reply', label: 'Send a new message', client: 'focus-composer', primary: !actions.length });
    actions.push({ id: 'delete', label: 'Delete brainstorm', client: 'delete-brainstorm', danger: true });
    return { level: 'error', title: 'The lead agent’s reply did not finish',
      explanation: 'There is no new plan from that round. Retry runs the same round again, or send a new message to continue the discussion.' + (tasks ? ' The last saved plan (' + tasks + ' tasks) is unchanged.' : ''),
      detail: [draft.failure?.summary, draft.failure?.reason_code ? 'Reason: ' + draft.failure.reason_code : '', draft.commit_blocked_reason].filter(Boolean).join('\n'), actions };
  }
  if (draft.status === 'needs_answers') {
    const open = (draft.questions || []).filter((q) => q.required && (draft.answers || {})[q.id] === undefined).length;
    return { level: 'warning', title: 'The lead agent has questions',
      explanation: open ? 'Answer ' + open + ' required question' + (open === 1 ? '' : 's') + ' so it can finish the plan.' : (draft.commit_blocked_reason || 'Answer the clarification questions so it can finish the plan.'),
      actions: [{ id: 'answer', label: 'Answer questions', primary: true, client: 'scroll-questions' }, { id: 'reply', label: 'Reply instead', client: 'focus-composer' }] };
  }
  if (draft.can_commit || draft.status === 'ready') {
    return { level: 'info', title: 'Plan ready to add', explanation: (tasks ? tasks + ' task' + (tasks === 1 ? '' : 's') + '. ' : '') + 'Review the plan, then add it to To do. Nothing starts until you do.',
      actions: [{ id: 'commit', label: tasks ? 'Add ' + tasks + ' task' + (tasks === 1 ? '' : 's') + ' to To do' : 'Add to To do', primary: true, method: 'POST', path: '/brainstorms/' + id + '/commit', body: { revision: draft.revision } },
        { id: 'edit-plan', label: 'Edit plan', client: 'edit-plan' }] };
  }
  if (draft.status === 'needs_plan') {
    return { level: 'warning', title: 'No plan yet', explanation: draft.commit_blocked_reason || 'Ask the lead agent for a plan, or write one yourself.',
      actions: [{ id: 'reply', label: 'Ask for a plan', primary: true, client: 'focus-composer' }, { id: 'edit-plan', label: 'Edit plan', client: 'edit-plan' }] };
  }
  return null;
}

function normalizeAttention(value) {
  const actions = Array.isArray(value.actions) ? value.actions.filter((action) => action && action.label && (action.path || action.client)) : [];
  const causes = Array.isArray(value.causes) ? value.causes.filter((item) => item && item.step && item.text) : [];
  const progress = value.progress && typeof value.progress === 'object' ? value.progress : null;
  return { level: ['error', 'warning', 'info'].includes(value.level) ? value.level : 'warning', title: String(value.title || 'Needs your attention'),
    explanation: String(value.explanation || ''), detail: value.detail ? String(value.detail) : '', job_id: value.job_id || null, actions,
    ...(causes.length ? { causes } : {}), ...(progress ? { progress } : {}) };
}

export const attentionTone = (attention) => ({ error: 'failed', warning: 'attention', info: 'running' }[attention?.level] || 'attention');

/** Items that wait on the owner, each with its attention block. */
export function needsYou(cards, drafts = []) {
  const items = [];
  for (const card of cards) {
    const attention = cardAttention(card);
    if (attention && (attention.level !== 'info' || attention.actions.some((a) => a.primary && a.path))) items.push({ card, attention, tone: attentionTone(attention) });
  }
  for (const draft of drafts) {
    const attention = draftAttention(draft);
    if (attention && (attention.level !== 'info' || attention.actions.some((a) => a.primary))) items.push({ draft, attention, tone: attentionTone(attention) });
  }
  const rank = { error: 0, warning: 1, info: 2 };
  return items.sort((a, b) => rank[a.attention.level] - rank[b.attention.level]);
}

// ---------------------------------------------------------------- activity lines
/** Pretty tool name: "shell" → "Bash"-like labels stay as reported, edits read "Edit". */
export function toolName(entry) {
  const name = entry?.tool?.name || (entry?.kind === 'command' ? 'Run' : 'Tool');
  return { shell: 'Shell', edit: 'Edit', web_search: 'Search' }[name] || name;
}

// Shell rows. Agents start most shell commands with `cd <their worktree> &&`, so a row cut to one line showed only the
// path. A shell row shows the command without those prefixes, the directory they lead to beside it, and the agent's
// description of the call (Claude Code's Bash tool sends one) above it; the expanded input keeps the whole command.
// Mission control and the phone (`web/src/transcript/model.js`) have the same rules, and
// `web/src/transcript/command.test.js` runs one table against both.

/** Tool names whose title is a shell command (Claude's and Paseo's `Bash`, Codex's `shell`, as the worker titles them). */
const SHELL_TOOLS = new Set(['bash', 'shell', 'exec_command', 'local_shell']);

/** One plain `cd <dir> &&` (or `cd <dir>;`) at the start of a command: one bare or quoted word, nothing the shell
 * would expand or read specially (no `$`, backquote, backslash, glob, brace, history or comment character, no
 * redirection). */
const CD_PREFIX = /^cd[ \t]+('[^']*'|"[^"$`\\!]*"|[^\s'"$`\\;&|<>(){}[\]*?!#]+)[ \t]*(?:&&|;)\s*/;

/** A command without its plain `cd <dir> &&` prefixes, and the directory they lead to (empty when there is none). A
 * subshell, `pushd`, `cd -`, a `cd` with `||`, in a pipeline or to a computed path is no plain prefix: the command is
 * answered as it is. */
export function splitCd(text) {
  const whole = String(text ?? '');
  let rest = whole.trimStart();
  let dir = '';
  for (let m = CD_PREFIX.exec(rest); m; m = CD_PREFIX.exec(rest)) {
    const target = /^['"]/.test(m[1]) ? m[1].slice(1, -1) : m[1];
    if (!target || target.startsWith('-')) break;
    dir = !dir || /^[/~]/.test(target) ? target : dir.replace(/\/+$/, '') + '/' + target;
    rest = rest.slice(m[0].length);
  }
  if (!dir || !rest.trim() || /^[;&|)]/.test(rest)) return { command: whole, dir: '' };
  return { command: rest.trimEnd(), dir };
}

/** A directory as a row shows it: an absolute path by its last two parts, a shorter or relative one whole. */
export function shortDir(dir) {
  const parts = String(dir ?? '').split('/').filter(Boolean);
  return /^[/~]/.test(dir) && parts.length > 2 ? '…/' + parts.slice(-2).join('/') : dir;
}

function inputObject(input) {
  if (input && typeof input === 'object') return input;
  try { const value = JSON.parse(String(input ?? '')); return value && typeof value === 'object' ? value : null; } catch { return null; }
}

/** How a shell call reads in its row, or null for any other entry: the command without its plain `cd` prefixes, the
 * directory they lead to, and the agent's one-line description (empty when it gave none). A row shows the
 * description, when there is one, above the command, and the command always. */
export function shellView(entry) {
  const name = String(entry?.tool?.name ?? '').toLowerCase();
  if (entry?.kind !== 'command' && !(entry?.kind === 'tool' && SHELL_TOOLS.has(name))) return null;
  const { command, dir } = splitCd(entry.tool?.title || entry.text || '');
  const input = inputObject(entry.tool?.input);
  const said = typeof input?.description === 'string' ? input.description : '';
  return { command, dir, description: said.split(/\s+/).filter(Boolean).join(' ') };
}

/** Compact one-line summary of a transcript entry, for tickers and tiles. A shell call reads as its command. */
export function activityLine(entry) {
  if (!entry) return null;
  const shell = shellView(entry);
  switch (entry.kind) {
    case 'tool': {
      const files = entry.files?.length ? entry.files.map((file) => file.path).join(', ') : '';
      return { kind: 'tool', status: entry.status, label: toolName(entry), text: short(shell ? shell.command : entry.tool?.title || files || '', 160) };
    }
    case 'command': return { kind: 'tool', status: entry.status, label: 'Run', text: short(shell.command, 160) };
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

// ---------------------------------------------------------------- automatic retries (RETRY-DISPLAY-01)
// A failed attempt that Kordlet retries by itself is one calm line in the timeline, naming who failed, why in a few
// words and who retries; only a failure nothing retries stays red.

const FAILURE_WORDS = {
  authentication: 'sign-in failed', authentication_error: 'sign-in failed', permission_error: 'permission denied',
  quota: 'usage limit reached', rate_limit_error: 'usage limit reached', overloaded_error: 'provider overloaded',
  model: 'model not available', model_not_found: 'model not available',
  network: 'network problem', transport: 'network problem', transport_unavailable: 'network problem',
  fetch_unavailable: 'network problem', controller_unavailable: 'network problem', timeout: 'timed out',
  sandbox: 'blocked by the sandbox', runtime: 'agent error', agent_failed: 'agent error',
  api_error: 'provider error', server_error: 'provider error', incomplete_agent_stream: 'agent stopped mid-way',
  process_start_failed: 'agent did not start', dependency: 'dependency setup failed', context: 'missing context',
  context_missing: 'missing context', lease: 'lost contact with the worker', lease_expired: 'lost contact with the worker',
  worker_unavailable: 'worker went away', disk_full: 'disk full', screen_unavailable: 'screen not available',
};
const RETRY_VERB = { answer: 'couldn’t answer', plan: 'couldn’t finish the plan', implement: 'couldn’t finish the implementation',
  test: 'couldn’t run the tests', review: 'couldn’t finish the review', merge: 'couldn’t merge', deploy: 'couldn’t deploy',
  brainstorm: 'couldn’t finish brainstorming' };
// Events that requeue the same step by themselves after a failure.
const RETRY_KINDS = new Set(['job.failover_queued', 'recovery.failover', 'recovery.retry', 'job.restart_queued', 'job.screen_requeued',
  'job.computer_use_requeued']);
const JOB_ENDS = new Set(['job.failed', 'job.succeeded', 'job.cancelled']);

/** A failure in a few plain words ("safety check", "sign-in failed"), from its `data.failure` and summary; '' when unknown. */
export function failureWords(failure, summary = '') {
  const f = failure && typeof failure === 'object' ? failure : {};
  const text = String(summary || '');
  if (f.source === 'isolation' || /context-only harness/i.test(text)) return 'safety check';
  const named = /^Agent failed \(([a-z_]+)\)/.exec(text)?.[1];
  for (const key of [f.category, f.provider_code, f.reason, f.error, named]) if (key && FAILURE_WORDS[key]) return FAILURE_WORDS[key];
  if (/\bunauthori[sz]ed\b|\(401\)|\bnot logged in\b/i.test(text)) return 'sign-in failed';
  return '';
}

/** "Codex on desk", "Codex" or "desk"; '' when neither is known. */
export const routeLabel = (harness, machine) => [harness ? harnessLabel(harness) : '', machine || ''].filter(Boolean).join(' on ');

/**
 * The timeline lines for failed attempts that were retried automatically: a Map from event id to the line that
 * replaces it (`{tone, text, detail}`) or to null for a retry event the line already tells. A failure with no
 * automatic retry after it is not in the map and keeps its red line. `machineOf(workerId)` names a worker's machine.
 */
export function timelineRetries(events = [], run = {}, machineOf = () => '') {
  const out = new Map();
  const list = [...events].map((event, index) => ({ event, index }))
    .sort((a, b) => (epochMs(a.event.created_at) || 0) - (epochMs(b.event.created_at) || 0) || a.index - b.index).map((x) => x.event);
  list.forEach((failed, at) => {
    if (failed.kind !== 'job.failed' || !failed.data?.job_id) return;
    const data = failed.data;
    const jobId = data.job_id;
    const job = (run.jobs || []).find((item) => item.id === jobId) || {};
    const attempt = Number(data.attempt ?? 0);
    const mine = (event) => event.data?.job_id === jobId;
    let started = null, ended = false;
    const merged = [];
    for (const event of list.slice(at + 1)) {
      if (!mine(event)) continue;
      if (event.kind === 'job.started' && Number(event.data?.attempt ?? 0) > attempt) { started = event; break; }
      if (JOB_ENDS.has(event.kind)) { ended = true; break; }
      // A retry the owner asked for follows a failure that needed them: that failure keeps its red line.
      if (event.kind === 'job.failover_queued' && event.data?.previous?.reason === 'operator_retry') return;
      if (RETRY_KINDS.has(event.kind)) merged.push(event);
    }
    // The run's step itself shows a retry the loaded events do not: queued again, or running a later attempt.
    const requeued = job.status === 'queued' && Number(job.attempt ?? 0) === attempt || job.status === 'running' && Number(job.attempt ?? 0) > attempt;
    if (!merged.length && !started && (ended || !requeued)) return;
    for (const event of merged) out.set(event.id, null);
    const stage = data.stage || job.stage;
    const previous = merged.find((event) => event.kind === 'job.failover_queued')?.data?.previous || null;
    const recovery = merged.find((event) => event.kind.startsWith('recovery.'))?.data || {};
    // Who failed: the harness the failure names, on the machine its attempt started on.
    const before = list.slice(0, at).reverse().find((event) => mine(event) && event.kind === 'job.started' && Number(event.data?.attempt ?? 0) === attempt);
    const prevHarness = data.harness || previous?.harness || '';
    const prevMachine = before?.data?.machine || previous?.machine || machineOf(previous?.worker_id || before?.data?.worker_id) || '';
    // Who retries: the harness the retry names, on the machine the next attempt started on (or the recovery's target).
    const later = Number(job.attempt ?? 0) > attempt;
    const nextHarness = merged.find((event) => event.data?.next_harness)?.data.next_harness || recovery.target?.harness
      || (later || job.status === 'queued' ? job.harness : '') || prevHarness;
    const nextMachine = started?.data?.machine || machineOf(started?.data?.worker_id || recovery.target?.worker_id)
      || (later && job.status === 'running' ? job.machine || machineOf(job.worker_id) : '') || '';
    if (merged.some((event) => event.kind === 'job.restart_queued')) {
      const now = nextMachine ? ' · ' + routeLabel(nextHarness, nextMachine) : '';
      out.set(failed.id, { tone: 'running', text: stageLabel(stage) + ' restarted on the current settings' + now });
      return;
    }
    const failure = previous?.result?.data?.failure
      || (job.attempt_history || []).find((item) => Number(item.attempt) === attempt)?.result?.data?.failure
      || (Number(job.attempt ?? 0) === attempt ? job.result?.data?.failure : null)
      || { category: recovery.category, reason: recovery.reason };
    const words = failureWords(failure, data.summary) || failureWords({ reason: merged.find((event) => event.data?.reason)?.data.reason });
    const who = routeLabel(prevHarness, prevMachine) || 'The agent';
    const then = nextMachine ? 'retrying with ' + routeLabel(nextHarness, nextMachine)
      : nextHarness && nextHarness !== prevHarness ? 'retrying with ' + harnessLabel(nextHarness) : 'retrying automatically';
    const verb = RETRY_VERB[stage] || 'couldn’t finish ' + stageLabel(stage).toLowerCase();
    const title = stage === 'implement' && job.title ? ' · ' + job.title : '';
    out.set(failed.id, { tone: 'attention', text: who + ' ' + verb + (words ? ' (' + words + ')' : '') + ' — ' + then + title, detail: data.summary });
  });
  return out;
}

/**
 * DEST-UPDATE-VIEW-01: the timeline lines of a merge whose branch moved on after testing, which a linked update task
 * carries forward: the stopped merge in the attention tone (not a red failure) and the update task's start; null for
 * any other event.
 */
export function movedOnLine(event, run = {}) {
  const data = event?.data || {};
  const branch = run.target_branch || '';
  if (event?.kind === 'destination_update.queued') {
    return { tone: 'running', text: 'Update task started: an agent merges the newer ' + (branch || 'target branch')
      + ' in and fixes any conflicts; fresh tests and review run before it merges' };
  }
  if (event?.kind === 'destination_update.waiting') {
    const into = data.target_branch || branch || 'the target branch';
    const ahead = data.waiting_for_title ? "'" + data.waiting_for_title + "'" : 'another change';
    return { tone: 'queued', text: 'Waiting for ' + ahead + ' to merge into ' + into + ' first; then this change is brought up to date' };
  }
  if (event?.kind !== 'job.failed' || !data.job_id) return null;
  const job = (run.jobs || []).find((item) => item.id === data.job_id) || {};
  if ((data.stage || job.stage) !== 'merge') return null;
  const moved = job.result?.error === 'destination_changed' || /moved on after this change was tested/.test(String(data.summary || ''));
  if (!moved) return null;
  return { tone: 'attention', text: (branch || 'The target branch') + ' moved on after testing — bringing the change up to date', detail: data.summary };
}

/** The timeline line for a claim that passed over routes which just failed their sign-in or the safety check. */
export function passedOverLine(data, machineOf = () => '') {
  const passed = (data?.passed_over || []).filter((item) => item?.worker_id);
  if (!passed.length) return null;
  const names = passed.map((item) => routeLabel(item.harness, item.machine || machineOf(item.worker_id) || item.worker_id)).join(', ');
  const why = passed.every((item) => item.cause === 'isolation') ? 'failed the safety check recently'
    : passed.every((item) => item.cause === 'authentication') ? 'failed to sign in recently' : 'failed recently';
  return { tone: 'muted', text: 'Skipped ' + names + ' (' + why + ')', detail: passed[0].reason };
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
  const command = session?.copy_command || links.resume_command || (session?.resume_argv ? session.resume_argv.join(' ') : !id || harness === 'omp' || harness === 'paseo' ? '' : harness === 'claude' ? 'claude --resume ' + id : 'codex resume ' + id);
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

// ---------------------------------------------------------------- ideas (docs/v2/ideas.md)
/** What a plan or a task publishes as (`publish_mode` of a brainstorm or a new card). */
export const PUBLISH_MODES = [
  { id: 'idea_branch', label: 'Idea branch', note: 'Cards merge into a shared branch; when all are done it is tested as a whole and one pull request goes into the target.' },
  { id: 'per_card', label: 'Merge each card', note: 'Each card publishes on its own, as the project does.' },
  { id: 'verify', label: 'Verify only', note: 'Nothing is published; the verified work stays with the worker.' },
];

/** The publish mode a project's own publication gives a new plan or task. */
export function projectPublishMode(project) {
  const mode = project?.publication?.mode;
  if (mode === 'idea_branch') return 'idea_branch';
  if (mode === 'verify' || (!mode && project?.completion_action === 'verify')) return 'verify';
  return 'per_card';
}

/** The Advanced choices of a new task or brainstorm as the project sets them. */
export function advancedDefaults(project) {
  const publication = project?.publication || {};
  return {
    publish_mode: projectPublishMode(project),
    target_branch: '',
    pr_auto_merge: publication.pr_auto_merge === true,
    ci_autofix: (publication.auto_fix ?? project?.ci_autofix) !== false,
    subagents: publication.subagents !== false,
  };
}

/**
 * The Advanced choices the owner changed from the project's, as request fields. A controller without ideas never sees
 * a field the owner left alone; `pr_auto_merge` goes only with the idea branch, where it means something.
 */
export function advancedChanges(defaults, values) {
  const changes = {};
  if (values.publish_mode && values.publish_mode !== defaults.publish_mode) changes.publish_mode = values.publish_mode;
  const target = String(values.target_branch || '').trim();
  if (target && target !== defaults.target_branch) changes.target_branch = target;
  if (values.publish_mode === 'idea_branch' && typeof values.pr_auto_merge === 'boolean' && values.pr_auto_merge !== defaults.pr_auto_merge) changes.pr_auto_merge = values.pr_auto_merge;
  if (typeof values.ci_autofix === 'boolean' && values.ci_autofix !== defaults.ci_autofix) changes.ci_autofix = values.ci_autofix;
  if (typeof values.subagents === 'boolean' && values.subagents !== defaults.subagents) changes.subagents = values.subagents;
  return changes;
}

const lookup = (cards, id) => (cards instanceof Map ? cards.get(id) : cards?.[id]);
export const cardLanded = (card) => !!card && (card.lane === 'done' || card.status === 'completed');

/** Cards of an idea that landed out of those it still counts (its cards minus the dropped ones). */
export function ideaProgress(idea, cards) {
  const dropped = new Set(idea?.dropped_card_ids || []);
  const counted = (idea?.card_ids || []).filter((id) => !dropped.has(id));
  return { landed: counted.filter((id) => cardLanded(lookup(cards, id))).length, total: counted.length, dropped: dropped.size };
}

/** { tone, label } of an idea's status. */
export function ideaState(status) {
  return {
    active: { tone: 'running', label: 'Cards in progress' },
    finishing: { tone: 'running', label: 'Testing the whole branch' },
    pr_open: { tone: 'queued', label: 'Pull request open' },
    merged: { tone: 'success', label: 'Merged' },
    needs_owner: { tone: 'attention', label: 'Needs you' },
    closed: { tone: 'muted', label: 'Closed' },
  }[status] || { tone: 'queued', label: human(status || 'idea') };
}

/** The checks of an idea's pull request, in words; empty when nothing is known. */
export function ideaChecksText(pr) {
  const checks = typeof pr?.checks === 'string' ? pr.checks : pr?.checks?.state || pr?.checks?.status || '';
  return { passed: 'Checks passed', success: 'Checks passed', pending: 'Checks running', failed: 'Checks failing', failure: 'Checks failing', none: 'No checks' }[checks] || (checks ? 'Checks: ' + human(checks) : '');
}

/** Whether the owner can still change an idea: not after it merged or closed. */
export const ideaOpen = (idea) => !!idea && !['merged', 'closed'].includes(idea.status);

/**
 * Whether the idea waits for the owner's Retry, Finish without it or Re-plan: it is `needs_owner`, its `stopped`
 * record names the card, and no re-plan is open. The controller refuses those choices at any other time.
 */
export const ideaWaiting = (idea) => !!idea && idea.status === 'needs_owner' && !idea.replanning
  && typeof idea.stopped?.card_id === 'string' && !!idea.stopped.card_id;

/**
 * The card the idea waits on (`stopped`: `{card_id, title, because, finish, at}`) as `{id, title, because, finish}`,
 * or null when it waits on none. Only this card can be retried or finished without; other failed cards of the idea
 * cannot. A stopped finish card (`finish`) is the idea's pull request: it is retried, or the idea re-planned or
 * abandoned, never finished without.
 */
export function ideaStoppedCard(idea, cards) {
  if (!ideaWaiting(idea)) return null;
  const { card_id: id, title, because } = idea.stopped;
  return { id, title: title || lookup(cards, id)?.title || id, because: because || '', finish: idea.stopped.finish === true };
}

/**
 * What the owner can do about the card an idea waits on: `retry`, `finish_without`, `replan` and `abandon` as the
 * controller takes them. An idea of one task made on its own (`oneCard`) has no plan to re-plan; its task's
 * "finish without" closes the idea. A stopped finish card offers no "finish without".
 */
export function ideaStoppedActions(stopped, oneCard) {
  if (!stopped) return [];
  if (stopped.finish) return oneCard ? ['retry', 'abandon'] : ['retry', 'replan', 'abandon'];
  return oneCard ? ['retry', 'finish_without'] : ['retry', 'finish_without', 'replan'];
}

/** The line under the idea that says what the owner can do about its stopped card. */
export function ideaStoppedHint(stopped, oneCard) {
  if (!stopped) return '';
  if (stopped.finish) {
    return ideaStoppedText(stopped) + (oneCard ? ' Retry it or abandon the idea.' : ' Retry it, re-plan the rest or abandon the idea.');
  }
  return ideaStoppedText(stopped) + (oneCard ? ' Retry it with its finished work kept, or close the idea.' : ' Retry it with its finished work kept, finish the idea without it, or re-plan the rest.');
}

/** Why the idea's card stopped, in words. */
export function ideaStoppedText(stopped) {
  if (!stopped) return '';
  const why = {
    failed: 'failed', cancelled: 'was cancelled', trash: 'was moved to Trash',
    checks_failed: 'has a pull request whose required checks fail, and Kordlet does not fix them automatically (the idea\'s auto-fix is off or its restarts ran out): fix the checks on the idea branch or turn the idea\'s auto-fix on before you retry',
    not_merged: 'has a pull request whose checks passed, but Kordlet could not merge it',
    checks_pending: 'has a pull request whose required checks have been pending for a day',
  }[stopped.because] || 'stopped';
  return '“' + stopped.title + '” ' + why + '.';
}

/**
 * A card's idea for the board: `{draftId, branch, status, landed, total}`, from the card's own idea summary when the
 * controller sends one, else from its brainstorm's idea and the cards the hub holds; `null` for a card of no idea.
 */
export function cardIdea(card, draft, cards) {
  if (!card?.idea_id) return null;
  const own = card.idea && typeof card.idea === 'object' ? card.idea : null;
  const idea = draft?.idea || null;
  const progress = idea ? ideaProgress(idea, cards) : null;
  const number = (...values) => values.find((value) => Number.isInteger(value));
  return {
    draftId: card.idea_id,
    branch: own?.branch || idea?.branch || card.target_branch || '',
    status: own?.status || idea?.status || '',
    landed: number(own?.landed, own?.cards_landed, own?.done, progress?.landed),
    total: number(own?.total, own?.cards_total, progress?.total),
  };
}

/** The idea chip's text: how many cards landed, then the branch (a narrow chip cuts the end). */
export function ideaChipText(summary) {
  if (!summary) return '';
  const count = Number.isInteger(summary.landed) && Number.isInteger(summary.total) ? summary.landed + '/' + summary.total : '';
  return [count, summary.branch || 'Idea'].filter(Boolean).join(' · ');
}


/** AGENT-KORDLET-01: the Kordlet access a project gives its cards' agents, as the project form offers it. */
export const AGENT_KORDLET_ACCESS = [
  ['off', 'Off'],
  ['read', 'Read the board'],
  ['read_message', 'Read the board and message other cards’ agents'],
];

/** AGENT-KORDLET-01: a project's card agents' access as the owner reads it ('Off' when the controller sent none). */
export function agentAccessLabel(project) {
  const value = project?.agent_kordlet_access || 'off';
  return (AGENT_KORDLET_ACCESS.find(([id]) => id === value) || AGENT_KORDLET_ACCESS[0])[1];
}

/**
 * AGENT-KORDLET-01: who sent a message between two cards' agents, as a card's chat shows it: the other card by its
 * title, and whether it answers an earlier message. The text itself is the agent's untrusted data.
 */
export function agentMessageLabel(message) {
  const meta = message?.agent_message || {};
  const other = (title, id) => '“' + (title || id || 'another card') + '”';
  const head = meta.direction === 'out'
    ? 'This card’s agent → the agent of ' + other(meta.to_title, meta.to_card)
    : 'The agent of ' + other(meta.from_title, meta.from_card) + ' → this card’s agent';
  return head + (meta.reply_to ? ' · reply' : '');
}

/** Why a branch prefix is refused, or '' when it is valid (lowercase, digits and `._-/`, 1–32, ends with `/`). */
export function branchPrefixProblem(value) {
  const prefix = String(value ?? '');
  if (!prefix.length || prefix.length > 32) return 'Use 1 to 32 characters.';
  if (!/^[a-z0-9._\-/]+$/.test(prefix)) return 'Use lowercase letters, digits and . _ - / only.';
  if (!prefix.endsWith('/')) return 'End the prefix with /.';
  if (prefix.startsWith('/') || prefix.includes('//')) return 'Leave no empty part between slashes.';
  if (prefix.includes('..')) return 'Do not use .. in the prefix.';
  if (prefix.startsWith('refs/')) return 'The prefix cannot start with refs/.';
  return '';
}
