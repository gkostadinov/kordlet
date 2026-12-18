// Chat bubbles shared by the task conversation and Home's "Ask the hub" thread:
// user messages, steering messages, hub/brain replies (markdown), live "Thinking…" replies
// that stream the answer job's transcript, deploy approvals and pending local messages.

import { h, icon, markdown, spinner, elapsed, fmtClock, harnessLabel, toDate } from './ui.js';
import { state, on, openTranscript, workerMachine } from './store.js';
import { discardPending, sendMessage, decideApproval, applyProposal, dismissProposal } from './actions.js';
import { pendingProposal, proposalLines, proposalHeading, proposalStatusText, proposalWarning } from './proposals.js';
import { agentMessageLabel } from './model.js';

const SOURCE_LABEL = {
  controller_live: 'Live status', controller_evidence: 'From recorded evidence', controller: 'Kordlet', agent_evidence: 'Agent answer',
  controller_deploy: 'Deploy', agent_pending: 'Kordlet',
};

function time(value) {
  const date = toDate(value);
  return date ? h('time', { class: 'msg-time', dateTime: date.toISOString(), text: fmtClock(date), title: date.toLocaleString() }) : null;
}

/** Thinking… bubble for a queued/running answer job; streams its transcript's latest message. */
export function thinkingBubble(job, cleanups, fallbackText = '') {
  const who = job ? [harnessLabel(job.harness), job.machine || workerMachine(job.worker_id)].filter(Boolean).join(' on ') : '';
  const status = h('div', { class: 'thinking-line' }, spinner('Thinking'),
    h('span', { text: job?.status === 'running' ? 'Thinking…' + (who ? ' (agent ' + who + ')' : '') : 'Waiting for an answer agent…' }),
    job?.started_at ? elapsed(job.started_at, null, 'elapsed mono small') : null);
  const live = h('div', { class: 'thinking-text' });
  if (fallbackText) live.append(markdown(fallbackText, 'muted'));
  const bubble = h('div', { class: 'msg assistant thinking' }, h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'Kordlet' })), status, live);
  if (job?.id && job.status === 'running') {
    cleanups.push(openTranscript(job.id));
    let lastText = '';
    const paint = () => {
      const rec = state.transcripts.get(job.id);
      if (!rec) return;
      let latest = null;
      for (const entry of rec.entries.values()) if (entry.kind === 'message' && (!latest || (entry.seq || 0) >= (latest.seq || 0))) latest = entry;
      if (latest?.text && latest.text !== lastText) { lastText = latest.text; live.replaceChildren(markdown(latest.text)); }
    };
    cleanups.push(on('transcript:' + job.id, paint));
    paint();
  }
  return bubble;
}

function approvalActions(message, run) {
  const approval = (run?.approvals || []).find((item) => item.id === message.approval_id);
  if (!approval || approval.status !== 'pending') return approval ? h('p', { class: 'muted small', text: { approved: 'Approved', rejected: 'Declined' }[approval.status] || 'Approval ' + approval.status }) : null;
  const approve = h('button', { class: 'btn primary sm', type: 'button', text: 'Approve ' + approval.environment });
  const decline = h('button', { class: 'btn sm', type: 'button', text: 'Decline' });
  approve.addEventListener('click', async () => { approve.disabled = decline.disabled = true; await decideApproval(run.id, approval, 'approve'); });
  decline.addEventListener('click', async () => { approve.disabled = decline.disabled = true; await decideApproval(run.id, approval, 'reject'); });
  return h('div', { class: 'msg-actions' }, approve, decline);
}

/**
 * CHAT-PROPOSALS-01: the task change an answer proposed, as the controller checked it: each change and what it does
 * in plain words, running work it stops called out, and Apply / Cancel while it is pending. A block the controller
 * did not offer leaves a short note instead.
 */
function proposalView(message, run) {
  const proposal = message.proposal;
  if (!proposal) return message.proposal_note ? h('p', { class: 'proposal-note muted small', text: message.proposal_note }) : null;
  const pending = pendingProposal(message);
  const lines = proposalLines(proposal).map((line) => h('li', { class: line.stops ? 'stops' : '' }, line.stops ? icon('alert') : null, h('span', { text: line.text }),
    line.quote ? h('blockquote', { class: 'proposal-quote small', text: line.quote }) : null));
  const card = run?.card_id && state.cards?.get ? state.cards.get(run.card_id) || null : null;
  const box = h('div', { class: 'proposal ' + (proposal.status || 'pending'), data: { proposal: proposal.id } },
    h('div', { class: 'proposal-head' }, icon(proposal.stops_running ? 'alert' : 'spark'), h('strong', { text: proposalHeading(proposal) })),
    h('ul', { class: 'proposal-effects' }, ...lines));
  if (!pending) {
    box.append(h('div', { class: 'msg-status small' }, icon(proposal.status === 'applied' ? 'check' : proposal.status === 'refused' ? 'alert' : 'stop'),
      h('span', { text: proposalStatusText(proposal) })));
    return box;
  }
  const warning = proposalWarning(proposal);
  if (warning) box.append(h('p', { class: 'proposal-warning small', text: warning }));
  const apply = h('button', { class: 'btn primary sm', type: 'button', text: 'Apply' });
  const dismiss = h('button', { class: 'btn sm', type: 'button', text: 'Cancel' });
  apply.addEventListener('click', async () => { apply.disabled = dismiss.disabled = true; await applyProposal(run.id, proposal, { card }); });
  dismiss.addEventListener('click', async () => { apply.disabled = dismiss.disabled = true; await dismissProposal(run.id, proposal); });
  box.append(h('div', { class: 'msg-actions' }, apply, dismiss));
  return box;
}

/** Render one recorded run message. */
export function messageView(message, run, cleanups) {
  if (message.role === 'user' && message.kind === 'steer') {
    const job = run?.jobs?.find((item) => item.id === message.job_id);
    const steer = job?.steering?.find((item) => item.id === message.steer_id);
    const status = steer?.status || 'pending';
    return h('div', { class: 'msg user steer ' + status, data: { id: message.id } },
      h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'You → ' + (job?.title || 'agent') }), message.mode === 'interrupt' ? h('span', { class: 'chip xs warn', text: 'Interrupt' }) : null, time(message.created_at)),
      h('div', { class: 'msg-text', text: message.text }),
      h('div', { class: 'msg-status small' }, status === 'applied' ? icon('check') : status === 'rejected' ? icon('alert') : spinner('Pending'),
        h('span', { text: status === 'applied' ? 'Delivered to the agent' : status === 'rejected' ? 'Not delivered' + (steer?.reason ? ' — ' + steer.reason : '') : message.mode === 'interrupt' ? 'Interrupting…' : 'Delivered at the agent’s next step' })));
  }
  if (message.role === 'user') {
    return h('div', { class: 'msg user', data: { id: message.id } },
      h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'You' }), time(message.created_at)),
      h('div', { class: 'msg-text', text: message.text }));
  }
  if (message.role === 'assistant' && ['queued', 'running', 'preparing', 'responding'].includes(message.status) && message.job_id) {
    const job = run?.jobs?.find((item) => item.id === message.job_id) || null;
    return thinkingBubble(job, cleanups, message.text && message.status !== 'queued' ? message.text : '');
  }
  // AGENT-KORDLET-01: a message between two cards' agents shows who wrote it to whom; its text is the agent's own,
  // untrusted, so it is shown as plain text.
  if (message.kind === 'agent_message' || message.role === 'agent') {
    return h('div', { class: 'msg notice agent-message', data: { id: message.id } }, icon('spark'),
      h('div', { class: 'msg-notice-body' },
        h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: agentMessageLabel(message) }), h('span', { class: 'chip xs', text: 'Agent data' })),
        h('div', { class: 'msg-text', text: message.text || '' })),
      time(message.created_at));
  }
  const statusUpdate = message.role === 'assistant' && !message.in_reply_to && !message.source;
  if (statusUpdate || message.role === 'system') {
    return h('div', { class: 'msg notice', data: { id: message.id } }, icon('spark'), h('div', { class: 'msg-notice-body' }, markdown(message.text)), time(message.created_at));
  }
  const job = message.job_id ? run?.jobs?.find((item) => item.id === message.job_id) : null;
  const label = SOURCE_LABEL[message.source] || 'Kordlet';
  const by = message.source === 'agent_evidence' && job ? harnessLabel(job.harness) + ' on ' + (job.machine || workerMachine(job.worker_id)) : '';
  return h('div', { class: 'msg assistant' + (message.status === 'failed' ? ' failed' : ''), data: { id: message.id } },
    h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'Kordlet' }), h('span', { class: 'msg-source', text: label + (by ? ' · ' + by : '') }), time(message.created_at)),
    markdown(message.text || ''),
    message.status === 'awaiting_approval' || message.approval_id ? approvalActions(message, run) : null,
    proposalView(message, run));
}

/** Locally pending message (sending / failed) for a run. */
export function pendingView(runId, item) {
  return h('div', { class: 'msg user pending ' + item.status },
    h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'You' })),
    h('div', { class: 'msg-text', text: item.text }),
    h('div', { class: 'msg-status small' },
      item.status === 'failed' ? icon('alert') : spinner('Sending'),
      h('span', { text: item.status === 'failed' ? 'Not sent — ' + (item.error || 'error') : item.status === 'sent' ? 'Sent' : 'Sending…' }),
      item.status === 'failed' ? h('button', { class: 'link-btn', type: 'button', text: 'Retry', on: { click: () => sendMessage(runId, item.text, item.kind) } }) : null,
      item.status === 'failed' ? h('button', { class: 'link-btn', type: 'button', text: 'Discard', on: { click: () => discardPending(runId, item.localId) } }) : null));
}
