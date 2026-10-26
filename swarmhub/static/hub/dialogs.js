// Edit and delete dialogs for tasks, brainstorms and projects. Each confirm says what happens.

import { h, icon, toast, confirmDialog, autoGrow, harnessLabel } from './ui.js';
import { get, post } from './api.js';
import { state, putCard, loadCard, projectName } from './store.js';
import { laneLabel } from './model.js';
import { deleteCard, deleteDraft, deleteProject, moveCard, updateCard, brainstormUpdate, cancelRun } from './actions.js';

const SCOPE_RE = /backlog|to do|scope/i;

/**
 * Edit a task: title, description, Auto/Manual and target branch (POST /cards/<id>).
 * Title and description can change only while the task has no run (in To do); the dialog says so
 * up front and offers "Move to To do and edit", which stops the current run (kept in history).
 */
export function editTaskDialog(initial) {
  return new Promise((resolve) => {
    let card = state.cards.get(initial.id) || initial;
    const dialog = h('dialog', { class: 'dialog wide', 'aria-labelledby': 'edit-task-title' });
    const title = h('input', { class: 'input', type: 'text', maxlength: 240, value: card.title || '' });
    const description = h('textarea', { class: 'input', rows: 8, maxlength: 20000, value: card.description || '' });
    let autopilot = !!card.autopilot;
    const modeAuto = h('button', { class: 'seg', type: 'button', role: 'radio', text: 'Auto' });
    const modeManual = h('button', { class: 'seg', type: 'button', role: 'radio', text: 'Manual' });
    const modeNote = h('p', { class: 'muted small' });
    const syncMode = () => {
      modeAuto.classList.toggle('active', autopilot); modeAuto.setAttribute('aria-checked', String(autopilot));
      modeManual.classList.toggle('active', !autopilot); modeManual.setAttribute('aria-checked', String(!autopilot));
      modeNote.textContent = autopilot ? 'Auto continues through Plan, Implement, Test and Review when checks pass.' : 'Manual waits for you after each stage.';
    };
    modeAuto.addEventListener('click', () => { autopilot = true; syncMode(); });
    modeManual.addEventListener('click', () => { autopilot = false; syncMode(); });
    syncMode();
    const branch = h('input', { class: 'input mono', type: 'text', value: card.target_branch || '', placeholder: 'Project default', list: 'edit-task-branches', autocomplete: 'off', spellcheck: 'false' });
    const branches = h('datalist', { id: 'edit-task-branches' });
    get('/projects/' + encodeURIComponent(card.project) + '/branches').then((value) => {
      if (value?.available) branches.replaceChildren(...value.branches.map((item) => h('option', { value: item.name })));
    }).catch(() => {});
    const scopeNote = h('div', { class: 'scope-note' });
    const error = h('p', { class: 'auth-error', role: 'alert' });
    const errorActions = h('div', { class: 'form-actions' });
    const save = h('button', { class: 'btn primary', type: 'submit', text: 'Save' });
    const close = (value) => { dialog.close(); resolve(value); };

    const scopeLocked = () => !!card.run_id || card.lane === 'done';
    function renderScope() {
      const locked = scopeLocked();
      title.readOnly = description.readOnly = locked;
      scopeNote.replaceChildren();
      if (card.lane === 'done') {
        scopeNote.append(h('div', { class: 'banner queued' }, icon('alert'), h('div', { class: 'banner-text', text: 'Completed tasks can’t change. Create a follow-up task for further work.' })));
        modeAuto.disabled = modeManual.disabled = branch.readOnly = true;
      } else if (locked) {
        scopeNote.append(h('div', { class: 'banner queued' }, icon('alert'),
          h('div', { class: 'banner-text' }, h('strong', { text: 'Title and description are locked while this task has a run. ' }),
            h('span', { text: 'Mode and target branch can change now. To change what the task should do, move it back to To do.' })),
          moveAndEditButton()));
      }
    }
    function moveAndEditButton() {
      const button = h('button', { class: 'btn sm', type: 'button', text: 'Move to To do and edit' });
      button.addEventListener('click', async () => {
        const ok = await confirmDialog({ title: 'Move to To do and edit?', confirm: 'Move to To do',
          body: 'The current run stops and stays in the task history, and the task goes back to To do so you can change what it should do. Start it again with Plan when ready.' });
        if (!ok) return;
        button.disabled = true;
        // Pause Auto first so the scheduler doesn't pick the task up again while it is being edited;
        // Save applies the mode chosen in this dialog.
        if (card.autopilot) {
          const paused = await updateCard(card, { autopilot: false });
          if (!paused) { button.disabled = false; return; }
          card = paused;
          modeNote.textContent = 'Auto is paused while you edit. Save applies the mode selected here.';
        }
        const moved = await moveCard(card, 'backlog');
        if (moved) { card = moved; renderScope(); errorActions.replaceChildren(); error.textContent = ''; title.focus(); }
        else button.disabled = false;
      });
      return button;
    }

    const form = h('form', { class: 'dialog-body' },
      h('div', { class: 'dialog-head' }, h('h2', { class: 'dialog-title', id: 'edit-task-title', text: 'Edit task' }),
        h('button', { class: 'icon-btn sm', type: 'button', 'aria-label': 'Close', on: { click: () => close(null) } }, icon('x'))),
      h('p', { class: 'muted small', text: projectName(card.project) + ' · ' + laneLabel(card.lane) + (card.assignee?.harness ? ' · lead ' + harnessLabel(card.assignee.harness) : '') }),
      scopeNote,
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Title' }), title),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Description' }), description),
      h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Mode' }), h('div', { class: 'seg-group', role: 'radiogroup', 'aria-label': 'Mode' }, modeAuto, modeManual), modeNote),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Target branch' }), branch, branches,
        h('p', { class: 'muted small', text: 'Where the verified work merges. Leave empty for the project default.' })),
      error, errorActions,
      h('div', { class: 'dialog-actions' }, h('button', { class: 'btn', type: 'button', text: 'Cancel', on: { click: () => close(null) } }), save));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const fields = {};
      if (!title.readOnly && title.value.trim() !== (card.title || '')) fields.title = title.value.trim();
      if (!description.readOnly && description.value.trim() !== (card.description || '')) fields.description = description.value.trim();
      if (autopilot !== !!card.autopilot) fields.autopilot = autopilot;
      const target = branch.value.trim() || null;
      if (target !== (card.target_branch || null)) fields.target_branch = target;
      if (!Object.keys(fields).length) { close(card); return; }
      save.disabled = true; error.textContent = ''; errorActions.replaceChildren();
      try {
        const result = await post('/cards/' + encodeURIComponent(card.id), fields);
        const value = result.card || result;
        putCard(value);
        toast('Task saved.', 'success');
        close(value);
      } catch (failure) {
        error.textContent = failure.message;
        if (SCOPE_RE.test(failure.message) && card.lane !== 'done') errorActions.append(moveAndEditButton());
        loadCard(card.id).then((fresh) => { card = fresh; }).catch(() => {});
      } finally { save.disabled = false; }
    });
    dialog.append(form);
    dialog.addEventListener('close', () => { dialog.remove(); resolve(null); });
    document.body.append(dialog);
    dialog.showModal();
    renderScope();
    autoGrow(description, 360);
    (title.readOnly ? branch : title).focus();
  });
}

/** Rename a brainstorm (its plan is edited in place on the brainstorm page). */
export function renameDraftDialog(draft) {
  return new Promise((resolve) => {
    const dialog = h('dialog', { class: 'dialog' });
    const title = h('input', { class: 'input', type: 'text', maxlength: 240, value: draft.title || '' });
    const error = h('p', { class: 'auth-error', role: 'alert' });
    const save = h('button', { class: 'btn primary', type: 'submit', text: 'Save' });
    const form = h('form', { class: 'dialog-body' }, h('h2', { class: 'dialog-title', text: 'Rename brainstorm' }),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Title' }), title),
      h('p', { class: 'muted small', text: 'To change the plan, use Edit plan on the brainstorm page.' }), error,
      h('div', { class: 'dialog-actions' }, h('button', { class: 'btn', type: 'button', text: 'Cancel', on: { click: () => dialog.close() } }), save));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      if (!title.value.trim() || title.value.trim() === draft.title) { dialog.close(); return; }
      save.disabled = true;
      try { await brainstormUpdate(draft, { title: title.value.trim() }); toast('Renamed.', 'success'); dialog.close(); }
      catch (failure) { error.textContent = failure.message; save.disabled = false; }
    });
    dialog.append(form);
    dialog.addEventListener('close', () => { dialog.remove(); resolve(); });
    document.body.append(dialog);
    dialog.showModal();
    title.select();
  });
}

export async function confirmDeleteCard(card) {
  const hide = card.managed_externally || card.origin?.source === 'session_history';
  const active = (card.active_jobs || []).length > 0;
  const ok = await confirmDialog({ title: (hide ? 'Hide “' : 'Delete “') + card.title + '”?', confirm: hide ? 'Hide' : 'Move to Trash', tone: 'danger',
    body: hide ? 'It disappears from the board; the original session is unchanged. You can restore it from Trash.'
      : 'The task moves to Trash' + (active ? ' and its running agents are asked to stop' : '') + '. Evidence and history are kept, and you can restore it from Trash.' });
  if (!ok) return false;
  const result = await deleteCard(card);
  if (result && location.hash.includes(encodeURIComponent(card.id))) location.hash = '#/board';
  return !!result;
}

export async function confirmDeleteDraft(draft) {
  const ok = await confirmDialog({ title: 'Delete brainstorm “' + draft.title + '”?', confirm: 'Move to Trash', tone: 'danger',
    body: 'The conversation and its plan move to Trash. Tasks already added to To do are not affected. You can restore it from Trash.' });
  if (!ok) return false;
  const result = await deleteDraft(draft);
  if (result && location.hash.includes(encodeURIComponent(draft.id))) location.hash = '#/brainstorms';
  return !!result;
}

export async function confirmDeleteProject(project) {
  const ok = await confirmDialog({ title: 'Delete project “' + (project.name || project.id) + '”?', confirm: 'Move to Trash', tone: 'danger',
    body: 'The project and its tasks are hidden and workers stop using it. You can restore it from Trash.' });
  if (!ok) return false;
  return !!(await deleteProject(project));
}

export async function confirmCancelRun(runId) {
  const ok = await confirmDialog({ title: 'Cancel this run?', confirm: 'Cancel run', cancel: 'Keep running', tone: 'danger',
    body: 'Queued jobs are cancelled and running agents are asked to stop. Evidence is kept; the task stays on the board.' });
  return ok ? cancelRun(runId) : false;
}
