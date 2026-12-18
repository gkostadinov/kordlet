// Attention blocks: a problem is never shown without the actions that fix it.
//
// An action either calls the controller as described ({method, path, body}; an idempotency key is
// added when absent and kept until the call succeeds) or runs a local "client" action such as
// opening the edit dialog. Views can override client actions through ctx.client.

import { h, icon, toast, confirmDialog, openMenu, promptDialog } from './ui.js';
import { api, idemKey, settleKey } from './api.js';
import { state, loadBoard, loadRun, loadDraft, putCard, putDraft } from './store.js';
import { editTaskDialog, confirmDeleteCard, confirmDeleteDraft } from './dialogs.js';

const LEVEL_ICON = { error: 'x', warning: 'alert', info: 'spark' };

function itemHref(ctx, todo = '') {
  const params = new URLSearchParams();
  if (todo) params.set('do', todo);
  if (todo === 'open-agents' && ctx.jobId) params.set('job', ctx.jobId);
  const query = params.toString() ? '?' + params : '';
  if (ctx.card) return '#/task/' + encodeURIComponent(ctx.card.id) + query;
  if (ctx.draft) return '#/brainstorms/' + encodeURIComponent(ctx.draft.id) + query;
  return '#/home';
}

/** Built-in client actions; a view passes ctx.client[name] to handle one in place. */
async function runClient(name, ctx, action = {}) {
  const local = ctx.client?.[name];
  if (local) return local();
  switch (name) {
    case 'edit-task': return ctx.card ? editTaskDialog(ctx.card) : false;
    case 'delete-task': return ctx.card ? confirmDeleteCard(ctx.card) : false;
    case 'delete-brainstorm': return ctx.draft ? confirmDeleteDraft(ctx.draft) : false;
    case 'open-machines': location.hash = '#/machines'; return true;
    case 'open-dependency': {
      const id = (ctx.card?.depends_on_cards || []).find((dep) => state.cards.get(dep)?.lane !== 'done') || ctx.card?.depends_on_cards?.[0];
      if (id) location.hash = '#/task/' + encodeURIComponent(id); else toast('The prerequisite task is not on the board.', 'warn');
      return true;
    }
    case 'open': location.hash = itemHref(ctx); return true;
    // DEST-UPDATE-VIEW-01: the linked task (a destination update or a CI repair) that carries this card forward.
    case 'open-linked-task':
      if (action.card_id) location.hash = '#/task/' + encodeURIComponent(action.card_id); else toast('The linked task is not on the board.', 'warn');
      return true;
    default:
      // Page-specific actions (open-agents, open-evidence, scroll-questions, edit-plan, focus-composer) run on the item's page.
      location.hash = itemHref(ctx, name);
      return true;
  }
}

/** Run one action. Resolves true when it completed. */
export async function runAction(action, ctx = {}) {
  if (action.confirm && !(await confirmDialog({ title: action.label + '?', body: action.confirm, confirm: action.label, tone: action.danger ? 'danger' : 'primary' }))) return false;
  if (action.client) return runClient(action.client, ctx, action);
  if (!action.path) return false;
  const method = action.method || 'POST';
  // Server actions name full paths ("/api/v1/runs/…"); api() adds that prefix itself.
  const path = action.path.replace(/^\/api\/v1(?=\/)/, '');
  const body = method === 'GET' || method === 'DELETE' ? undefined : { ...(action.body || {}) };
  if (action.input && body) {
    const value = await promptDialog({ title: action.label, label: action.input.label || 'Details', multiline: !!action.input.multiline, confirm: action.label });
    if (value === null) return false;
    if (value) body[action.input.name] = value;
  }
  const signature = method + ' ' + path + ' ' + JSON.stringify(body || {});
  if (body && body.idempotency_key === undefined) body.idempotency_key = idemKey('attention', signature);
  try {
    const result = await api(path, { method, body });
    settleKey('attention', signature);
    const record = result?.card || result;
    if (record?.id && String(record.id).startsWith('card-')) putCard(record);
    const draft = result?.draft || (result?.type === 'brainstorm' ? result : null);
    if (draft?.id) putDraft(draft);
    // DEST-UPDATE-01: an answer that says what happens instead (an update waiting its turn) is shown as it is.
    const notice = typeof result?.notice === 'string' && result.notice ? result.notice : '';
    toast(notice || action.success || action.label + ' — done.', 'success');
    return true;
  } catch (error) {
    toast(error.message + (error.status === 409 ? '' : ' Retrying sends the same request.'), 'error');
    return false;
  } finally {
    loadBoard();
    if (ctx.card?.run_id) loadRun(ctx.card.run_id);
    if (ctx.draft?.id) loadDraft(ctx.draft.id);
    ctx.after?.();
  }
}

/** A button for one action (keeps itself disabled while the action runs). */
export function actionButton(action, ctx, { size = 'sm' } = {}) {
  const button = h('button', { class: 'btn ' + size + (action.primary ? ' primary' : '') + (action.danger ? ' danger' : ''), type: 'button', text: action.label });
  button.addEventListener('click', async (event) => {
    event.preventDefault(); event.stopPropagation();
    button.disabled = true;
    try { await runAction(action, ctx); } finally { if (button.isConnected) button.disabled = false; }
  });
  return button;
}

/** Menu items for an attention block's actions (for ⋯ menus and context menus). */
export function attentionMenuItems(attention, ctx) {
  ctx = { ...ctx, jobId: attention?.job_id || ctx.jobId };
  return (attention?.actions || []).map((action) => ({ label: action.label, tone: action.danger ? 'danger' : '', run: () => runAction(action, ctx) }));
}

/**
 * Render an attention block.
 * variant: 'banner' (task page, full) · 'bar' (sticky next-step bar) · 'badge' (board card)
 */
export function renderAttention(attention, ctx = {}, { variant = 'banner' } = {}) {
  if (!attention) return null;
  ctx = { ...ctx, jobId: attention.job_id || ctx.jobId };
  const level = attention.level || 'warning';
  if (variant === 'badge') {
    const primary = attention.actions.find((a) => a.primary) || attention.actions[0];
    return h('div', { class: 'attn-badge level-' + level },
      icon(LEVEL_ICON[level] || 'alert'), h('span', { class: 'attn-badge-text', text: attention.title, title: attention.explanation || attention.title }),
      primary ? actionButton(primary, ctx, { size: 'xs' }) : null);
  }
  const actions = attention.actions;
  const primary = actions.filter((a) => a.primary);
  const secondary = actions.filter((a) => !a.primary && !a.danger);
  const danger = actions.filter((a) => !a.primary && a.danger);
  // Primary actions are always buttons. On wide screens the banner also shows the others as buttons;
  // the bar (and the banner on phones) folds them into a "More" menu so the fix stays in view.
  const folded = variant === 'bar' ? [...secondary.slice(1), ...danger] : [...secondary, ...danger];
  const buttons = h('div', { class: 'attn-actions' }, primary.map((a) => actionButton(a, ctx)),
    (variant === 'bar' ? secondary.slice(0, 1) : secondary).map((a) => { const button = actionButton(a, ctx); if (variant !== 'bar') button.classList.add('attn-secondary'); return button; }),
    variant === 'bar' ? [] : danger.map((a) => { const button = actionButton(a, ctx); button.classList.add('attn-secondary'); return button; }));
  if (folded.length) {
    const more = h('button', { class: 'btn sm ghost attn-more' + (variant === 'bar' ? ' always' : ''), type: 'button', 'aria-haspopup': 'menu' }, h('span', { text: 'More' }), icon('down'));
    more.addEventListener('click', () => openMenu(more, folded.map((a) => ({ label: a.label, tone: a.danger ? 'danger' : '', run: () => runAction(a, ctx) }))));
    buttons.append(more);
  }
  // On phones the bar's explanation is clamped to two lines; tapping it shows the rest.
  const explanation = attention.explanation ? h('p', { class: 'attn-explanation', text: attention.explanation, title: attention.explanation }) : null;
  explanation?.addEventListener('click', () => explanation.classList.toggle('expanded'));
  // Where the stage's steps stand, so a paused task with steps still running reads as what it is.
  const counts = attention.progress;
  const progress = variant === 'banner' && counts?.total > 1 ? h('p', { class: 'attn-progress' },
    [['stopped', 'stopped', 'failed'], ['finished', 'done', 'done'], ['running', 'running', 'running'], ['waiting', 'not started', 'queued']]
      .filter(([key]) => counts[key]).map(([key, label, tone]) => h('span', { class: 'attn-count tone-' + tone, text: counts[key] + ' ' + label }))) : null;
  // When several steps stopped, the banner names each one with its own cause.
  const causes = variant === 'banner' && attention.causes?.length ? h('ul', { class: 'attn-causes' }, attention.causes.map((item) =>
    h('li', {}, h('strong', { text: item.step + (item.machine ? ' · ' + item.machine : '') }), h('span', { text: item.text })))) : null;
  return h('section', { class: 'attn ' + variant + ' level-' + level, role: level === 'error' ? 'alert' : 'status', 'aria-label': attention.title },
    h('span', { class: 'attn-icon' }, icon(LEVEL_ICON[level] || 'alert')),
    h('div', { class: 'attn-body' },
      h('strong', { class: 'attn-title', text: attention.title }),
      progress,
      explanation,
      causes,
      attention.detail && variant === 'banner' ? h('details', { class: 'attn-detail' }, h('summary', { text: 'Technical details' }), h('pre', { class: 'tx-pre', text: attention.detail })) : null),
    buttons);
}
