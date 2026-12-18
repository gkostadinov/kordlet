// Task page (#/task/<card_id>[?job=<job_id>&tab=…], #/run/<run_id>):
// header with status, actions and stage stepper; Conversation + Agents panes with the live
// transcript; Plan, Evidence and Details tabs.

import { h, icon, pill, chip, markdown, elapsed, emptyState, loadingState, errorState, renderIfChanged, openMenu, toggleSwitch,
  copyText, firstLine, harnessLabel, profileLabel, fmtDateTime, fmtDuration, autoGrow, stageIcon, epochMs, toast, spinner, short } from './ui.js';
import { state, on, loadCard, loadRun, watchRun, jobInfo, projectName, workerMachine } from './store.js';
import { apiBlob } from './api.js';
import { cardState, transitionLabel, primaryTransition, laneLabel, stageLabel, jobTone, jobStatusLabel, isExternal, isHistory,
  TERMINAL_RUN, deploymentChips, completionText, cardAttention, canStopRun, timelineRetries, passedOverLine, movedOnLine } from './model.js';
import { stepper, ideaChip } from './cards.js';
import { createAgentPanel } from './agent.js';
import { messageView, pendingView } from './chat.js';
import { proposalEventLine } from './proposals.js';
import { moveCard, updateCard, sendMessage, steerJob } from './actions.js';
import { renderAttention } from './attention.js';
import { cardMenuItems } from './menus.js';
import { editTaskDialog, confirmCancelRun, confirmStopRun } from './dialogs.js';

const TABS = [['chat', 'Chat', 'Activity'], ['agents', 'Agents'], ['plan', 'Plan'], ['evidence', 'Evidence'], ['details', 'Details']];
const STAGE_ORDER = ['plan', 'implement', 'test', 'review', 'merge', 'deploy', 'answer'];

// ---------------------------------------------------------------- timeline events
// `retries` (model.js `timelineRetries`) replaces a failed attempt that was retried automatically with one calm line,
// and drops the retry events that line already tells.
function eventLine(event, run, retries = new Map()) {
  if (retries.has(event.id)) return retries.get(event.id);
  const data = event.data || {};
  const job = data.job_id ? run.jobs?.find((item) => item.id === data.job_id) : null;
  const stage = data.stage || job?.stage;
  const who = job ? [harnessLabel(job.harness), job.machine || workerMachine(job.worker_id)].filter(Boolean).join(' on ') : '';
  switch (event.kind) {
    case 'job.started':
      if (stage === 'answer') return null;
      return { tone: 'running', text: stageLabel(stage) + ' started' + (job?.title && stage === 'implement' ? ' · ' + job.title : '') + (data.machine ? ' on ' + data.machine : '') };
    case 'job.succeeded':
      if (stage === 'answer') return null;
      if (stage === 'plan') return { tone: 'success', text: 'Plan ready' + (run.plan?.tasks?.length ? ' · ' + run.plan.tasks.length + ' tasks' : '') };
      if (stage === 'test') { const n = job?.result?.data?.commands?.length; return { tone: 'success', text: 'Tests passed' + (n ? ' (' + n + ' check' + (n === 1 ? '' : 's') + ')' : '') }; }
      if (stage === 'review') return { tone: 'success', text: 'Review approved', detail: data.summary };
      if (stage === 'merge') return { tone: 'success', text: (job?.publish_mode || run.publish_mode) === 'pull_request_only' ? 'Pull request opened' : 'Merged' };
      if (stage === 'deploy') return { tone: 'success', text: 'Deployed' };
      return { tone: 'success', text: stageLabel(stage) + ' done' + (job?.title ? ' · ' + job.title : ''), detail: who };
    case 'job.failed':
      if (stage === 'review') return { tone: 'attention', text: 'Review requested changes', detail: data.summary };
      if (stage === 'merge' && movedOnLine(event, run)) return movedOnLine(event, run);
      if (stage === 'test') return { tone: 'failed', text: 'Tests failed', detail: data.summary };
      return { tone: 'failed', text: stageLabel(stage) + ' failed' + (job?.title && stage === 'implement' ? ' · ' + job.title : ''), detail: data.summary };
    case 'job.cancelled': return { tone: 'muted', text: stageLabel(stage) + ' cancelled' };
    case 'job.lease_expired': return { tone: 'attention', text: 'Lost contact with ' + (data.worker_id || 'the worker') };
    case 'run.blocked': return { tone: 'attention', text: 'Blocked', detail: data.summary };
    case 'run.completed': case 'card.completed': return { tone: 'success', text: 'Completed' };
    case 'run.cancelled': return { tone: 'muted', text: 'Cancelled' };
    case 'recovery.repair': return { tone: 'running', text: 'Automatic repair' + (data.target ? ' → ' + harnessLabel(data.target.harness) + ' on ' + (data.target.worker_id || '') : '') };
    case 'recovery.retry': return { tone: 'running', text: 'Retrying automatically' };
    case 'destination_update.queued': return movedOnLine(event, run);
    case 'destination_update.waiting': return movedOnLine(event, run);
    case 'route.selected': return passedOverLine(data, workerMachine);
    case 'job.harness_fallback':
      // RETRY-DISPLAY-01: a step that had not run yet moved off an agent whose routes just failed.
      if (data.reason !== 'requested_harness_cautioned_on_matching_fleet') return null;
      return { tone: 'muted', text: stageLabel(stage) + ' moved from ' + harnessLabel(data.previous_harness) + ' to ' + harnessLabel(data.next_harness), detail: data.caution };
    case 'recovery.stop': return { tone: 'attention', text: 'Automatic recovery stopped' };
    case 'recovery.recovered': return { tone: 'success', text: 'Recovered automatically' };
    case 'deploy.requested': case 'deployment.requested': return { tone: 'running', text: 'Deploy to ' + (data.environment || 'environment') + ' requested' };
    case 'deployment.completed': case 'deploy.completed': return { tone: data.status === 'healthy' ? 'success' : 'attention', text: 'Deploy to ' + (data.environment || '') + ': ' + (data.status || 'done') };
    case 'approval.requested': return { tone: 'attention', text: 'Approval requested for ' + (data.environment || 'deploy') };
    case 'approval.approved': return { tone: 'success', text: 'Approved ' + (data.environment || 'deploy') };
    case 'approval.rejected': return { tone: 'muted', text: 'Declined ' + (data.environment || 'deploy') };
    case 'card.retitled': return data.to ? { tone: 'muted', text: 'Named “' + short(data.to, 80) + '” by its plan' } : null;
    default: return null;
  }
}

function timelineGroup(lines, key, openGroups) {
  const toneIcon = { success: 'check', failed: 'x', attention: 'alert', running: 'spark', muted: 'stop' };
  const row = (line) => h('li', { class: 'tl-item ' + line.tone }, icon(toneIcon[line.tone] || 'spark'), h('span', { class: 'tl-text', text: line.text }),
    line.detail ? h('span', { class: 'tl-detail muted', text: ' — ' + short(line.detail, 160) }) : null, h('time', { class: 'tl-time muted', text: line.time }));
  if (lines.length <= 4) return h('ul', { class: 'timeline' }, lines.map(row));
  const details = h('details', { class: 'timeline-more', open: openGroups.has(key), data: { key } },
    h('summary', { text: (lines.length - 3) + ' earlier events' }), h('ul', { class: 'timeline' }, lines.slice(0, -3).map(row)));
  details.addEventListener('toggle', () => { if (details.open) openGroups.add(key); else openGroups.delete(key); });
  return h('div', { class: 'timeline-wrap' }, details, h('ul', { class: 'timeline' }, lines.slice(-3).map(row)));
}

// ---------------------------------------------------------------- page
export function mount(root, route, { setTitle }) {
  const view = { cardId: route.name === 'task' ? route.parts[1] : null, runId: route.name === 'run' ? route.parts[1] : null,
    tab: route.params.get('tab') || 'chat', jobId: route.params.get('job'), card: null, run: null };
  const cleanups = [];
  let releaseRun = null, offRun = null, agent = null, agentJob = view.jobId;   // agentJob: explicitly chosen job
  const openGroups = new Set();

  const head = h('header', { class: 'task-head' });
  const tabs = h('div', { class: 'tabs', role: 'tablist', 'aria-label': 'Task sections' });
  const chatPane = h('section', { class: 'pane chat-pane', 'aria-label': 'Conversation' });
  const agentsPane = h('section', { class: 'pane agents-pane', 'aria-label': 'Agents' });
  const planPane = h('section', { class: 'pane doc-pane plan-pane', 'aria-label': 'Plan' });
  const evidencePane = h('section', { class: 'pane doc-pane evidence-pane', 'aria-label': 'Evidence' });
  const detailsPane = h('section', { class: 'pane doc-pane details-pane', 'aria-label': 'Details' });
  const body = h('div', { class: 'task-body' }, chatPane, agentsPane, planPane, evidencePane, detailsPane);
  const page = h('div', { class: 'page task-page' }, head, tabs, body);
  root.append(page);

  for (const [id, label, wide] of TABS) {
    const tab = h('button', { class: 'tab-btn', type: 'button', role: 'tab', data: { tab: id } },
      wide ? [h('span', { class: 'lbl-long', text: wide }), h('span', { class: 'lbl-short', text: label })] : label);
    tab.addEventListener('click', () => setTab(id));
    tabs.append(tab);
  }
  function setTab(id, replace = true) {
    view.tab = id;
    body.dataset.tab = id;
    // Desktop shows Chat + Agents side by side under one "Activity" tab; phones split them.
    for (const tab of tabs.children) {
      const on = tab.dataset.tab === id || (!mobile() && id === 'agents' && tab.dataset.tab === 'chat');
      tab.classList.toggle('active', on);
      tab.setAttribute('aria-selected', String(on));
    }
    if (replace) syncHash();
    renderTabContent();
    // Conversations open at the latest message, also after the pane was hidden (phones).
    if ((id === 'chat' || !mobile()) && following) requestAnimationFrame(() => { feed.scrollTop = feed.scrollHeight; });
  }
  const mobile = () => matchMedia('(max-width: 860px)').matches;
  function syncHash() {
    const params = new URLSearchParams();
    if (view.jobId) params.set('job', view.jobId);
    if (view.tab && view.tab !== 'chat') params.set('tab', view.tab);
    const base = view.cardId ? '#/task/' + encodeURIComponent(view.cardId) : '#/run/' + encodeURIComponent(view.runId);
    const next = base + (params.toString() ? '?' + params : '');
    if (location.hash !== next) history.replaceState(null, '', next);
  }

  // ---------------------------------------------------------------- data
  function attachRun(runId) {
    if (view.runId === runId && offRun) return;
    offRun?.(); releaseRun?.();
    view.runId = runId;
    view.run = runId ? state.runs.get(runId)?.data || null : null;
    if (!runId) { offRun = null; releaseRun = null; return; }
    offRun = on('run:' + runId, (record) => { view.run = record?.data || view.run; view.runError = record?.error || null; renderAll(); });
    releaseRun = watchRun(runId);
    loadRun(runId);
  }
  function conversationRunId(card) {
    if (!card) return view.runId;
    if (card.run_id) return card.run_id;
    if (card.followup?.run_id) return card.followup.run_id;
    return null;
  }
  async function loadAll() {
    if (view.cardId) {
      view.card = state.cards.get(view.cardId) || null;
      if (!view.card) {
        renderAll();
        try { view.card = await loadCard(view.cardId); } catch (error) { view.cardError = error; renderAll(); return; }
      } else loadCard(view.cardId).catch(() => {});
      attachRun(conversationRunId(view.card));
    } else attachRun(view.runId);
    renderAll();
  }
  cleanups.push(on('board', () => {
    if (!view.cardId) return;
    const next = state.cards.get(view.cardId);
    if (next && next !== view.card) { view.card = next; attachRun(conversationRunId(next)); renderAll(); }
  }));
  cleanups.push(on('live', () => renderAgentsList()));

  // ---------------------------------------------------------------- header
  function renderHead() {
    const card = view.card, run = view.run;
    if (!card && !run) {
      setTitle(view.cardError ? 'Task not found' : 'Loading…', [{ label: 'Board', href: '#/board' }]);
      head.replaceChildren(view.cardError ? errorState(view.cardError, () => { view.cardError = null; loadAll(); }) : loadingState('Loading task…'));
      return;
    }
    const title = card?.title || firstLine(run?.idea, 140) || 'Task';
    setTitle(title, [{ label: 'Board', href: '#/board' }, { label: projectName(card?.project || run?.project) }]);
    const status = card ? cardState(card) : { tone: jobTone(run.status), label: run.status };
    const source = card?.source_context?.branch || run?.source_context?.branch;
    const target = card?.target_branch || run?.target_branch;
    const sig = JSON.stringify([card?.updated_at, card?.status, card?.lane, card?.autopilot, card?.available_transitions, card?.retry, card?.pending_approvals, card?.deployments, card?.attention,
      card?.active_step, card?.run_id, run?.status, run?.updated_at, run?.approvals, run?.deployments, (run?.jobs || []).map((job) => job.id + job.status), status,
      card?.idea, card?.idea_id ? state.drafts.get(card.idea_id)?.data?.idea : null]);
    if (head.dataset.sig === sig) return;
    head.dataset.sig = sig;

    const attention = card ? cardAttention(card) : null;
    const actions = h('div', { class: 'task-actions' });
    const primary = card && !attention ? primaryTransition(card) : null;
    const active = run && !TERMINAL_RUN.has(run.status);
    const moveButton = (lane, cls) => {
      const button = h('button', { class: 'btn ' + cls, type: 'button', text: transitionLabel(lane, card) });
      button.addEventListener('click', async () => { button.disabled = true; await moveCard(card, lane); button.disabled = false; });
      return button;
    };
    if (primary) actions.append(moveButton(primary, 'primary'));
    // A stopped run waits for the owner: back to To do to edit it, or a new run from Plan.
    else if (card?.status === 'cancelled' && !attention && !card.read_only) {
      for (const lane of ['backlog', 'plan']) if ((card.available_transitions || []).includes(lane)) actions.append(moveButton(lane, lane === 'plan' ? 'primary' : ''));
    }
    // A queued or running step holds the card (it can't move, and only its mode can change): say how to let go.
    const held = run && card?.run_id === run.id ? run : null;
    if (card && canStopRun(card, held)) {
      const stop = h('button', { class: 'btn ghost danger', type: 'button', title: card.edit_blocked || 'Cancel queued steps and ask running agents to stop' }, icon('stop'), h('span', { text: 'Stop this run' }));
      stop.addEventListener('click', async () => { stop.disabled = true; await confirmStopRun(card, held); stop.disabled = false; });
      actions.append(stop);
    }
    if (card && !card.read_only && !card.deleted_at) {
      actions.append(toggleSwitch('Auto', !!card.autopilot, async (next) => !!(await updateCard(card, { autopilot: next })),
        { disabled: card.lane === 'done', title: 'Auto continues through stages when checks pass; Manual waits for you after each stage.' }));
    }
    const more = h('button', { class: 'btn actions-btn', type: 'button', 'aria-haspopup': 'menu' }, h('span', { text: 'Actions' }), icon('down'));
    more.addEventListener('click', () => {
      const items = card ? cardMenuItems(card, { onOpenPage: true }) : [];
      if (!card && active && run) items.push({ label: 'Cancel run', icon: 'stop', tone: 'danger', run: () => confirmCancelRun(run.id) });
      items.push('sep', { label: 'Copy link', icon: 'copy', run: () => copyText(location.href.split('?')[0]) });
      openMenu(more, items);
    });
    actions.append(more);
    head.oncontextmenu = (event) => {
      if (!card || event.target.closest('button, a, input, textarea')) return;
      event.preventDefault();
      openMenu(more, cardMenuItems(card, { onOpenPage: true }), { x: event.clientX, y: event.clientY });
    };

    const meta = h('div', { class: 'task-meta' }, pill(status.tone, status.label),
      chip(projectName(card?.project || run?.project), 'project'),
      card ? chip(laneLabel(card.lane), 'chip-lane') : null,
      source || target ? h('span', { class: 'branch mono small', title: 'Source → target branch' }, icon('branch'), h('span', { text: (source && source !== target ? source + ' → ' : '') + (target || source) })) : null,
      card?.assignee?.harness ? chip(harnessLabel(card.assignee.harness) + (card.assignee.worker_id ? ' · ' + workerMachine(card.assignee.worker_id) : ''), 'harness') : null,
      card?.completion_action ? chip({ verify: 'Verify only', merge: 'Merge when done', deploy: 'Merge & deploy' }[card.completion_action] || card.completion_action, 'muted') : null,
      card ? ideaChip(card, { link: true }) : null,
      ...deploymentChips(card || { deployments: run?.deployments, approvals: run?.approvals }).map((c) => h('span', { class: 'chip ' + c.tone, title: c.title, text: c.label })));

    const banners = [];
    if (attention) banners.push(renderAttention(attention, attentionCtx(card), { variant: 'banner' }));
    if (card?.mutation_blocked && (isExternal(card) || isHistory(card))) banners.push(h('div', { class: 'banner queued' }, icon('external'), h('div', { class: 'banner-text', text: card.mutation_blocked })));
    if (card?.status === 'completed' && card.completion) banners.push(h('div', { class: 'banner success' }, icon('check'), h('div', { class: 'banner-text' }, h('strong', { text: completionText(card) }),
      card.merge?.pr_url ? h('a', { href: card.merge.pr_url, target: '_blank', rel: 'noopener noreferrer', text: ' · PR #' + card.merge.pr_number }) : null,
      card.completion.action === 'pull_request' && card.completion.pr_url ? [h('span', { text: ' · ' }), h('a', { href: card.completion.pr_url, target: '_blank', rel: 'noopener noreferrer', text: 'View pull request' }),
        h('span', { class: 'muted', text: ' from ' }), h('span', { class: 'mono', text: card.completion.source_branch || '' }), h('span', { class: 'muted', text: ' into ' }), h('span', { class: 'mono', text: card.completion.target_branch || '' })] : null,
      card.completion.completed_at ? h('span', { class: 'muted', text: ' · ' + fmtDateTime(card.completion.completed_at) }) : null)));

    head.replaceChildren(...[
      h('div', { class: 'task-head-row' }, meta, actions),
      card ? stepper(card, run) : null,
      banners.length ? h('div', { class: 'banners' }, banners) : null].filter(Boolean));
  }

  function attentionCtx(card) {
    return { card, client: {
      'open-agents': () => openAgents(cardAttention(card)?.job_id),
      'open-evidence': () => setTab('evidence'),
      'focus-composer': () => { setTab('chat'); input.focus(); },
    } };
  }
  /** Show the Agents pane with the failing (or given) job selected. */
  function openAgents(jobId) {
    if (mobile()) setTab('agents'); else if (!['chat', 'agents'].includes(view.tab)) setTab('chat');
    if (jobId && view.run?.jobs?.some((job) => job.id === jobId)) selectJob(jobId, true);
    agentsPane.classList.add('flash');
    setTimeout(() => agentsPane.classList.remove('flash'), 1200);
    agentSlot.querySelector('.tx-scroll')?.focus({ preventScroll: true });
  }
  /** One-shot page actions requested from elsewhere (#/task/<id>?do=edit-task). */
  let pendingDo = route.params.get('do');
  function runPendingDo() {
    if (!pendingDo || !view.card) return;
    const todo = pendingDo; pendingDo = null;
    if (todo === 'edit-task') editTaskDialog(view.card);
    else if (todo === 'open-agents') openAgents(route.params.get('job'));
    else if (todo === 'open-evidence') setTab('evidence');
    else if (todo === 'focus-composer') { setTab('chat'); input.focus(); }
    syncHash();
  }

  // ---------------------------------------------------------------- conversation
  const feed = h('div', { class: 'feed', tabIndex: 0, role: 'log', 'aria-live': 'polite', 'aria-label': 'Conversation' });
  const feedInner = h('div', { class: 'feed-inner' });
  const feedJump = h('button', { class: 'jump-pill', type: 'button', hidden: true }, icon('arrowDown'), h('span', { text: 'Back to latest' }));
  feed.append(feedInner);
  const input = h('textarea', { class: 'chat-input', rows: 1, maxlength: 12000, 'aria-label': 'Message' });
  const sendBtn = h('button', { class: 'btn primary', type: 'submit' }, icon('send'), h('span', { class: 'sr-only', text: 'Send' }));
  const modeBar = h('div', { class: 'chat-modes', role: 'radiogroup', 'aria-label': 'Message type' });
  const chatHint = h('span', { class: 'muted small chat-hint' });
  const chatForm = h('form', { class: 'chat-form' }, modeBar, h('div', { class: 'chat-row' }, input, sendBtn), chatHint);
  chatPane.append(h('div', { class: 'feed-wrap' }, feed, feedJump), chatForm);
  autoGrow(input, 200);
  let chatMode = 'ask', following = true;
  const feedCleanups = [];
  feed.addEventListener('scroll', () => {
    following = feed.scrollHeight - feed.scrollTop - feed.clientHeight < 60;
    feedJump.hidden = following;
  }, { passive: true });
  feedJump.addEventListener('click', () => { following = true; feed.scrollTop = feed.scrollHeight; feedJump.hidden = true; });

  function steerTarget() {
    const run = view.run;
    const running = (run?.jobs || []).filter((job) => job.status === 'running' && job.stage !== 'answer');
    const selected = running.find((job) => job.id === agent?.jobId) || running[0];
    if (!selected) return null;
    const info = jobInfo(selected.id);
    return info?.steerable ? info : null;
  }
  function renderModes() {
    const target = steerTarget();
    if (!target && chatMode === 'steer') chatMode = 'ask';
    input.placeholder = chatMode === 'steer' ? 'Guide ' + (target?.title || 'the agent') + '…' : view.run ? 'Ask about this task…' : 'This task has no conversation yet';
    chatHint.textContent = chatMode === 'steer' ? '↵ sends guidance the agent picks up at its next step · Interrupt from the Agents pane' : '↵ send · progress questions answer instantly · try “deploy to staging”';
    const sig = (target?.id || '') + chatMode;
    if (modeBar.dataset.sig === sig) return;
    modeBar.dataset.sig = sig;
    modeBar.replaceChildren();
    modeBar.hidden = !target;
    if (target) {
      for (const [id, label] of [['ask', 'Ask'], ['steer', 'Steer ' + (target.title || 'agent')]]) {
        const button = h('button', { class: 'seg' + (chatMode === id ? ' active' : ''), type: 'button', role: 'radio', 'aria-checked': String(chatMode === id), text: label });
        button.addEventListener('click', () => { chatMode = id; renderModes(); input.focus(); });
        modeBar.append(button);
      }
    }
  }
  async function submitChat() {
    const text = input.value.trim();
    if (!text) return;
    const runId = view.run?.id || view.runId;
    if (!runId) { toast('Start the task before chatting with it.', 'warn'); return; }
    input.value = ''; input.dispatchEvent(new Event('input'));
    following = true;
    if (chatMode === 'steer') { const target = steerTarget(); if (target) await steerJob(target.id, text, 'queue'); loadRun(runId); }
    else await sendMessage(runId, text, 'auto');
    input.focus();
  }
  chatForm.addEventListener('submit', (event) => { event.preventDefault(); submitChat(); });
  input.addEventListener('keydown', (event) => { if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); submitChat(); } });

  function renderConversation() {
    const run = view.run, card = view.card;
    // Skip identical rebuilds so selections, open details and scroll stay put between refreshes.
    const sig = JSON.stringify([run?.id, view.runError?.message, (run?.messages || []).map((m) => [m.id, m.status, (m.text || '').length, m.proposal?.status]),
      (run?.events || []).length, (run?.events || []).at(-1)?.id, (run?.jobs || []).map((job) => job.id + job.status + (job.steering || []).map((s) => s.status).join()),
      (state.pendingMessages.get(run?.id) || []).map((p) => p.localId + p.status), card?.external_progress, card?.lane, !!steerTarget()]);
    if (feed.dataset.sig === sig) { renderModes(); return; }
    feed.dataset.sig = sig;
    for (const off of feedCleanups.splice(0)) off();
    if (!run) {
      const empty = view.runError ? errorState(view.runError, () => loadRun(view.runId))
        : view.runId ? loadingState('Loading conversation…')
          : emptyState(card?.lane === 'backlog' ? 'Not started yet' : 'No conversation yet', isExternal(card) ? card.external_progress || 'This task runs in an external Agent Hub session.' : card?.description || '',
            card && (card.available_transitions || []).includes('plan') ? h('button', { class: 'btn primary', type: 'button', text: transitionLabel('plan', card), on: { click: () => moveCard(card, 'plan') } }) : null);
      feedInner.replaceChildren(empty);
      input.disabled = sendBtn.disabled = !run;
      renderModes();
      return;
    }
    input.disabled = sendBtn.disabled = false;
    const items = [];
    for (const message of run.messages || []) items.push({ at: epochMs(message.created_at) || 0, order: 1, message });
    const retries = timelineRetries(run.events || [], run, workerMachine);
    for (const event of run.events || []) {
      const line = eventLine(event, run, retries) || proposalEventLine(event);
      if (line) items.push({ at: epochMs(event.created_at) || 0, order: 0, line: { ...line, time: new Date(epochMs(event.created_at)).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }) }, id: event.id });
    }
    items.sort((a, b) => a.at - b.at || a.order - b.order);
    const nodes = [];
    if (isExternal(card) && card.external_progress) nodes.push(h('div', { class: 'msg notice' }, icon('external'), h('div', { class: 'msg-notice-body' }, markdown(card.external_progress))));
    let group = [];
    const flush = () => { if (group.length) { nodes.push(timelineGroup(group, 'g' + group[0].id, openGroups)); group = []; } };
    for (const item of items) {
      if (item.line) { group.push({ ...item.line, id: item.id }); continue; }
      flush();
      nodes.push(messageView(item.message, run, feedCleanups));
    }
    flush();
    for (const pending of state.pendingMessages.get(run.id) || []) nodes.push(pendingView(run.id, pending));
    if (run.events_truncated) nodes.unshift(h('p', { class: 'muted small center', text: 'Older events are summarized in Details.' }));
    if (!nodes.length) nodes.push(emptyState('No messages yet', 'Ask about progress, request changes or say “deploy to staging”.'));
    const top = feed.scrollTop;
    feedInner.replaceChildren(...nodes);
    if (following) requestAnimationFrame(() => { feed.scrollTop = feed.scrollHeight; });
    else feed.scrollTop = top;
    renderModes();
  }

  // ---------------------------------------------------------------- agents
  const jobList = h('div', { class: 'job-list', role: 'listbox', 'aria-label': 'Agent jobs' });
  const agentSlot = h('div', { class: 'agent-slot' });
  // On phones the job list folds behind a one-line switcher so the transcript gets the height.
  const jobSwitch = h('button', { class: 'job-switch', type: 'button', 'aria-expanded': 'false' });
  jobSwitch.addEventListener('click', () => {
    const open = !agentsPane.classList.contains('show-jobs');
    agentsPane.classList.toggle('show-jobs', open);
    jobSwitch.setAttribute('aria-expanded', String(open));
  });
  agentsPane.append(jobSwitch, jobList, agentSlot);
  function renderJobSwitch(run, selected) {
    const job = run?.jobs?.find((item) => item.id === selected);
    const count = run?.jobs?.length || 0;
    jobSwitch.hidden = !count;
    jobSwitch.replaceChildren(icon('down'), h('span', { class: 'job-switch-label', text: job ? (job.title || stageLabel(job.stage)) : 'Choose an agent' }),
      h('span', { class: 'muted small', text: count + ' job' + (count === 1 ? '' : 's') }));
  }

  function jobsByStage(run) {
    const groups = new Map();
    for (const job of run?.jobs || []) {
      if (!groups.has(job.stage)) groups.set(job.stage, []);
      groups.get(job.stage).push(job);
    }
    for (const list of groups.values()) list.sort((a, b) => String(a.created_at || a.started_at).localeCompare(String(b.created_at || b.started_at)));
    return [...groups.entries()].sort((a, b) => STAGE_ORDER.indexOf(a[0]) - STAGE_ORDER.indexOf(b[0]));
  }
  function defaultJob(run) {
    const jobs = run?.jobs || [];
    const running = jobs.filter((job) => job.status === 'running' && job.stage !== 'answer').sort((a, b) => String(b.started_at).localeCompare(String(a.started_at)));
    if (running.length) return running[0].id;
    const started = jobs.filter((job) => job.started_at && job.stage !== 'answer').sort((a, b) => String(b.started_at).localeCompare(String(a.started_at)));
    return started[0]?.id || jobs[0]?.id || null;
  }
  function renderAgentsList() {
    const run = view.run;
    if (!run) {
      renderIfChanged(jobList, 'empty:' + !!view.runId, () => view.runId ? loadingState('Loading agents…')
        : emptyState('No agents yet', isExternal(view.card) ? 'This task is worked on in an external Agent Hub session' + (view.card.origin?.machine ? ' on ' + view.card.origin.machine : '') + '.' : 'Agents appear here once planning starts.'));
      agentSlot.replaceChildren();
      return;
    }
    const selected = agentJob && run.jobs?.some((job) => job.id === agentJob) ? agentJob : defaultJob(run);
    // The rows show the merged status (live, transcript, run), so a change in any of them redraws.
    const sig = JSON.stringify([selected, (run.jobs || []).map((job) => [job.id, job.status, (jobInfo(job.id) || job).status, job.started_at, job.completed_at, job.machine, profileLabel(job)]),
      state.live.active.map((job) => job.id)]);
    renderIfChanged(jobList, sig, () => {
      if (!run.jobs?.length) return emptyState('No agents yet', 'Jobs appear here as soon as the controller queues them.');
      return jobsByStage(run).map(([stage, jobs]) => h('div', { class: 'job-group' },
        h('div', { class: 'job-group-head' }, icon(stageIcon(stage)), h('span', { text: stageLabel(stage) }), h('span', { class: 'muted small', text: String(jobs.length) })),
        jobs.map((job) => {
          const info = jobInfo(job.id) || job;
          const tone = jobTone(info.status);
          const row = h('button', { class: 'job-row' + (job.id === selected ? ' selected' : ''), type: 'button', role: 'option', 'aria-selected': String(job.id === selected), data: { navItem: '' } },
            h('span', { class: 'dot ' + tone + (info.status === 'running' ? ' pulse' : ''), title: jobStatusLabel(info.status) }),
            h('span', { class: 'job-row-main' }, h('span', { class: 'job-row-title', text: job.title || stageLabel(job.stage) }),
              h('span', { class: 'muted small', text: [harnessLabel(job.harness), profileLabel(job), job.machine || workerMachine(job.worker_id), (job.cycle || 0) > 0 ? 'repair ' + job.cycle : '', job.attempt > 1 ? 'attempt ' + job.attempt : ''].filter(Boolean).join(' · ') })),
            job.started_at ? elapsed(job.started_at, info.status === 'running' ? null : job.completed_at || job.started_at, 'elapsed mono small') : h('span', { class: 'muted small', text: jobStatusLabel(info.status) }));
          row.addEventListener('click', () => selectJob(job.id, true));
          return row;
        })));
    });
    renderJobSwitch(run, selected);
    if (selected && selected !== agent?.jobId) selectJob(selected, false);
    renderModes();
  }
  function selectJob(jobId, explicit) {
    if (explicit) { view.jobId = jobId; agentJob = jobId; syncHash(); agentsPane.classList.remove('show-jobs'); jobSwitch.setAttribute('aria-expanded', 'false'); if (mobile() && view.tab !== 'agents') setTab('agents'); }
    if (agent?.jobId === jobId) return;
    agent?.destroy();
    agent = createAgentPanel(jobId, {});
    agentSlot.replaceChildren(agent.el);
    for (const row of jobList.querySelectorAll('.job-row')) row.classList.remove('selected');
    renderAgentsList();
  }

  // ---------------------------------------------------------------- plan
  function renderPlan() {
    const run = view.run, card = view.card;
    const plan = run?.plan;
    const approved = card?.approved_plan_task;
    const sig = JSON.stringify([plan, approved, (run?.jobs || []).filter((job) => job.stage === 'implement').map((job) => job.title + job.status)]);
    renderIfChanged(planPane, sig, () => {
      const parts = [];
      if (approved) parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Approved in brainstorm' }), h('h3', { text: approved.title }), markdown(approved.prompt),
        approved.acceptance_criteria?.length ? h('div', null, h('p', { class: 'eyebrow', text: 'Acceptance criteria' }), h('ul', { class: 'criteria' }, approved.acceptance_criteria.map((item) => h('li', { text: item })))) : null));
      if (!plan) {
        parts.push(emptyState('No plan recorded yet', !run ? 'Planning starts when the task moves to Plan.' : ['planning', 'queued'].includes(run.status) ? 'The planner is working on it.' : 'This run has no recorded plan.'));
        return parts;
      }
      const titles = new Map(plan.tasks.map((task) => [task.id, task.title]));
      const jobs = (run.jobs || []).filter((job) => job.stage === 'implement');
      parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Plan' }), plan.summary ? markdown(plan.summary) : null,
        h('ol', { class: 'plan-tasks' }, plan.tasks.map((task) => {
          const job = jobs.filter((item) => item.title === task.title).at(-1);
          const tone = job ? jobTone(job.status) : 'queued';
          return h('li', { class: 'plan-task' },
            h('div', { class: 'plan-task-head' }, h('span', { class: 'dot ' + tone, title: job ? jobStatusLabel(job.status) : 'Not started' }), h('strong', { text: task.title }),
              task.harness ? chip(harnessLabel(task.harness), 'harness') : null, job ? h('span', { class: 'muted small', text: jobStatusLabel(job.status) + (job.machine ? ' · ' + job.machine : '') }) : null),
            task.depends_on?.length ? h('div', { class: 'plan-deps muted small' }, 'After: ', task.depends_on.map((id) => chip(titles.get(id) || id, 'muted'))) : null,
            h('details', { class: 'plan-prompt' }, h('summary', { text: 'Instructions' }), markdown(task.prompt || '')));
        }))));
      return parts;
    });
  }

  // ---------------------------------------------------------------- evidence
  const imageUrls = [];
  function artifactView(artifact) {
    const meta = h('span', { class: 'muted small', text: [artifact.machine, artifact.size ? Math.round(artifact.size / 1024) + ' KB' : '', fmtDateTime(artifact.created_at)].filter(Boolean).join(' · ') });
    if (artifact.kind === 'image' || /^image\//.test(artifact.mime || '')) {
      const img = h('img', { class: 'artifact-img', alt: artifact.name, loading: 'lazy' });
      const figure = h('figure', { class: 'artifact image' }, h('div', { class: 'artifact-frame' }, spinner('Loading image')), h('figcaption', null, h('span', { class: 'mono small', text: artifact.name }), meta));
      apiBlob('/artifacts/' + encodeURIComponent(artifact.id) + '/file').then((blob) => {
        const url = URL.createObjectURL(blob); imageUrls.push(url); img.src = url;
        const link = h('a', { href: url, target: '_blank', rel: 'noopener', 'aria-label': 'Open ' + artifact.name + ' full size' }, img);
        figure.firstElementChild.replaceChildren(link);
      }).catch((error) => figure.firstElementChild.replaceChildren(h('p', { class: 'muted small', text: error.message })));
      return figure;
    }
    const details = h('details', { class: 'artifact file' }, h('summary', null, icon('file'), h('span', { class: 'mono small', text: artifact.name }), meta));
    details.addEventListener('toggle', () => {
      if (!details.open || details.dataset.loaded) return;
      details.dataset.loaded = '1';
      const box = h('pre', { class: 'tx-pre', text: 'Loading…' });
      details.append(box);
      apiBlob('/artifacts/' + encodeURIComponent(artifact.id) + '/file').then(async (blob) => {
        let text = await blob.text();
        if (/json/.test(artifact.mime || '')) { try { text = JSON.stringify(JSON.parse(text), null, 2); } catch { /* raw */ } }
        box.textContent = text.slice(0, 60000);
      }).catch((error) => { box.textContent = error.message; });
    });
    return details;
  }
  function renderEvidence() {
    const run = view.run, card = view.card;
    const sig = JSON.stringify([run?.updated_at, (run?.jobs || []).map((job) => job.id + job.status), run?.artifacts?.length, card?.completion, run?.deployments]);
    renderIfChanged(evidencePane, sig, () => {
      if (!run) return emptyState('No evidence yet', 'Tests, reviews, commits and screenshots appear here as the swarm works.');
      const cycle = run.cycle || 0;
      const latest = (stage) => (run.jobs || []).filter((job) => job.stage === stage).sort((a, b) => String(b.completed_at || b.created_at).localeCompare(String(a.completed_at || a.created_at)));
      const parts = [];
      const tests = latest('test');
      parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Tests' }), tests.length ? tests.slice(0, 3).map((job) => {
        const commands = job.result?.data?.commands || [];
        return h('div', { class: 'evidence-block' },
          h('div', { class: 'evidence-head' }, pill(jobTone(job.status), job.status === 'succeeded' ? 'Passed' : jobStatusLabel(job.status)), h('span', { class: 'muted small', text: [job.machine, fmtDateTime(job.completed_at), (job.cycle || 0) !== cycle ? 'earlier cycle' : ''].filter(Boolean).join(' · ') })),
          commands.length ? h('ul', { class: 'check-list' }, commands.map((command) => h('li', { class: command.returncode === 0 ? 'ok' : 'error' },
            icon(command.returncode === 0 ? 'check' : 'x'), h('code', { class: 'mono', text: (command.argv || []).join(' ') }),
            h('span', { class: 'muted small', text: [Number.isInteger(command.returncode) && command.returncode !== 0 ? 'exit ' + command.returncode : '', Number.isFinite(command.duration_s) ? fmtDuration(command.duration_s) : ''].filter(Boolean).join(' · ') })))) : null,
          job.result?.summary && job.status !== 'succeeded' ? markdown(job.result.summary) : null);
      }) : h('p', { class: 'muted', text: 'No test run yet.' })));
      const reviews = latest('review');
      parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Review' }), reviews.length ? reviews.slice(0, 2).map((job) => h('div', { class: 'evidence-block' },
        h('div', { class: 'evidence-head' }, pill(job.status === 'succeeded' ? 'success' : job.status === 'failed' ? 'attention' : jobTone(job.status), job.status === 'succeeded' ? 'Approved' : job.status === 'failed' ? 'Changes requested' : jobStatusLabel(job.status)),
          h('span', { class: 'muted small', text: [harnessLabel(job.harness), job.machine, fmtDateTime(job.completed_at)].filter(Boolean).join(' · ') })),
        job.result?.summary ? markdown(job.result.summary) : null)) : h('p', { class: 'muted', text: 'No review yet.' })));
      const commits = [];
      if (run.base_commit) commits.push(['Base', run.base_commit]);
      for (const job of (run.jobs || []).filter((item) => item.result?.data?.git?.head && ['implement'].includes(item.stage))) commits.push([job.title || 'Implement', job.result.data.git.head]);
      if (run.tested_commit) commits.push(['Tested', run.tested_commit]);
      if (run.verified_commit) commits.push(['Verified', run.verified_commit]);
      if (card?.merge?.merge_commit) commits.push(['Merge commit', card.merge.merge_commit]);
      parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Checkpoints' }), commits.length ? h('dl', { class: 'kv' }, commits.flatMap(([label, sha]) => [h('dt', { text: label }),
        h('dd', null, h('code', { class: 'mono', text: String(sha).slice(0, 12), title: sha }), h('button', { class: 'icon-btn xs', type: 'button', 'aria-label': 'Copy commit', on: { click: () => copyText(sha) } }, icon('copy')))]))
        : h('p', { class: 'muted', text: 'No commits recorded yet.' }),
        card?.merge?.pr_url ? h('p', null, h('a', { href: card.merge.pr_url, target: '_blank', rel: 'noopener noreferrer', text: 'Pull request #' + card.merge.pr_number + ' →' })) : null));
      if (run.deployments?.length) parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Deployments' }), h('ul', { class: 'rows' }, run.deployments.map((item) => h('li', { class: 'row' },
        pill(item.status === 'healthy' ? 'success' : item.status === 'failed' ? 'failed' : 'attention', item.environment + ' · ' + (item.status || 'unknown')),
        h('code', { class: 'mono small', text: String(item.head || '').slice(0, 10) }), h('span', { class: 'muted small', text: fmtDateTime(item.completed_at) }))))));
      const artifacts = run.artifacts || [];
      const images = artifacts.filter((a) => a.kind === 'image' || /^image\//.test(a.mime || ''));
      const files = artifacts.filter((a) => !images.includes(a) && a.kind !== 'bundle' && !/bundle/.test(a.name || ''));
      parts.push(h('section', { class: 'doc-section' }, h('h2', { text: 'Artifacts' }),
        images.length ? h('div', { class: 'artifact-grid' }, images.map(artifactView)) : null,
        files.length ? h('div', { class: 'artifact-files' }, files.map(artifactView)) : null,
        !images.length && !files.length ? h('p', { class: 'muted', text: 'No screenshots or files were attached.' }) : null));
      return parts;
    });
  }

  // ---------------------------------------------------------------- details
  function renderDetails() {
    const run = view.run, card = view.card;
    const sig = JSON.stringify([card?.updated_at, run?.updated_at]);
    renderIfChanged(detailsPane, sig, () => {
      const rows = [['Card', card?.id], ['Run', run?.id], ['Project', projectName(card?.project || run?.project)], ['Lane', card ? laneLabel(card.lane) : ''],
        ['Status', card?.status || run?.status], ['Mode', card ? (card.autopilot ? 'Auto' : 'Manual') : ''], ['Completion', card?.completion_action],
        ['Source branch', card?.source_context?.branch || run?.source_context?.branch], ['Target branch', card?.target_branch || run?.target_branch],
        ['Lead', harnessLabel(card?.assignee?.harness || run?.brain_harness)], ['Auto-fix CI', card ? (card.ci_autofix ? 'On' : 'Off') : ''],
        ['Created', fmtDateTime(card?.created_at || run?.created_at)], ['Updated', fmtDateTime(card?.updated_at || run?.updated_at)],
        ['First agent action', fmtDateTime(card?.first_action_at)], ['Summary', run?.summary || card?.summary]].filter(([, value]) => value);
      const raw = (value) => value ? JSON.stringify(Object.fromEntries(Object.entries(value).filter(([key]) => !['events', 'jobs', 'messages'].includes(key))), null, 2) : '';
      return [h('section', { class: 'doc-section' }, h('h2', { text: 'Details' }), h('dl', { class: 'kv' }, rows.flatMap(([label, value]) => [h('dt', { text: label }), h('dd', { text: String(value) })]))),
        card?.description ? h('section', { class: 'doc-section' }, h('h2', { text: 'Task description' }), markdown(card.description)) : null,
        h('section', { class: 'doc-section' }, h('h2', { text: 'Raw records' }),
          card ? h('details', { class: 'raw' }, h('summary', { text: 'Card JSON' }), h('pre', { class: 'tx-pre', text: raw(card) })) : null,
          run ? h('details', { class: 'raw' }, h('summary', { text: 'Run JSON (without jobs, events and messages)' }), h('pre', { class: 'tx-pre', text: raw(run) })) : null,
          run?.jobs?.length ? h('details', { class: 'raw' }, h('summary', { text: 'Jobs (' + run.jobs.length + ')' }), h('pre', { class: 'tx-pre', text: JSON.stringify(run.jobs.map((job) => ({ ...job, prompt: short(job.prompt, 400) })), null, 2) })) : null)];
    });
  }

  function renderTabContent() {
    if (view.tab === 'plan') renderPlan();
    else if (view.tab === 'evidence') renderEvidence();
    else if (view.tab === 'details') renderDetails();
  }
  function renderAll() {
    queueMicrotask(runPendingDo);
    renderHead();
    renderConversation();
    renderAgentsList();
    renderTabContent();
  }

  cleanups.push(on('needs', renderHead));
  const resize = () => setTab(view.tab, false);
  window.addEventListener('resize', resize);
  cleanups.push(() => window.removeEventListener('resize', resize));
  setTab(view.tab, false);
  loadAll();

  return {
    update(next) {
      const cardId = next.name === 'task' ? next.parts[1] : null, runId = next.name === 'run' ? next.parts[1] : null;
      if (cardId !== view.cardId || (runId && runId !== view.runId)) return false;
      if (next.params.get('do')) { pendingDo = next.params.get('do'); route = next; queueMicrotask(runPendingDo); }
      const tab = next.params.get('tab') || 'chat', job = next.params.get('job');
      if (job && job !== agent?.jobId) selectJob(job, true);
      if (tab !== view.tab) setTab(tab, false);
      return true;
    },
    destroy() {
      for (const off of cleanups) off();
      for (const off of feedCleanups) off();
      offRun?.(); releaseRun?.(); agent?.destroy();
      for (const url of imageUrls) URL.revokeObjectURL(url);
    },
  };
}
