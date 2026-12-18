// Agent panel: one job's header, live transcript, steering bar and session resume details.
// Used by the Task page (full) and the Live wall (compact).

import { h, icon, pill, elapsed, setElapsed, harnessLabel, markdown, confirmDialog, stageIcon, autoGrow, renderIfChanged, plural, withMenu } from './ui.js';
import { cardMenuItems } from './menus.js';
import { on, jobInfo, state } from './store.js';
import { stageLabel, jobTone, jobStatusLabel, sessionInfo } from './model.js';
import { createTranscript, resumeDisclosure } from './transcript.js';
import { steerJob, cancelRun } from './actions.js';

function headerSignature(job) {
  return JSON.stringify([job?.status, job?.title, job?.harness, job?.machine, job?.started_at, job?.finished_at || job?.completed_at,
    job?.steerable, job?.counts, job?.session_id, job?.runJob?.result?.data?.session?.session_id]);
}

/** Context shown when a controller cannot provide a live transcript for this job. */
function fallbackSummary(job) {
  const result = job?.runJob?.result || job?.result;
  const parts = [];
  // DEST-UPDATE-VIEW-01: a merge whose branch moved on after testing published nothing, and a linked task carries it on.
  if (job?.stage === 'merge' && result?.error === 'destination_changed') {
    parts.push(h('div', { class: 'tx-fallback-summary' }, h('p', { class: 'eyebrow', text: 'What happens next' }),
      h('p', { text: 'Nothing was lost. A linked update task merges the newer branch into this change and fixes any conflicts, once any other change merging into that branch is done; fresh tests and review run there, then it merges. The task page links to it.' })));
  }
  if (result?.summary) parts.push(h('div', { class: 'tx-fallback-summary' }, h('p', { class: 'eyebrow', text: 'Recorded result' }), markdown(result.summary)));
  const commands = result?.data?.commands;
  if (Array.isArray(commands) && commands.length) {
    parts.push(h('ul', { class: 'check-list' }, commands.map((command) => h('li', { class: command.returncode === 0 ? 'ok' : 'error' },
      icon(command.returncode === 0 ? 'check' : 'x'), h('code', { class: 'mono', text: (command.argv || []).join(' ') }),
      Number.isFinite(command.duration_s) ? h('span', { class: 'muted', text: Math.round(command.duration_s) + 's' }) : null))));
  }
  if (!parts.length) parts.push(h('p', { class: 'muted', text: job?.status === 'running' ? 'The agent is working. Its live transcript will appear here once the worker reports activity.' : 'No live transcript was recorded for this job.' }));
  return h('div', { class: 'tx-fallback' }, ...parts);
}

export function createAgentPanel(jobId, { compact = false, showTask = false, onClose = null } = {}) {
  const header = h('div', { class: 'agent-head' });
  const resumeSlot = h('div', { class: 'agent-resume' });
  const steerSlot = h('div', { class: 'agent-steer' });
  const transcript = createTranscript(jobId, {
    compact,
    empty: (reason) => reason === 'unavailable' ? fallbackSummary(jobInfo(jobId)) : jobInfo(jobId)?.status === 'running'
      ? h('div', { class: 'tx-empty' }, h('span', { class: 'spinner' }), h('span', { class: 'muted', text: 'Waiting for the agent’s first output…' }))
      : fallbackSummary(jobInfo(jobId)),
  });
  const root = h('section', { class: 'agent' + (compact ? ' compact' : ''), 'aria-label': 'Agent transcript' }, header, compact ? null : resumeSlot, transcript.el, steerSlot);
  let steer = null;

  // The panel's context menu is attached once; each header render reuses its ⋯ button.
  let menuButton = null;
  function taskMenu(job) {
    if (!showTask || !job.card_id || !state.cards.get(job.card_id)) return null;
    menuButton ||= withMenu(header, () => cardMenuItems(state.cards.get(job.card_id)), { buttonClass: 'row-menu-btn always' });
    return menuButton;
  }

  function renderHeader() {
    const job = jobInfo(jobId) || { id: jobId };
    if (!renderIfChanged(header, headerSignature(job), () => {
      const tone = jobTone(job.status);
      const title = h('div', { class: 'agent-title' },
        h('span', { class: 'agent-stage', title: stageLabel(job.stage) }, icon(stageIcon(job.stage))),
        h('div', { class: 'agent-title-text' },
          showTask && job.task_title ? h('a', { class: 'agent-task', href: job.card_id ? '#/task/' + encodeURIComponent(job.card_id) + '?job=' + encodeURIComponent(job.id) : '#/live', text: job.task_title }) : null,
          h('div', { class: 'agent-name' }, h('strong', { text: job.title || stageLabel(job.stage) }),
            h('span', { class: 'muted', text: [stageLabel(job.stage), job.harness ? harnessLabel(job.harness) : 'Trusted checks', job.machine].filter(Boolean).join(' · ') }))));
      const meta = h('div', { class: 'agent-meta' }, pill(tone, jobStatusLabel(job.status)),
        job.started_at ? elapsed(job.started_at, job.finished_at || job.completed_at, 'elapsed mono') : null,
        !compact && job.counts ? h('span', { class: 'muted small', text: [job.counts.tools ? plural(job.counts.tools, 'tool') : '', job.counts.edits ? plural(job.counts.edits, 'edit') : '', job.counts.errors ? plural(job.counts.errors, 'error') : ''].filter(Boolean).join(' · ') }) : null,
        onClose ? h('button', { class: 'icon-btn sm', type: 'button', 'aria-label': 'Close transcript', on: { click: onClose } }, icon('x')) : null,
        // On the Live wall each panel offers the task's menu (Open, Edit, Move, Cancel, Delete).
        taskMenu(job));
      return [title, meta];
    })) {
      // Same header; keep the ticking timer in sync with a new finish time if any.
      const timer = header.querySelector('.elapsed');
      if (timer && job.started_at) setElapsed(timer, job.started_at, job.finished_at || job.completed_at);
    }
    if (!compact) {
      const session = sessionInfo(job.runJob || job, job);
      renderIfChanged(resumeSlot, JSON.stringify(session), () => resumeDisclosure(session));
    }
    renderSteer(job);
  }

  function renderSteer(job) {
    const running = job.status === 'running';
    const steerable = running && job.steerable === true;
    const key = steerable ? 'on' : running ? 'running:' + (state.liveAvailable === false ? 'nolive' : 'blocked') : 'off';
    if (steerSlot.dataset.state === key) { steer?.update(job); return; }
    steerSlot.dataset.state = key;
    steer = null;
    steerSlot.replaceChildren();
    if (steerable) { steer = steerBar(job, compact); steerSlot.append(steer.el); }
    else if (running && !compact) {
      steerSlot.append(h('div', { class: 'steer-note muted' }, icon('alert'),
        h('span', { text: state.liveAvailable === false ? 'Steering needs the updated controller.' : 'This agent cannot be steered yet (no live session reported, or a trusted command stage).' }),
        job.run_id ? h('button', { class: 'btn ghost danger sm', type: 'button', text: 'Cancel task', on: { click: () => confirmCancel(job.run_id) } }) : null));
    }
  }

  const offs = [on('live', renderHeader), on('transcript:' + jobId, () => renderHeader())];
  const runId = jobInfo(jobId)?.run_id;
  if (runId) offs.push(on('run:' + runId, renderHeader));
  renderHeader();

  return {
    el: root,
    jobId,
    focusSteer: () => steer?.focus(),
    destroy() { transcript.destroy(); for (const off of offs) off(); },
  };
}

async function confirmCancel(runId) {
  if (await confirmDialog({ title: 'Cancel this task?', body: 'Queued jobs are cancelled and running agents are asked to stop. Evidence is kept.', confirm: 'Cancel task', cancel: 'Keep running', tone: 'danger' })) cancelRun(runId);
}

/** Steering bar: send guidance the agent picks up at its next step, or interrupt and redirect. */
function steerBar(job, compact) {
  const textarea = h('textarea', { class: 'steer-input', rows: compact ? 1 : 2, maxlength: 8000,
    placeholder: compact ? 'Guide this agent…' : 'Guide the agent — it picks this up at its next step', 'aria-label': 'Guidance for the agent' });
  const used = (job.steering || []).filter((item) => item.status !== 'rejected').length;
  const hint = h('span', { class: 'steer-hint muted small', text: used ? used + ' of 10 steering messages used' : '↵ send · Shift↵ new line' });
  const send = h('button', { class: 'btn primary sm', type: 'submit' }, icon('send'), h('span', { text: compact ? 'Send' : 'Send guidance' }));
  const interrupt = h('button', { class: 'btn warn sm', type: 'button', title: 'Stop the current turn and continue with this message' }, icon('stop'), h('span', { text: compact ? 'Interrupt' : 'Interrupt & redirect' }));
  const cancel = compact ? null : h('button', { class: 'btn ghost danger sm steer-cancel', type: 'button', text: 'Cancel task', on: { click: () => confirmCancel(job.run_id) } });
  const form = h('form', { class: 'steer' + (compact ? ' compact' : '') }, textarea,
    h('div', { class: 'steer-actions' }, send, interrupt, compact ? null : hint, h('span', { class: 'spacer' }), cancel));
  if (!compact) autoGrow(textarea, 180);
  let busy = false;
  const submit = async (mode) => {
    const text = textarea.value.trim();
    if (!text || busy) return;
    busy = true; send.disabled = interrupt.disabled = true;
    textarea.value = ''; textarea.dispatchEvent(new Event('input'));
    const result = await steerJob(job.id, text, mode);
    busy = false; send.disabled = interrupt.disabled = false;
    if (!result && !textarea.value) textarea.value = '';  // failed bubble offers Retry; the box stays free for new text
    textarea.focus();
  };
  form.addEventListener('submit', (event) => { event.preventDefault(); submit('queue'); });
  interrupt.addEventListener('click', () => submit('interrupt'));
  textarea.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); submit((event.metaKey || event.ctrlKey) && event.altKey ? 'interrupt' : 'queue'); }
  });
  return {
    el: form,
    focus: () => textarea.focus(),
    update(next) { const count = (next.steering || []).filter((item) => item.status !== 'rejected').length; if (count) hint.textContent = count + ' of 10 steering messages used'; },
  };
}
