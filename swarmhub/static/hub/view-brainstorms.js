// Brainstorms: list of drafts and one draft's conversation, clarification questions,
// editable plan and the explicit "Add N tasks to To do" commit.

import { h, icon, pill, chip, markdown, emptyState, loadingState, errorState, renderIfChanged, ago, toast, spinner, elapsed, harnessLabel, autoGrow, fmtClock, toggleSwitch } from './ui.js';
import { get } from './api.js';
import { state, on, loadDraft, watchDraft, projectName, workerMachine, putDraft } from './store.js';
import { draftState, cardState } from './model.js';
import { brainstormMessage, brainstormUpdate, brainstormCommit, brainstormRetry } from './actions.js';
import { openComposerDialog } from './composer.js';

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
  const list = h('nav', { class: 'bs-list', 'aria-label': 'Brainstorms' });
  const detail = h('div', { class: 'bs-detail' });
  root.append(h('div', { class: 'page bs-page' + (currentId ? ' has-detail' : '') }, list, detail));
  let offDraft = null, unwatch = null, convoCleanups = [];

  function renderList() {
    const drafts = (listCache?.drafts || []).filter((draft) => !state.project || draft.project === state.project)
      .map((draft) => state.drafts.get(draft.id)?.data || draft)
      .sort((a, b) => String(b.updated_at).localeCompare(String(a.updated_at)));
    const sig = JSON.stringify([currentId, drafts.map((d) => [d.id, d.status, d.updated_at]), !!listCache, listCache?.error?.message]);
    renderIfChanged(list, sig, () => [
      h('div', { class: 'bs-list-head' }, h('h2', { text: 'Brainstorms' }), h('button', { class: 'btn primary sm', type: 'button', on: { click: () => openComposerDialog('brainstorm') } }, icon('plus'), h('span', { text: 'New' }))),
      !listCache ? loadingState('Loading brainstorms…') : listCache.error && !drafts.length ? errorState(listCache.error, () => loadList().then(renderList))
        : !drafts.length ? emptyState('No brainstorms yet', 'Shape an idea with the lead agent before any work starts.')
          : h('ul', { class: 'bs-items' }, drafts.map((draft) => {
            const status = draftState(draft);
            return h('li', null, h('a', { class: 'bs-item' + (draft.id === currentId ? ' active' : ''), href: '#/brainstorms/' + encodeURIComponent(draft.id), data: { navItem: '' } },
              h('span', { class: 'bs-item-title', text: draft.title }),
              h('span', { class: 'bs-item-meta' }, pill(status.tone, status.label), h('span', { class: 'muted small', text: projectName(draft.project) }), ago(draft.updated_at, 'ago small'))));
          }))]);
  }

  function select(id) {
    currentId = id;
    root.firstElementChild.classList.toggle('has-detail', !!id);
    offDraft?.(); unwatch?.(); for (const off of convoCleanups.splice(0)) off();
    if (!id) {
      setTitle('Brainstorms');
      detail.replaceChildren(emptyState('Pick a brainstorm', 'Or start a new one — the lead agent asks clarifying questions and proposes an editable plan.',
        h('button', { class: 'btn primary', type: 'button', text: 'New brainstorm', on: { click: () => openComposerDialog('brainstorm') } })));
      renderList();
      return;
    }
    const record = state.drafts.get(id);
    detail.replaceChildren(record?.data ? h('div') : loadingState('Loading brainstorm…'));
    offDraft = on('brainstorm:' + id, () => renderDetail());
    loadDraft(id).then((rec) => { if (rec.data) unwatch = watchDraft(id, rec.data.brain_run_id); });
    if (record?.data) renderDetail();
    renderList();
  }

  // ---------------------------------------------------------------- detail
  function renderDetail() {
    const record = state.drafts.get(currentId);
    if (!record) return;
    if (record.error && !record.data) { detail.replaceChildren(errorState(record.error, () => loadDraft(currentId))); return; }
    const draft = record.data;
    if (!draft) return;
    setTitle(draft.title, [{ label: 'Brainstorms', href: '#/brainstorms' }, { label: projectName(draft.project) }]);
    const sig = JSON.stringify([draft.revision, draft.status, draft.active_job, draft.retry, draft.updated_at, (draft.created_cards || []).map((id) => state.cards.get(id)?.status)]);
    if (detail.dataset.sig === sig) return;
    detail.dataset.sig = sig;
    for (const off of convoCleanups.splice(0)) off();
    const status = draftState(draft);
    const committed = draft.status === 'committed';
    const thinking = draft.status === 'thinking' || ['queued', 'running'].includes(draft.active_job?.status);

    // Header
    const actions = h('div', { class: 'task-actions' });
    if (draft.retry?.available) actions.append(h('button', { class: 'btn', type: 'button', on: { click: async (event) => {
      event.currentTarget.disabled = true;
      try { await brainstormRetry(draft); toast('Retrying the planning round.', 'success'); } catch (error) { conflict(error); }
    } } }, icon('refresh'), h('span', { text: 'Retry reply' })));
    const taskCount = draft.plan?.tasks?.length || 0;
    if (!committed) {
      const commit = h('button', { class: 'btn primary', type: 'button', disabled: !draft.can_commit, title: draft.can_commit ? null : draft.commit_blocked_reason || null },
        icon('plus'), h('span', { text: taskCount ? 'Add ' + taskCount + ' task' + (taskCount === 1 ? '' : 's') + ' to To do' : 'Add to To do' }));
      commit.addEventListener('click', async () => {
        commit.disabled = true;
        try {
          const result = await brainstormCommit(draft);
          toast('Added ' + (result.created_cards?.length || taskCount) + ' tasks to To do' + (draft.autopilot ? ' — Auto pickup is on.' : '. Move them to Plan when ready.'), 'success');
        } catch (error) { conflict(error); commit.disabled = false; }
      });
      actions.append(commit);
    }
    const head = h('header', { class: 'bs-head' },
      h('a', { class: 'link-btn bs-back', href: '#/brainstorms' }, icon('left'), h('span', { text: 'All brainstorms' })),
      h('div', { class: 'task-head-row' },
        h('div', { class: 'task-meta' }, pill(status.tone, status.label), chip(projectName(draft.project), 'project'), chip('Lead: ' + harnessLabel(draft.brain_harness), 'harness'),
          draft.target_branch ? chip(draft.target_branch, 'mono') : null),
        actions),
      !draft.can_commit && !committed && draft.commit_blocked_reason ? h('p', { class: 'muted small', text: draft.commit_blocked_reason }) : null);

    // Conversation
    const messages = h('div', { class: 'bs-messages' });
    const questionsById = new Map((draft.questions || []).map((q) => [q.id, q]));
    for (const message of draft.messages || []) {
      if (message.role === 'user') {
        const answers = Object.entries(message.answers || {});
        messages.append(h('div', { class: 'msg user' }, h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: 'You' }), h('time', { class: 'msg-time', text: fmtClock(message.created_at) })),
          message.text ? h('div', { class: 'msg-text', text: message.text }) : null,
          answers.length ? h('ul', { class: 'answer-list' }, answers.map(([qid, value]) => h('li', null, h('span', { class: 'muted', text: (questionsById.get(qid)?.prompt || qid) + ' ' }), h('strong', { text: answerLabel(questionsById.get(qid), value) })))) : null));
      } else {
        messages.append(h('div', { class: 'msg assistant' + (message.role === 'system' ? ' notice' : '') },
          h('div', { class: 'msg-meta' }, h('span', { class: 'msg-who', text: message.role === 'system' ? 'Kordlet' : harnessLabel(draft.brain_harness) }),
            message.worker_id ? h('span', { class: 'msg-source', text: workerMachine(message.worker_id) }) : null, h('time', { class: 'msg-time', text: fmtClock(message.created_at) })),
          markdown(message.text || '')));
      }
    }
    if (thinking) {
      const job = draft.active_job || {};
      messages.append(h('div', { class: 'msg assistant thinking' }, h('div', { class: 'thinking-line' }, spinner('Thinking'),
        h('span', { text: job.status === 'running' ? (job.provider_started_at ? 'Thinking' : 'Starting') + '… (' + harnessLabel(job.harness || draft.brain_harness) + (job.machine || job.worker_id ? ' on ' + (job.machine || workerMachine(job.worker_id)) : '') + ')' : 'Waiting for a worker…' }),
        job.started_at ? elapsed(job.started_at, null, 'elapsed mono small') : null,
        job.attempt > 1 ? h('span', { class: 'muted small', text: 'attempt ' + job.attempt + ' of ' + job.max_attempts }) : null)));
    }
    if (draft.failure) messages.append(h('div', { class: 'banner failed' }, icon('alert'), h('div', { class: 'banner-text', text: draft.failure.summary })));

    const sections = [head, h('section', { class: 'bs-section' }, messages)];
    if (!committed && draft.questions?.length) sections.push(questionsForm(draft, thinking));
    if (draft.plan) sections.push(planSection(draft, thinking || committed));
    if (!committed) sections.push(settingsSection(draft, thinking));
    if (committed) sections.push(createdSection(draft));
    sections.push(composer(draft, thinking));
    const scroll = detail.scrollTop;
    detail.replaceChildren(...sections.filter(Boolean));
    detail.scrollTop = scroll;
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
      return h('div', { class: 'question' }, h('p', { class: 'question-prompt' }, question.prompt, question.required ? h('span', { class: 'req', title: 'Required', text: ' *' }) : null), control);
    });
    const send = h('button', { class: 'btn primary', type: 'submit', disabled: busy, text: 'Send answers' });
    const form = h('form', { class: 'bs-section questions' }, h('h2', { text: 'Questions' }), fields, h('div', { class: 'form-actions' }, send));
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
      try { await brainstormMessage(draft, { text: '', answers }); answerDrafts.delete(draft.id); toast('Answers sent. The lead agent is updating the plan.', 'success'); }
      catch (error) { conflict(error); send.disabled = false; }
    });
    return form;
  }

  function planSection(draft, readOnly) {
    const editing = planDrafts.has(draft.id);
    const plan = editing ? planDrafts.get(draft.id) : draft.plan;
    const section = h('section', { class: 'bs-section plan' });
    const head = h('div', { class: 'section-head' }, h('h2', { text: 'Plan' }), h('span', { class: 'count', text: String(plan.tasks.length) }), h('span', { class: 'spacer' }));
    section.append(head);
    if (!editing) {
      if (!readOnly) head.append(h('button', { class: 'btn sm', type: 'button', on: { click: () => { planDrafts.set(draft.id, structuredClone(draft.plan)); detail.dataset.sig = ''; renderDetail(); } } }, icon('file'), h('span', { text: 'Edit plan' })));
      if (plan.summary) section.append(markdown(plan.summary));
      const titles = new Map(plan.tasks.map((task) => [task.id, task.title]));
      section.append(h('ol', { class: 'plan-tasks' }, plan.tasks.map((task) => h('li', { class: 'plan-task' },
        h('div', { class: 'plan-task-head' }, h('strong', { text: task.title })),
        task.depends_on?.length ? h('div', { class: 'plan-deps muted small' }, 'After: ', task.depends_on.map((id) => chip(titles.get(id) || id, 'muted'))) : null,
        h('details', { class: 'plan-prompt' }, h('summary', { text: 'Instructions' + (task.acceptance_criteria?.length ? ' & acceptance criteria' : '') }), markdown(task.prompt || ''),
          task.acceptance_criteria?.length ? h('ul', { class: 'criteria' }, task.acceptance_criteria.map((item) => h('li', { text: item }))) : null)))));
      return section;
    }
    // Editor: summary, tasks (title, instructions, criteria, dependencies); validated by the server.
    const summary = h('textarea', { class: 'input', rows: 3, value: plan.summary || '', 'aria-label': 'Plan summary', maxlength: 2000 });
    summary.addEventListener('input', () => { plan.summary = summary.value; });
    section.append(h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Summary' }), summary));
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
      autoGrowAll(tasksBox);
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
        await brainstormUpdate(draft, { plan: { summary: plan.summary || '', tasks: plan.tasks.map((task) => ({ id: task.id, title: task.title.trim(), prompt: task.prompt.trim(), depends_on: task.depends_on || [], acceptance_criteria: task.acceptance_criteria || [] })) } });
        planDrafts.delete(draft.id);
        toast('Plan saved.', 'success');
      } catch (error) { conflict(error); save.disabled = false; }
    });
    section.append(tasksBox, h('div', { class: 'form-actions' }, add, h('span', { class: 'spacer' }),
      h('button', { class: 'btn ghost sm', type: 'button', text: 'Discard edits', on: { click: () => { planDrafts.delete(draft.id); detail.dataset.sig = ''; renderDetail(); } } }), save));
    return section;
  }

  function settingsSection(draft, busy) {
    const save = (fields, label) => async () => {
      try { await brainstormUpdate(draft, fields); toast(label, 'success'); return true; } catch (error) { conflict(error); return false; }
    };
    return h('section', { class: 'bs-section settings-row' },
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'After adding' }), h('p', { class: 'muted small', text: draft.autopilot ? 'Auto: eligible cards start when a worker is free.' : 'Manual: cards wait in To do until you move them to Plan.' })),
        toggleSwitch('Auto pickup', !!draft.autopilot, (next) => save({ autopilot: next }, next ? 'Auto pickup on.' : 'Manual pickup.')(), { disabled: busy })),
      h('div', { class: 'setting' }, h('div', null, h('strong', { text: 'Auto-fix CI' }), h('p', { class: 'muted small', text: 'Let agents repair failing CI on the created tasks.' })),
        toggleSwitch('Auto-fix CI', draft.ci_autofix !== false, (next) => save({ ci_autofix: next }, 'Auto-fix CI ' + (next ? 'on.' : 'off.'))(), { disabled: busy })));
  }

  function createdSection(draft) {
    const cards = (draft.created_cards || []).map((id) => state.cards.get(id) || { id, title: id, status: 'idle' });
    return h('section', { class: 'bs-section' }, h('h2', { text: 'Created tasks' }),
      h('ul', { class: 'rows' }, cards.map((card) => { const status = cardState(card); return h('li', null, h('a', { class: 'row link-row', href: '#/task/' + encodeURIComponent(card.id) }, pill(status.tone, status.label), h('span', { class: 'row-main', text: card.title }))); })));
  }

  function composer(draft, busy) {
    const committed = draft.status === 'committed';
    const input = h('textarea', { class: 'chat-input', rows: 1, maxlength: 12000, value: messageDrafts.get(draft.id) || '', 'aria-label': 'Message',
      placeholder: committed ? 'Ask about the created tasks (read-only)…' : busy ? 'Wait for the current reply…' : 'Reply to the lead agent, or ask for changes to the plan…', disabled: busy });
    const send = h('button', { class: 'btn primary', type: 'submit', disabled: busy }, icon('send'), h('span', { class: 'sr-only', text: 'Send' }));
    const form = h('form', { class: 'chat-form bs-composer' }, h('div', { class: 'chat-row' }, input, send));
    autoGrow(input, 200);
    input.addEventListener('input', () => messageDrafts.set(draft.id, input.value));
    const submit = async () => {
      const text = input.value.trim();
      if (!text) return;
      send.disabled = true;
      try { await brainstormMessage(draft, { text }); messageDrafts.delete(draft.id); input.value = ''; }
      catch (error) { conflict(error); send.disabled = false; }
    };
    form.addEventListener('submit', (event) => { event.preventDefault(); submit(); });
    input.addEventListener('keydown', (event) => { if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); submit(); } });
    return form;
  }

  cleanups.push(on('board', () => { if (listCache) renderList(); }));
  loadList().then(renderList);
  renderList();
  select(currentId);

  return {
    update(next) { const id = next.parts[1] || null; if (id !== currentId) select(id); else renderList(); return true; },
    destroy() { for (const off of cleanups) off(); offDraft?.(); unwatch?.(); for (const off of convoCleanups) off(); },
  };
}

function autoGrowAll(root) { for (const area of root.querySelectorAll('textarea')) autoGrow(area, 400); }
