// Brainstorms: list of drafts and one draft as a chat (opens at the latest message) with its plan
// beside it. A sticky "next step" bar above the reply box always carries the action that moves
// the draft forward (answer, retry, add to To do), so a problem is never shown without its fix.

import { h, icon, pill, chip, markdown, emptyState, loadingState, errorState, renderIfChanged, ago, toast, spinner, elapsed,
  harnessLabel, autoGrow, fmtClock, toggleSwitch, withMenu, openMenu, fill, confirmDialog } from './ui.js';
import { get } from './api.js';
import { state, on, loadDraft, watchDraft, projectName, workerMachine, putDraft } from './store.js';
import { draftState, cardState, draftAttention, PUBLISH_MODES, ideaProgress, ideaState, ideaChecksText, ideaOpen, ideaStoppedCard, ideaStoppedActions, ideaStoppedHint } from './model.js';
import { brainstormMessage, brainstormUpdate, ideaUpdate } from './actions.js';
import { openComposerDialog } from './composer.js';
import { renderAttention } from './attention.js';
import { draftMenuItems } from './menus.js';

const answerDrafts = new Map();   // draftId → {questionId: value}   (memory only)
const planDrafts = new Map();     // draftId → editable plan copy
const messageDrafts = new Map();  // draftId → text

let listCache = null;
async function loadList() {
  try { listCache = { drafts: (await get('/brainstorms')).drafts || [], error: null }; }
  catch (error) { listCache = { drafts: listCache?.drafts || [], error }; }
  for (const draft of listCache.drafts) if (!state.drafts.get(draft.id)?.data) putDraft(draft);
  return listCache;
}

function answerLabel(question, value) {
  if (question?.type === 'text') return String(value || '');
  const ids = Array.isArray(value) ? value : [value];
  return ids.map((id) => question?.options?.find((option) => option.id === id)?.label || id).join(', ');
}

export function mount(root, route, { setTitle }) {
  const cleanups = [];
  let currentId = route.parts[1] || null;
  let pendingDo = route.params.get('do');
  const list = h('nav', { class: 'bs-list', 'aria-label': 'Brainstorms' });
  const detail = h('div', { class: 'bs-detail' });
  const page = h('div', { class: 'page bs-page' + (currentId ? ' has-detail' : '') }, list, detail);
  root.append(page);
  let offDraft = null, unwatch = null;
  let parts = null;   // per-draft DOM, built once per selection

  // ---------------------------------------------------------------- list
  function renderList() {
    const drafts = (listCache?.drafts || []).filter((draft) => !state.project || draft.project === state.project)
      .map((draft) => state.drafts.get(draft.id)?.data || draft)
      .filter((draft) => !draft.deleted_at)
      .sort((a, b) => String(b.updated_at).localeCompare(String(a.updated_at)));
    const sig = JSON.stringify([currentId, drafts.map((d) => [d.id, d.status, d.updated_at, d.title]), !!listCache, listCache?.error?.message]);
    renderIfChanged(list, sig, () => [
      h('div', { class: 'bs-list-head' }, h('h2', { text: 'Brainstorms' }), h('button', { class: 'btn primary sm', type: 'button', on: { click: () => openComposerDialog('brainstorm') } }, icon('plus'), h('span', { text: 'New' }))),
      !listCache ? loadingState('Loading brainstorms…') : listCache.error && !drafts.length ? errorState(listCache.error, () => loadList().then(renderList))
        : !drafts.length ? emptyState('No brainstorms yet', 'Shape an idea with the lead agent before any work starts.')
          : h('ul', { class: 'bs-items' }, drafts.map((draft) => {
            const status = draftState(draft);
            const item = h('li', { class: 'bs-item' + (draft.id === currentId ? ' active' : '') });
            fill(item, 
              h('a', { class: 'bs-item-title stretched', href: '#/brainstorms/' + encodeURIComponent(draft.id), data: { navItem: '' }, text: draft.title }),
              h('span', { class: 'bs-item-meta' }, pill(status.tone, status.label), h('span', { class: 'muted small', text: projectName(draft.project) }), ago(draft.updated_at, 'ago small')),
              withMenu(item, () => draftMenuItems(draft)));
            return item;
          }))]);
  }

  function select(id) {
    currentId = id;
    page.classList.toggle('has-detail', !!id);
    offDraft?.(); unwatch?.(); parts?.destroy(); parts = null;
    if (!id) {
      setTitle('Brainstorms');
      detail.replaceChildren(emptyState('Pick a brainstorm', 'Or start a new one — the lead agent asks clarifying questions and proposes an editable plan.',
        h('button', { class: 'btn primary', type: 'button', text: 'New brainstorm', on: { click: () => openComposerDialog('brainstorm') } })));
      renderList();
      return;
    }
    const record = state.drafts.get(id);
    detail.replaceChildren(loadingState('Loading brainstorm…'));
    offDraft = on('brainstorm:' + id, () => renderDetail());
    loadDraft(id).then((rec) => { if (rec.data) unwatch = watchDraft(id, rec.data.brain_run_id); });
    if (record?.data) renderDetail();
    renderList();
  }

  // ---------------------------------------------------------------- detail
  /** The detail skeleton is built once per draft so the reply box, scroll position and edits survive refreshes. */
  function buildParts(draft) {
    const head = h('header', { class: 'bs-head' });
    const scroll = h('div', { class: 'bs-scroll', tabIndex: 0, role: 'log', 'aria-label': 'Brainstorm conversation', 'aria-live': 'polite' });
    const messages = h('div', { class: 'bs-messages' });
    const questions = h('div', { class: 'bs-questions' });
    const created = h('div');
    scroll.append(h('div', { class: 'bs-scroll-inner' }, messages, questions, created));
    const jump = h('button', { class: 'jump-pill', type: 'button', hidden: true }, icon('arrowDown'), h('span', { text: 'Back to latest' }));
    const next = h('div', { class: 'bs-next' });
    const input = h('textarea', { class: 'chat-input', rows: 1, maxlength: 12000, value: messageDrafts.get(draft.id) || '', 'aria-label': 'Reply to the lead agent' });
    const send = h('button', { class: 'btn primary', type: 'submit' }, icon('send'), h('span', { class: 'sr-only', text: 'Send' }));
    const composer = h('form', { class: 'chat-form bs-composer' }, h('div', { class: 'chat-row' }, input, send));
    const chat = h('section', { class: 'bs-chat', 'aria-label': 'Conversation' }, h('div', { class: 'feed-wrap' }, scroll, jump), next, composer);
    const plan = h('aside', { class: 'bs-plan', 'aria-label': 'Plan' });
    const tabs = h('div', { class: 'tabs bs-tabs', role: 'tablist' });
    const body = h('div', { class: 'bs-body', data: { tab: 'chat' } }, chat, plan);
    for (const [id, label] of [['chat', 'Conversation'], ['plan', 'Plan']]) {
      const tab = h('button', { class: 'tab-btn' + (id === 'chat' ? ' active' : ''), type: 'button', role: 'tab', data: { tab: id }, text: label });
      tab.addEventListener('click', () => showTab(id));
      tabs.append(tab);
    }
    function showTab(id) {
      body.dataset.tab = id;
      for (const tab of tabs.children) tab.classList.toggle('active', tab.dataset.tab === id);
      if (id === 'chat' && following) requestAnimationFrame(() => { scroll.scrollTop = scroll.scrollHeight; });
    }
    let following = true;
    scroll.addEventListener('scroll', () => {
      following = scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 80;
      jump.hidden = following;
    }, { passive: true });
    jump.addEventListener('click', () => { following = true; scroll.scrollTop = scroll.scrollHeight; jump.hidden = true; });
    autoGrow(input, 200);
    input.addEventListener('input', () => messageDrafts.set(draft.id, input.value));
    const submit = async () => {
      const current = state.drafts.get(draft.id)?.data || draft;
      const text = input.value.trim();
      if (!text || send.disabled) return;
      send.disabled = true;
      try { await brainstormMessage(current, { text }); messageDrafts.delete(draft.id); input.value = ''; input.dispatchEvent(new Event('input')); following = true; }
      catch (error) { conflict(error); }
      finally { send.disabled = false; }
    };
    composer.addEventListener('submit', (event) => { event.preventDefault(); submit(); });
    input.addEventListener('keydown', (event) => { if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); submit(); } });
    detail.replaceChildren(head, tabs, body);
    return {
      draftId: draft.id, head, scroll, messages, questions, created, next, input, send, plan, showTab,
      get following() { return following; }, set following(value) { following = value; },
      destroy() {},
    };
  }

  /** Local versions of the attention actions that this page can do in place. */
  function clientActions() {
    return {
      'scroll-questions': () => {
        parts.showTab('chat');
        const folded = parts.questions.querySelector('details.answered-questions');
        if (folded) folded.open = true;
        const target = parts.questions.querySelector('.questions') || parts.questions;
        target.scrollIntoView({ block: 'start', behavior: 'smooth' });
        setTimeout(() => target.querySelector('input:not(:disabled), textarea:not(:disabled)')?.focus({ preventScroll: true }), 300);
      },
      'edit-plan': () => {
        const draft = state.drafts.get(currentId)?.data;
        if (!draft?.plan) { parts.showTab('chat'); parts.input.focus(); toast('There is no plan yet — ask the lead agent for one.', 'warn'); return; }
        if (!planDrafts.has(draft.id)) planDrafts.set(draft.id, structuredClone(draft.plan));
        parts.showTab('plan');
        parts.plan.dataset.sig = '';
        renderPlan(draft);
        parts.plan.querySelector('textarea, input')?.focus();
      },
      'focus-composer': () => { parts.showTab('chat'); parts.input.focus(); },
    };
  }

  function renderDetail() {
    const record = state.drafts.get(currentId);
    if (!record) return;
    if (record.error && !record.data) { parts = null; detail.replaceChildren(errorState(record.error, () => loadDraft(currentId))); return; }
    const draft = record.data;
    if (!draft) return;
    if (!parts || parts.draftId !== draft.id) parts = buildParts(draft);
    setTitle(draft.title, [{ label: 'Brainstorms', href: '#/brainstorms' }, { label: projectName(draft.project) }]);
    const committed = draft.status === 'committed';
    const thinking = draft.status === 'thinking' || ['queued', 'running'].includes(draft.active_job?.status);
    const attention = draftAttention(draft);
    const ctx = { draft, client: clientActions() };

    // Header: status + a labelled Actions menu (Rename, the attention actions, Delete).
    const status = draftState(draft);
    renderIfChanged(parts.head, JSON.stringify([draft.title, draft.status, draft.revision, draft.brain_harness, draft.target_branch]), () => {
      const actions = h('button', { class: 'btn actions-btn', type: 'button', 'aria-haspopup': 'menu' }, h('span', { text: 'Actions' }), icon('down'));
      actions.addEventListener('click', () => openMenu(actions, draftMenuItems(state.drafts.get(currentId)?.data || draft, { onOpenPage: true, client: clientActions() })));
      return [h('a', { class: 'link-btn bs-back', href: '#/brainstorms' }, icon('left'), h('span', { text: 'All brainstorms' })),
        h('div', { class: 'task-head-row' },
          h('div', { class: 'task-meta' }, pill(status.tone, status.label), chip(projectName(draft.project), 'project'), chip('Lead: ' + harnessLabel(draft.brain_harness), 'harness'),
            draft.target_branch ? chip(draft.target_branch, 'mono') : null),
          h('div', { class: 'task-actions' }, actions))];
    });

    // Conversation (messages + open questions), anchored to the latest content.
    const top = parts.scroll.scrollTop;
    const following = parts.following;
    const msgSig = JSON.stringify([draft.messages?.length, draft.messages?.at(-1)?.id, thinking, draft.active_job, draft.failure?.job_id]);
    renderIfChanged(parts.messages, msgSig, () => conversation(draft, thinking));
    const qSig = JSON.stringify([draft.revision, draft.questions, committed, thinking]);
    // Open questions sit at the end of the chat; once all are answered they fold away (still editable),
    // and while the lead agent is replying they are hidden so its reply stays the latest thing.
    renderIfChanged(parts.questions, qSig, () => {
      if (committed || thinking || !draft.questions?.length) return null;
      const open = draft.questions.some((q) => q.required && (draft.answers || {})[q.id] === undefined);
      if (open) return questionsForm(draft, false);
      return h('details', { class: 'answered-questions' }, h('summary', { text: 'Your answers to ' + draft.questions.length + ' clarification question' + (draft.questions.length === 1 ? '' : 's') + ' · change' }), questionsForm(draft, false));
    });
    renderIfChanged(parts.created, JSON.stringify([committed, (draft.created_cards || []).map((id) => state.cards.get(id)?.status)]), () => committed ? createdSection(draft) : null);
    if (following) requestAnimationFrame(() => { parts.scroll.scrollTop = parts.scroll.scrollHeight; });
    else parts.scroll.scrollTop = top;

    // Next step: the attention block (with its actions) sits right above the reply box.
    renderIfChanged(parts.next, JSON.stringify([attention, draft.revision]), () => attention ? renderAttention(attention, ctx, { variant: 'bar' }) : null);
    parts.next.hidden = !attention;
    parts.input.disabled = thinking;
    parts.input.placeholder = committed ? 'Ask about the created tasks (read-only)…' : thinking ? 'The lead agent is replying…' : 'Reply to the lead agent, or ask for changes to the plan…';

    renderPlan(draft);
    if (pendingDo) { const todo = pendingDo; pendingDo = null; requestAnimationFrame(() => clientActions()[todo]?.()); history.replaceState(null, '', '#/brainstorms/' + encodeURIComponent(draft.id)); }
  }

  function conversation(draft, thinking) {
    const nodes = [];
    const questionsById = new Map((draft.questions || []).map((q) => [q.id, q]));
    for (const message of draft.messages || []) {
      if (message.role === 'user') {
        const answers = Object.entries(message.answers || {});
        nodes.push(h('div', { class: 'msg user' }, h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'You' }), h('time', { class: 'msg-time', text: fmtClock(message.created_at) })),
          message.text ? h('div', { class: 'msg-text', text: message.text }) : null,
          answers.length ? h('ul', { class: 'answer-list' }, answers.map(([qid, value]) => h('li', null, h('span', { class: 'muted', text: (questionsById.get(qid)?.prompt || qid) + ' ' }), h('strong', { text: answerLabel(questionsById.get(qid), value) })))) : null));
      } else {
        nodes.push(h('div', { class: 'msg assistant' + (message.role === 'system' ? ' notice' : '') },
          h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: message.role === 'system' ? 'Kordlet' : harnessLabel(draft.brain_harness) }),
            message.worker_id ? h('span', { class: 'msg-source', text: workerMachine(message.worker_id) }) : null, h('time', { class: 'msg-time', text: fmtClock(message.created_at) })),
          markdown(message.text || '')));
      }
    }
    if (thinking) {
      const job = draft.active_job || {};
      nodes.push(h('div', { class: 'msg assistant thinking' }, h('div', { class: 'thinking-line' }, spinner('Thinking'),
        h('span', { text: job.status === 'running' ? (job.provider_started_at ? 'Thinking' : 'Starting') + '… (' + harnessLabel(job.harness || draft.brain_harness) + (job.machine || job.worker_id ? ' on ' + (job.machine || workerMachine(job.worker_id)) : '') + ')' : 'Waiting for a worker…' }),
        job.started_at ? elapsed(job.started_at, null, 'elapsed mono small') : null,
        job.attempt > 1 ? h('span', { class: 'muted small', text: 'attempt ' + job.attempt + ' of ' + job.max_attempts }) : null)));
    }
    if (!nodes.length) nodes.push(emptyState('No messages yet'));
    return nodes;
  }

  function conflict(error) {
    if (error.status === 409) { toast(error.message + ' — reloaded the latest version; your edits are kept.', 'warn'); loadDraft(currentId); }
    else toast(error.message + ' Retrying sends the same request.', 'error');
  }

  function questionsForm(draft, busy) {
    const values = answerDrafts.get(draft.id) || { ...(draft.answers || {}) };
    answerDrafts.set(draft.id, values);
    const fields = (draft.questions || []).map((question) => {
      const name = 'q-' + question.id;
      let control;
      if (question.type === 'text') {
        control = h('textarea', { class: 'input', rows: 2, value: values[question.id] || '', 'aria-label': question.prompt, disabled: busy });
        control.addEventListener('input', () => { values[question.id] = control.value; });
        autoGrow(control, 220);
      } else {
        const multi = question.type === 'multi_choice';
        control = h('div', { class: 'choices', role: multi ? 'group' : 'radiogroup', 'aria-label': question.prompt }, question.options.map((option) => {
          const chosen = multi ? (values[question.id] || []).includes(option.id) : values[question.id] === option.id;
          const input = h('input', { type: multi ? 'checkbox' : 'radio', name, value: option.id, checked: chosen, disabled: busy });
          input.addEventListener('change', () => {
            if (multi) values[question.id] = [...control.querySelectorAll('input:checked')].map((item) => item.value);
            else values[question.id] = option.id;
          });
          return h('label', { class: 'choice' }, input, h('span', { class: 'choice-text' }, h('strong', { text: option.label }), option.description ? h('span', { class: 'muted small', text: option.description }) : null));
        }));
      }
      const answered = (draft.answers || {})[question.id] !== undefined;
      return h('div', { class: 'question' + (answered ? ' answered' : '') }, h('p', { class: 'question-prompt' }, question.prompt, question.required ? h('span', { class: 'req', title: 'Required', text: ' *' }) : null,
        answered ? h('span', { class: 'chip xs success', text: 'Answered' }) : null), control);
    });
    const send = h('button', { class: 'btn primary', type: 'submit', disabled: busy, text: 'Send answers' });
    const form = h('form', { class: 'questions', id: 'bs-questions' }, h('h2', { text: 'Questions from the lead agent' }), fields, h('div', { class: 'form-actions' }, send));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const answers = {};
      for (const question of draft.questions) {
        const value = values[question.id];
        if (value === undefined || value === '' || (Array.isArray(value) && !value.length)) continue;
        if (JSON.stringify(value) !== JSON.stringify(draft.answers?.[question.id])) answers[question.id] = value;
      }
      if (!Object.keys(answers).length) { toast('Change at least one answer first.', 'warn'); return; }
      send.disabled = true;
      try { await brainstormMessage(state.drafts.get(draft.id)?.data || draft, { text: '', answers }); answerDrafts.delete(draft.id); parts.following = true; toast('Answers sent. The lead agent is updating the plan.', 'success'); }
      catch (error) { conflict(error); send.disabled = false; }
    });
    return form;
  }

  // ---------------------------------------------------------------- plan column
  function renderPlan(draft) {
    const editing = planDrafts.has(draft.id);
    if (editing && parts.plan.dataset.sig === 'editing:' + draft.id) return;   // keep the editor (and focus) while typing
    const committed = draft.status === 'committed';
    const thinking = draft.status === 'thinking' || ['queued', 'running'].includes(draft.active_job?.status);
    const ideaCards = (draft.idea?.card_ids || []).concat(draft.idea?.finish_card_id || []).map((id) => {
      const card = state.cards.get(id);
      return [id, card?.lane, card?.status, card?.deleted_at, card?.title];
    });
    const sig = editing ? 'editing:' + draft.id : JSON.stringify([draft.plan, draft.revision, draft.autopilot, draft.ci_autofix, draft.publish_mode,
      draft.target_branch, draft.pr_auto_merge, draft.subagents, draft.idea, ideaCards, committed, thinking]);
    renderIfChanged(parts.plan, sig, () => [
      committed && draft.idea ? ideaSection(draft) : null,
      draft.plan ? planSection(draft, thinking || committed) : h('section', { class: 'bs-section' }, h('h2', { text: 'Plan' }),
        h('p', { class: 'muted', text: thinking ? 'The lead agent is drafting a plan.' : 'No plan yet. Answer the questions or ask the lead agent for one.' })),
      committed ? null : settingsSection(draft, thinking)]);
  }

  function planSection(draft, readOnly) {
    const editing = planDrafts.has(draft.id);
    const plan = editing ? planDrafts.get(draft.id) : draft.plan;
    const section = h('section', { class: 'bs-section plan' });
    const head = h('div', { class: 'section-head' }, h('h2', { text: 'Plan' }), h('span', { class: 'count', text: String(plan.tasks.length) }), h('span', { class: 'spacer' }));
    section.append(head);
    if (!editing) {
      if (!readOnly) head.append(h('button', { class: 'btn sm', type: 'button', on: { click: () => clientActions()['edit-plan']() } }, icon('file'), h('span', { text: 'Edit plan' })));
      if (plan.summary) section.append(markdown(plan.summary));
      // The shared formats, interfaces and file owners every card of the plan keeps (docs/v2/ideas.md, Contracts).
      if (typeof plan.contracts === 'string' && plan.contracts.trim()) {
        section.append(h('details', { class: 'plan-contracts', open: true }, h('summary', { text: 'Contracts' }), markdown(plan.contracts)));
      }
      const titles = new Map(plan.tasks.map((task) => [task.id, task.title]));
      section.append(h('ol', { class: 'plan-tasks' }, plan.tasks.map((task) => h('li', { class: 'plan-task' },
        h('div', { class: 'plan-task-head' }, h('strong', { text: task.title })),
        task.depends_on?.length ? h('div', { class: 'plan-deps muted small' }, 'After: ', task.depends_on.map((id) => chip(titles.get(id) || id, 'muted'))) : null,
        h('details', { class: 'plan-prompt' }, h('summary', { text: 'Instructions' + (task.acceptance_criteria?.length ? ' & acceptance criteria' : '') }), markdown(task.prompt || ''),
          task.acceptance_criteria?.length ? h('ul', { class: 'criteria' }, task.acceptance_criteria.map((item) => h('li', { text: item }))) : null)))));
      return section;
    }
    const summary = h('textarea', { class: 'input', rows: 3, value: plan.summary || '', 'aria-label': 'Plan summary', maxlength: 2000 });
    summary.addEventListener('input', () => { plan.summary = summary.value; });
    section.append(h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Summary' }), summary));
    // A plan that carries contracts keeps them; a controller without them never gets the field.
    const hasContracts = typeof plan.contracts === 'string';
    if (hasContracts) {
      const contracts = h('textarea', { class: 'input mono', rows: 4, value: plan.contracts, 'aria-label': 'Contracts', maxlength: 8000 });
      contracts.addEventListener('input', () => { plan.contracts = contracts.value; });
      autoGrow(contracts, 400);
      section.append(h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Contracts' }), contracts,
        h('p', { class: 'muted small', text: 'Shared formats, interfaces and file owners every task keeps. At most 8000 characters.' })));
    }
    const tasksBox = h('ol', { class: 'plan-edit' });
    const renderTasks = () => {
      tasksBox.replaceChildren(...plan.tasks.map((task, index) => {
        const title = h('input', { class: 'input', value: task.title, maxlength: 240, 'aria-label': 'Task title' });
        const prompt = h('textarea', { class: 'input', rows: 4, value: task.prompt || '', maxlength: 12000, 'aria-label': 'Instructions' });
        const criteria = h('textarea', { class: 'input', rows: 2, value: (task.acceptance_criteria || []).join('\n'), 'aria-label': 'Acceptance criteria, one per line' });
        title.addEventListener('input', () => { task.title = title.value; });
        prompt.addEventListener('input', () => { task.prompt = prompt.value; });
        criteria.addEventListener('input', () => { task.acceptance_criteria = criteria.value.split('\n').map((line) => line.trim()).filter(Boolean).slice(0, 8); });
        const deps = h('div', { class: 'choices inline' }, plan.tasks.filter((other) => other.id !== task.id).map((other) => {
          const box = h('input', { type: 'checkbox', checked: (task.depends_on || []).includes(other.id) });
          box.addEventListener('change', () => { task.depends_on = box.checked ? [...new Set([...(task.depends_on || []), other.id])] : (task.depends_on || []).filter((id) => id !== other.id); });
          return h('label', { class: 'choice compact' }, box, h('span', { text: other.title || other.id }));
        }));
        return h('li', { class: 'plan-edit-task' },
          h('div', { class: 'plan-edit-head' }, h('span', { class: 'muted small', text: 'Task ' + (index + 1) }), h('span', { class: 'spacer' }),
            h('button', { class: 'btn ghost sm danger', type: 'button', disabled: plan.tasks.length <= 1, text: 'Remove', on: { click: () => {
              plan.tasks.splice(index, 1);
              for (const other of plan.tasks) other.depends_on = (other.depends_on || []).filter((id) => id !== task.id);
              renderTasks();
            } } })),
          title, h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Instructions' }), prompt),
          h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Acceptance criteria (one per line)' }), criteria),
          plan.tasks.length > 1 ? h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Depends on' }), deps) : null);
      }));
      for (const area of tasksBox.querySelectorAll('textarea')) autoGrow(area, 400);
    };
    renderTasks();
    const add = h('button', { class: 'btn sm', type: 'button', disabled: plan.tasks.length >= 12, on: { click: () => {
      let n = plan.tasks.length + 1; while (plan.tasks.some((task) => task.id === 't' + n)) n += 1;
      plan.tasks.push({ id: 't' + n, title: '', prompt: '', depends_on: [], acceptance_criteria: [] }); renderTasks();
    } } }, icon('plus'), h('span', { text: 'Add task' }));
    const save = h('button', { class: 'btn primary sm', type: 'button', text: 'Save plan' });
    save.addEventListener('click', async () => {
      if (plan.tasks.some((task) => !task.title.trim() || !task.prompt.trim())) { toast('Every task needs a title and instructions.', 'warn'); return; }
      save.disabled = true;
      try {
        const saved = { summary: plan.summary || '', tasks: plan.tasks.map((task) => ({ id: task.id, title: task.title.trim(), prompt: task.prompt.trim(), depends_on: task.depends_on || [], acceptance_criteria: task.acceptance_criteria || [] })) };
        if (hasContracts) saved.contracts = plan.contracts.trim();
        await brainstormUpdate(state.drafts.get(draft.id)?.data || draft, { plan: saved });
        planDrafts.delete(draft.id);
        parts.plan.dataset.sig = '';
        toast('Plan saved.', 'success');
        renderDetail();
      } catch (error) { conflict(error); save.disabled = false; }
    });
    const discard = h('button', { class: 'btn ghost sm', type: 'button', text: 'Discard edits', on: { click: () => { planDrafts.delete(draft.id); parts.plan.dataset.sig = ''; renderDetail(); } } });
    section.append(tasksBox, h('div', { class: 'form-actions sticky-actions' }, add, h('span', { class: 'spacer' }), discard, save));
    return section;
  }

  function settingsSection(draft, busy) {
    const save = (fields, label) => async () => {
      try { await brainstormUpdate(state.drafts.get(draft.id)?.data || draft, fields); toast(label, 'success'); return true; } catch (error) { conflict(error); return false; }
    };
    // docs/v2/ideas.md: the publish mode, auto-merge and subagents show only when the controller sends them.
    const ideas = 'publish_mode' in draft;
    const mode = ideas ? h('select', { class: 'select sm', 'aria-label': 'Publish mode', disabled: busy }, PUBLISH_MODES.map((item) => h('option', { value: item.id, text: item.label }))) : null;
    if (mode) {
      mode.value = draft.publish_mode || 'per_card';
      mode.addEventListener('change', async () => { mode.disabled = true; if (!await save({ publish_mode: mode.value }, 'Publish mode saved.')()) mode.value = draft.publish_mode || 'per_card'; mode.disabled = busy; });
    }
    const target = h('input', { class: 'input sm mono', type: 'text', value: draft.target_branch || '', placeholder: 'Project default', list: 'bs-branches-' + draft.id, autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Target branch', disabled: busy });
    const branches = h('datalist', { id: 'bs-branches-' + draft.id });
    get('/projects/' + encodeURIComponent(draft.project) + '/branches').then((value) => {
      if (value?.available) branches.replaceChildren(...value.branches.map((item) => h('option', { value: item.name })));
    }).catch(() => {});
    target.addEventListener('change', async () => {
      const next = target.value.trim() || null;
      if (next === (draft.target_branch || null)) return;
      target.disabled = true;
      if (!await save({ target_branch: next }, next ? 'Target branch: ' + next + '.' : 'Target branch: project default.')()) target.value = draft.target_branch || '';
      target.disabled = busy;
    });
    const modeNote = PUBLISH_MODES.find((item) => item.id === (draft.publish_mode || 'per_card'))?.note || '';
    return h('section', { class: 'bs-section settings-row' },
      mode ? h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Publish' }), h('p', { class: 'muted small', text: modeNote })), mode) : null,
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Target branch' }), h('p', { class: 'muted small', text: draft.publish_mode === 'idea_branch' ? 'Where the plan’s one pull request goes.' : 'Where the created tasks merge.' })), target, branches),
      ideas && draft.publish_mode === 'idea_branch' ? h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Auto-merge' }), h('p', { class: 'muted small', text: 'Kordlet merges the pull request once its required checks pass.' })),
        toggleSwitch('Auto-merge', draft.pr_auto_merge === true, (next) => save({ pr_auto_merge: next }, 'Auto-merge ' + (next ? 'on.' : 'off.'))(), { disabled: busy })) : null,
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'After adding' }), h('p', { class: 'muted small', text: draft.autopilot ? 'Auto: eligible cards start when a worker is free.' : 'Manual: cards wait in To do until you move them to Plan.' })),
        toggleSwitch('Auto pickup', !!draft.autopilot, (next) => save({ autopilot: next }, next ? 'Auto pickup on.' : 'Manual pickup.')(), { disabled: busy })),
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Auto-fix CI' }), h('p', { class: 'muted small', text: 'Let agents repair failing CI on the created tasks.' })),
        toggleSwitch('Auto-fix CI', draft.ci_autofix !== false, (next) => save({ ci_autofix: next }, 'Auto-fix CI ' + (next ? 'on.' : 'off.'))(), { disabled: busy })),
      'subagents' in draft ? h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Subagents' }), h('p', { class: 'muted small', text: 'Let each step use its agent’s own subagents.' })),
        toggleSwitch('Subagents', draft.subagents !== false, (next) => save({ subagents: next }, 'Subagents ' + (next ? 'on.' : 'off.'))(), { disabled: busy })) : null);
  }

  // ---------------------------------------------------------------- idea (after Add to To do in idea mode)
  function ideaSection(draft) {
    const idea = draft.idea;
    const status = ideaState(idea.status);
    const progress = ideaProgress(idea, state.cards);
    const open = ideaOpen(idea);
    const act = (fields, done) => async () => {
      try { await ideaUpdate(state.drafts.get(draft.id)?.data || draft, fields); toast(done, 'success'); return true; }
      catch (error) { toast(error.message + ' Trying again sends the same request.', 'error'); return false; }
    };
    const finish = idea.finish_card_id ? state.cards.get(idea.finish_card_id) || { id: idea.finish_card_id, title: 'Finish' } : null;
    const checks = ideaChecksText(idea.pr);
    const rows = [
      ['Branch', h('span', { class: 'mono', text: idea.branch || '' })],
      ['Into', h('span', { class: 'mono', text: idea.target_branch || 'Project default' })],
      ['Cards', h('span', { text: progress.landed + ' of ' + progress.total + ' landed' + (progress.dropped ? ' · ' + progress.dropped + ' dropped' : '') })],
      finish ? ['Finish', h('a', { href: '#/task/' + encodeURIComponent(finish.id), text: finish.title || 'Finish card' })] : null,
      idea.pr?.url ? ['Pull request', h('span', null, h('a', { href: idea.pr.url, target: '_blank', rel: 'noopener noreferrer', text: '#' + (idea.pr.number ?? '') }),
        checks ? h('span', { class: 'muted', text: ' · ' + checks }) : null)] : null,
    ].filter(Boolean);
    // Retry, Finish without it and Re-plan answer the idea's `stopped` card, only while it waits for the owner; a
    // stopped finish card is retried, re-planned or the idea abandoned, never finished without.
    const stopped = ideaStoppedCard(idea, state.cards);
    const actions = [];
    // An idea of one task made on its own has no plan to re-plan, and without its task it closes.
    const oneCard = draft.origin?.source === 'card';
    for (const choice of ideaStoppedActions(stopped, oneCard)) {
      if (choice === 'retry') actions.push(h('button', { class: 'btn sm primary', type: 'button', text: 'Retry ' + stopped.title, on: { click: act({ action: 'retry', card_id: stopped.id }, 'Retrying the card; its finished work is kept.') } }));
      if (choice === 'finish_without') {
        actions.push(oneCard
          ? h('button', { class: 'btn sm', type: 'button', text: 'Close the idea', on: { click: act({ action: 'finish_without', card_id: stopped.id }, 'The idea is closed.') } })
          : h('button', { class: 'btn sm', type: 'button', text: 'Finish without ' + stopped.title, on: { click: act({ action: 'finish_without', card_id: stopped.id }, 'The card is dropped from the idea.') } }));
      }
      if (choice === 'replan') actions.push(h('button', { class: 'btn sm', type: 'button', text: 'Re-plan', on: { click: act({ action: 'replan' }, 'The brainstorm reopens to plan the rest.') } }));
    }
    if (open) {
      actions.push(h('button', { class: 'btn ghost sm danger', type: 'button', text: 'Abandon', on: { click: async () => {
        const ok = await confirmDialog({ title: 'Abandon this idea?', body: 'No more cards publish into ' + (idea.branch || 'its branch') + ' and no pull request is opened. The branch stays as it is.', confirm: 'Abandon', tone: 'danger' });
        if (ok) await act({ action: 'abandon' }, 'Idea abandoned.')();
      } } }));
    }
    return h('section', { class: 'bs-section idea-section' },
      h('div', { class: 'section-head' }, h('h2', { text: 'Idea' }), h('span', { class: 'spacer' }), pill(status.tone, status.label)),
      h('dl', { class: 'idea-rows' }, rows.flatMap(([label, value]) => [h('dt', { text: label }), h('dd', null, value)])),
      // The settings stay visible after the idea merged or closed, but no longer change.
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Auto-merge' }), h('p', { class: 'muted small', text: 'Kordlet merges the pull request once its required checks pass.' })),
        toggleSwitch('Auto-merge', idea.pr_auto_merge === true, (next) => act({ pr_auto_merge: next }, 'Auto-merge ' + (next ? 'on.' : 'off.'))(), { disabled: !open })),
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Auto-fix failing checks' }), h('p', { class: 'muted small', text: 'Repair failing checks of the pull request, at most twice in 72 hours.' })),
        toggleSwitch('Auto-fix', idea.ci_autofix !== false, (next) => act({ ci_autofix: next }, 'Auto-fix ' + (next ? 'on.' : 'off.'))(), { disabled: !open })),
      stopped ? h('p', { class: 'muted small', text: ideaStoppedHint(stopped, oneCard) }) : null,
      idea.replanning ? h('p', { class: 'muted small', text: 'Re-planning: the brainstorm plans the rest; adding its plan to To do adds the cards to this idea.' }) : null,
      actions.length ? h('div', { class: 'idea-actions' }, actions) : null);
  }

  function createdSection(draft) {
    const cards = (draft.created_cards || []).map((id) => state.cards.get(id) || { id, title: id, status: 'idle' });
    return h('section', { class: 'bs-section' }, h('h2', { text: 'Created tasks' }),
      h('ul', { class: 'rows' }, cards.map((card) => { const status = cardState(card); return h('li', null, h('a', { class: 'row link-row', href: '#/task/' + encodeURIComponent(card.id) }, pill(status.tone, status.label), h('span', { class: 'row-main', text: card.title }))); })));
  }

  // An idea's progress follows its cards on the board.
  const ideaDraft = () => { const draft = state.drafts.get(currentId)?.data; return parts && parts.draftId === draft?.id && draft?.idea ? draft : null; };
  cleanups.push(on('board', () => { if (listCache) renderList(); const draft = ideaDraft(); if (draft) renderPlan(draft); }), on('drafts', () => loadList().then(renderList)),
    on('projects', () => { list.dataset.sig = ''; renderList(); if (parts) { parts.head.dataset.sig = ''; renderDetail(); } }));
  loadList().then(renderList);
  renderList();
  select(currentId);

  return {
    update(next) {
      const id = next.parts[1] || null;
      if (next.params.get('do')) pendingDo = next.params.get('do');
      if (id !== currentId) select(id);
      else { renderList(); if (pendingDo) renderDetail(); }
      return true;
    },
    destroy() { for (const off of cleanups) off(); offDraft?.(); unwatch?.(); },
  };
}
