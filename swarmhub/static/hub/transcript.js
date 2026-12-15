// Live transcript renderer: Claude Code–style feed of one agent job.
//
// Entries are patched in place by id (a tool call that starts and later completes is one row
// whose status changes), inserted in (ts, seq) order, and the view follows the tail unless the
// reader scrolled up — then a "Jump to latest" pill counts what arrived meanwhile.

import { h, icon, markdown, spinner, short, copyText } from './ui.js';
import { state, on, openTranscript } from './store.js';
import { shellView, shortDir, toolName, usageText } from './model.js';
import { discardSteer, steerJob } from './actions.js';

const OUTPUT_LINES = 12;

function parseInput(input) {
  if (input === null || input === undefined || input === '') return null;
  if (typeof input === 'object') return input;
  try { const value = JSON.parse(input); return value && typeof value === 'object' ? value : String(input); } catch { return String(input); }
}

function lineBlock(text, { tail = false, cls = 'tx-pre' } = {}) {
  const lines = String(text).replace(/\s+$/, '').split('\n');
  const pre = h('pre', { class: cls, tabIndex: 0 });
  const box = h('div', { class: 'tx-io' }, pre);
  const render = (all) => {
    if (all || lines.length <= OUTPUT_LINES) pre.textContent = lines.join('\n');
    else pre.textContent = (tail ? lines.slice(-OUTPUT_LINES) : lines.slice(0, OUTPUT_LINES)).join('\n');
  };
  render(false);
  if (lines.length > OUTPUT_LINES) {
    const more = h('button', { class: 'link-btn tx-more', type: 'button', text: (tail ? 'Show earlier ' : 'Show ') + (lines.length - OUTPUT_LINES) + ' more lines' });
    more.addEventListener('click', (event) => {
      event.stopPropagation();
      const expanded = more.dataset.expanded === '1';
      render(!expanded);
      more.dataset.expanded = expanded ? '0' : '1';
      more.textContent = expanded ? 'Show ' + (lines.length - OUTPUT_LINES) + ' more lines' : 'Show less';
    });
    if (tail) box.prepend(more); else box.append(more);
  }
  return box;
}

/** Pretty tool input: edits as a mini diff, shell commands as a command line, else JSON. */
function renderInput(entry) {
  const input = parseInput(entry.tool?.input);
  if (input === null) return null;
  if (typeof input === 'string') return lineBlock(input);
  if (typeof input.old_string === 'string' || typeof input.new_string === 'string') {
    const diff = h('pre', { class: 'tx-pre tx-diff', tabIndex: 0 });
    for (const line of String(input.old_string || '').split('\n')) if (line || input.old_string) diff.append(h('span', { class: 'del', text: '- ' + line }), '\n');
    for (const line of String(input.new_string || '').split('\n')) diff.append(h('span', { class: 'add', text: '+ ' + line }), '\n');
    return h('div', { class: 'tx-io' }, input.file_path ? h('div', { class: 'tx-io-path mono', text: input.file_path }) : null, diff);
  }
  if (typeof input.command === 'string' && Object.keys(input).length <= 3) return lineBlock('$ ' + input.command);
  return lineBlock(JSON.stringify(input, null, 2));
}

function statusMark(status, exitCode) {
  if (status === 'running') return h('span', { class: 'tx-mark running', title: 'Running' }, spinner('Running'));
  if (status === 'error') return h('span', { class: 'tx-mark error', title: Number.isInteger(exitCode) ? 'Exit ' + exitCode : 'Failed' }, icon('x'));
  if (status === 'stopped') return h('span', { class: 'tx-mark stopped', title: 'Stopped when the step ended' }, icon('stop'));
  return h('span', { class: 'tx-mark ok', title: 'Done' }, icon('check'));
}

const CHANGE = { add: ['add', '+'], update: ['update', '~'], delete: ['delete', '−'] };

// ---------------------------------------------------------------- per-kind renderers
/** A shell call's text in its row: the command without its plain `cd` prefixes, with the directory they lead to beside
 * it, under the agent's description when it gave one. Hovering the command shows it whole. */
function shellText(view, title) {
  const line = h('span', { class: 'tx-tool-cmd' },
    h('span', { class: 'tx-tool-title mono', text: short(view.command, 220), title: title || null }),
    view.dir ? h('span', { class: 'tx-tool-dir mono', text: 'in ' + shortDir(view.dir), title: view.dir }) : null);
  if (!view.description) return [line];
  return [h('span', { class: 'tx-tool-text' }, h('span', { class: 'tx-tool-desc', text: short(view.description, 220), title: view.description }), line)];
}

function renderTool(entry, ui) {
  const command = entry.kind === 'command';
  const name = command ? 'Run' : toolName(entry);
  const title = entry.tool?.title || (entry.files?.length ? '' : entry.text || '');
  const shell = shellView(entry);
  const meta = [];
  if (Number.isInteger(entry.exit_code) && entry.exit_code !== 0) meta.push('exit ' + entry.exit_code);
  const head = h('button', { class: 'tx-tool-head' + (shell?.description ? ' two-line' : ''), type: 'button', 'aria-expanded': String(!!ui.open) },
    statusMark(entry.status, entry.exit_code),
    h('span', { class: 'tx-tool-name', text: name }),
    ...(shell ? shellText(shell, title) : [h('span', { class: 'tx-tool-title mono', text: short(title, 220), title: title || null })]),
    meta.length ? h('span', { class: 'tx-tool-meta', text: meta.join(' · ') }) : null,
    icon(ui.open ? 'up' : 'down', 'tx-chevron'));
  const box = h('div', { class: 'tx-tool ' + (entry.status || 'ok') + (command ? ' command' : '') }, head);
  if (entry.files?.length) {
    box.append(h('ul', { class: 'tx-files' }, entry.files.map((file) => {
      const [cls, mark] = CHANGE[file.change] || CHANGE.update;
      return h('li', { class: 'tx-file ' + cls }, h('span', { class: 'tx-file-mark', text: mark, 'aria-label': file.change || 'update' }), h('span', { class: 'mono', text: file.path }));
    })));
  }
  // Trusted commands show their rolling output while they run.
  const showTail = command && entry.status === 'running' && entry.output;
  const body = h('div', { class: 'tx-tool-body', hidden: !ui.open && !showTail });
  if (ui.open) {
    const input = command ? null : renderInput(entry);
    if (input) body.append(h('div', { class: 'tx-io-label', text: 'Input' }), input);
    if (entry.output) body.append(h('div', { class: 'tx-io-label', text: 'Output' }), lineBlock(entry.output, { tail: command }));
    if (!input && !entry.output) body.append(h('p', { class: 'muted tx-io-empty', text: entry.status === 'running' ? 'Waiting for output…' : 'No output recorded.' }));
  } else if (showTail) {
    body.append(lineBlock(entry.output, { tail: true }));
  }
  box.append(body);
  head.addEventListener('click', () => { ui.open = !ui.open; ui.rerender(); });
  return box;
}

function renderTodo(entry) {
  const items = entry.items || [];
  const done = items.filter((item) => item.done).length;
  return h('div', { class: 'tx-todo' },
    h('div', { class: 'tx-todo-head' }, icon('todo'), h('span', { text: 'Plan' }), h('span', { class: 'muted', text: done + ' of ' + items.length + ' done' })),
    h('ul', null, items.map((item) => h('li', { class: item.done ? 'done' : '' },
      h('span', { class: 'tx-check', 'aria-hidden': 'true' }, item.done ? icon('check') : null),
      h('span', { text: item.text, 'aria-label': (item.done ? 'Done: ' : 'To do: ') + item.text })))));
}

function renderUser(entry) {
  const status = entry.status || 'applied';
  const label = { pending: entry.mode === 'interrupt' ? 'Interrupting…' : 'Queued · delivered at its next step', applied: 'Delivered', rejected: 'Not delivered', sending: 'Sending…', failed: 'Failed to send' }[status] || status;
  return h('div', { class: 'tx-user ' + status },
    h('div', { class: 'tx-user-meta' }, h('span', { text: 'You → agent' }), entry.mode === 'interrupt' ? h('span', { class: 'chip warn', text: 'Interrupt' }) : null),
    h('div', { class: 'tx-user-text', text: entry.text || '' }),
    h('div', { class: 'tx-user-status' }, status === 'pending' || status === 'sending' ? spinner('Pending') : status === 'applied' ? icon('check') : status === 'rejected' || status === 'failed' ? icon('alert') : null,
      h('span', { text: label + (entry.reason ? ' — ' + entry.reason : '') })));
}

function renderReasoning(entry, ui, compact) {
  const text = String(entry.text || '').trim();
  if (!text) return h('div', { class: 'tx-reason empty' }, h('span', { class: 'muted', text: 'Thinking…' }));
  const details = h('details', { class: 'tx-reason', open: ui.open });
  details.append(h('summary', null, h('span', { class: 'tx-reason-label', text: 'Thinking' }), h('span', { class: 'tx-reason-peek', text: short(text, compact ? 80 : 140) })),
    h('div', { class: 'tx-reason-body', text }));
  details.addEventListener('toggle', () => { ui.open = details.open; });
  return details;
}

function renderResult(entry, lastMessageText) {
  const usage = usageText(entry.usage);
  const failed = entry.status === 'error';
  const row = h('div', { class: 'tx-result' + (failed ? ' error' : '') },
    h('span', { class: 'tx-result-line' }, failed ? icon('alert') : icon('check'), h('span', { text: failed ? 'Turn ended with an error' : 'Turn complete' }), usage ? h('span', { class: 'muted', text: '· ' + usage }) : null));
  const text = String(entry.text || '').trim();
  if (text && text !== lastMessageText) row.append(h('details', { class: 'tx-result-text' }, h('summary', { text: 'Final result' }), markdown(text)));
  return row;
}

function renderEntry(entry, ui, ctx) {
  switch (entry.kind) {
    case 'message': return h('div', { class: 'tx-msg' }, markdown(entry.text || ''));
    case 'reasoning': return renderReasoning(entry, ui, ctx.compact);
    case 'tool': case 'command': return renderTool(entry, ui);
    case 'todo': return renderTodo(entry);
    case 'user': return renderUser(entry);
    case 'result': return renderResult(entry, ctx.lastMessageText);
    case 'error': return h('div', { class: 'tx-error' }, icon('alert'), h('div', null, markdown(entry.text || 'Error')));
    case 'system':
      if (entry.steer_id && entry.status === 'error') return renderUser({ ...entry, kind: 'user', status: 'rejected', reason: entry.text });
      return h('div', { class: 'tx-system' + (entry.status === 'error' ? ' error' : '') }, h('span', { text: entry.text || '' }));
    default: return h('div', { class: 'tx-system' }, h('span', { text: (entry.kind || 'event') + (entry.text ? ': ' + entry.text : '') }));
  }
}

const signature = (entry) => [entry.seq || 0, entry.status || '', (entry.text || '').length, (entry.output || '').length,
  entry.items ? JSON.stringify(entry.items) : '', entry.files?.length || 0, entry.reason || ''].join('|');

/**
 * Create a transcript for a job.
 * options: compact (Live wall), maxNodes (keep only the newest N rows), empty (fn → element for no-entries state)
 */
export function createTranscript(jobId, { compact = false, maxNodes = compact ? 160 : 4000, empty = null } = {}) {
  const scroller = h('div', { class: 'tx-scroll', tabIndex: 0, role: 'log', 'aria-label': 'Agent transcript', 'aria-live': 'polite', 'aria-relevant': 'additions' });
  const notice = h('div', { class: 'tx-notice' });
  const list = h('div', { class: 'tx-list' });
  const locals = h('div', { class: 'tx-locals' });
  const jump = h('button', { class: 'jump-pill', type: 'button', hidden: true }, icon('arrowDown'), h('span', { text: 'Jump to latest' }));
  const root = h('div', { class: 'tx' + (compact ? ' compact' : '') }, scroller, jump);
  scroller.append(notice, list, locals);

  const rows = new Map();        // id → {el, sig, entry, ui}
  const order = [];              // sorted [{id, key}]
  let following = true, unseen = 0, lastMessageText = '';
  const ctx = { compact, get lastMessageText() { return lastMessageText; } };

  const atBottom = () => scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 48;
  const scrollToEnd = () => { scroller.scrollTop = scroller.scrollHeight; };
  const updateJump = () => {
    jump.hidden = following;
    jump.lastElementChild.textContent = unseen ? unseen + ' new · Jump to latest' : 'Jump to latest';
  };
  scroller.addEventListener('scroll', () => {
    const bottom = atBottom();
    if (bottom !== following) { following = bottom; if (following) unseen = 0; updateJump(); }
  }, { passive: true });
  jump.addEventListener('click', () => { following = true; unseen = 0; scrollToEnd(); updateJump(); });

  const sortKey = (entry) => [Number(entry.ts) || 0, entry.seq || Number.MAX_SAFE_INTEGER];
  const compare = (a, b) => a[0] - b[0] || a[1] - b[1];

  function insertRow(id, element, key) {
    // Binary search for the insert position; the common case (append) is O(1).
    let lo = 0, hi = order.length;
    if (!order.length || compare(order[order.length - 1].key, key) <= 0) lo = order.length;
    else while (lo < hi) { const mid = (lo + hi) >> 1; if (compare(order[mid].key, key) <= 0) lo = mid + 1; else hi = mid; }
    const before = order[lo] ? rows.get(order[lo].id)?.el : null;
    order.splice(lo, 0, { id, key });
    list.insertBefore(element, before || null);
    return lo === order.length - 1;
  }

  function upsert(entry) {
    let row = rows.get(entry.id);
    const sig = signature(entry);
    if (row && row.sig === sig) return false;
    if (entry.kind === 'message' && entry.text) lastMessageText = String(entry.text).trim();
    if (!row) {
      row = { el: null, sig, entry, ui: { open: false } };
      row.ui.rerender = () => { const fresh = wrap(row.entry, row.ui); row.el.replaceWith(fresh); row.el = fresh; };
      row.el = wrap(entry, row.ui);
      rows.set(entry.id, row);
      insertRow(entry.id, row.el, sortKey(entry));
      if (rows.size > maxNodes) {
        const oldest = order.shift();
        rows.get(oldest.id)?.el.remove();
        rows.delete(oldest.id);
      }
      return true;
    }
    row.sig = sig; row.entry = entry;
    const fresh = wrap(entry, row.ui);
    row.el.replaceWith(fresh);
    row.el = fresh;
    return true;
  }

  function wrap(entry, ui) {
    const node = h('div', { class: 'tx-entry kind-' + (entry.kind || 'system'), data: { id: entry.id } });
    node.append(renderEntry(entry, ui, ctx));
    return node;
  }

  function renderNotice() {
    const rec = state.transcripts.get(jobId);
    const count = rows.size;
    notice.replaceChildren();
    if (rec?.truncated && count) notice.append(h('p', { class: 'tx-truncated muted', text: 'Earlier activity is not shown.' }));
    if (count) return;
    if (!rec || rec.loading || !rec.loaded) notice.append(h('div', { class: 'tx-empty' }, spinner(), h('span', { class: 'muted', text: 'Loading transcript…' })));
    else if (rec.unavailable) notice.append(empty ? empty('unavailable') : h('p', { class: 'tx-empty muted', text: 'A live transcript is not available for this job.' }));
    else if (rec.error) notice.append(h('p', { class: 'tx-empty error', text: rec.error.message }));
    else notice.append(empty ? empty('none') : h('p', { class: 'tx-empty muted', text: 'No activity recorded yet.' }));
  }

  function renderLocals() {
    const pending = state.localSteers.get(jobId) || [];
    locals.replaceChildren(...pending.map((item) => {
      const bubble = renderUser({ ...item, status: item.status, reason: item.error });
      if (item.status === 'failed') {
        bubble.append(h('div', { class: 'tx-user-actions' },
          h('button', { class: 'link-btn', type: 'button', text: 'Retry', on: { click: () => steerJob(jobId, item.text, item.mode) } }),
          h('button', { class: 'link-btn', type: 'button', text: 'Discard', on: { click: () => discardSteer(jobId, item.localId) } })));
      }
      return h('div', { class: 'tx-entry kind-user local' }, bubble);
    }));
    afterChange(pending.length > 0);
  }

  function afterChange(added) {
    if (following) requestAnimationFrame(scrollToEnd);
    else if (added) { unseen += added === true ? 1 : added; updateJump(); }
  }

  function sync(changed) {
    const rec = state.transcripts.get(jobId);
    if (!rec) return;
    const entries = changed && changed.length ? changed : [...rec.entries.values()];
    let added = 0;
    for (const entry of entries) {
      const isNew = !rows.has(entry.id);
      if (upsert(entry) && isNew) added += 1;
    }
    renderNotice();
    afterChange(added);
  }

  const release = openTranscript(jobId);
  const offs = [on('transcript:' + jobId, (changed) => sync(changed)), on('steers:' + jobId, renderLocals)];
  sync(null);
  renderLocals();
  requestAnimationFrame(scrollToEnd);

  return {
    el: root,
    focus: () => scroller.focus(),
    destroy() { release(); for (const off of offs) off(); },
  };
}

/** One line for copyable session resume commands. */
export function resumeDisclosure(session) {
  if (!session) return null;
  const app = { claude: 'Claude', omp: 'OMP', paseo: 'Paseo' }[session.harness] || 'Codex';
  const product = { claude: 'Claude Code', omp: 'OMP', paseo: 'Paseo' }[session.harness] || 'Codex';
  return h('div', { class: 'resume' },
    h('div', { class: 'resume-links' },
      session.remoteUrl ? h('a', { class: 'btn sm', href: session.remoteUrl, target: '_blank', rel: 'noopener noreferrer' }, icon('external'), h('span', { text: 'Open session remotely' })) : null,
      session.appUrl ? h('a', { class: 'btn sm app-link', href: session.appUrl, title: 'Opens only on ' + (session.machine || 'the machine that ran this job') },
        icon('external'), h('span', { text: 'Open in ' + app + ' app' + (session.machine ? ' (on ' + session.machine + ')' : '') })) : null,
      session.command ? h('details', { class: 'resume-more' },
        h('summary', null, icon('terminal'), h('span', { text: 'Resume in a terminal' })),
        h('div', { class: 'resume-body' },
          h('p', { class: 'muted small', text: 'Continue this exact ' + product + ' session on ' + (session.machine || 'its machine') + '.' }),
          h('div', { class: 'resume-cmd' }, h('code', { class: 'mono', text: session.command }),
            h('button', { class: 'icon-btn sm', type: 'button', 'aria-label': 'Copy resume command', title: 'Copy', on: { click: () => copyText(session.command) } }, icon('copy'))),
          session.id ? h('p', { class: 'muted small' }, 'Session ', h('code', { class: 'mono', text: session.id })) : null,
          session.hint ? h('p', { class: 'muted small', text: session.hint }) : null)) : null));
}
