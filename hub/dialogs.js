// Edit and delete dialogs for tasks, brainstorms and projects. Each confirm says what happens.

import { h, icon, toast, confirmDialog, autoGrow, harnessLabel } from './ui.js';
import { get, post } from './api.js';
import { state, putCard, loadCard, projectName, workerMachine } from './store.js';
import { laneLabel, stageLabel, holdingSteps, canStopRun, restartStepLines, restartNoun } from './model.js';
import { deleteCard, deleteDraft, deleteProject, moveCard, updateCard, brainstormUpdate, cancelRun, restartStep } from './actions.js';

/** What an empty target branch does (EMPTY-TARGET-PR-01): the task gets its own branch and a pull request. */
export const EMPTY_TARGET_LABEL = 'New branch and pull request';

/**
 * Where the pull request of a task without a target branch goes (EMPTY-TARGET-PR-01): into the branch its work
 * started from (the controller's `pull_request_base`), which for a task that has not started yet is normally the
 * repository's default branch.
 */
export function pullRequestBaseText(card, project) {
  const started = card?.source_context?.branch;
  if (started) return 'into ' + started + ', the branch its work started from';
  return 'into the branch its work starts from' + (project?.default_branch ? ' (normally ' + project.default_branch + ')' : '');
}

/**
 * Edit a task: title, description, Auto/Manual and target branch (POST /cards/<id>).
 * Title and description can change only while the task has no run (in To do). While a step of the run is queued or
 * running the controller accepts only the mode, so the target branch is locked too and the dialog offers to stop the
 * run; "Move to To do and edit" is offered only when the controller allows that move.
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
    const branch = h('input', { class: 'input mono', type: 'text', value: card.target_branch || '', placeholder: EMPTY_TARGET_LABEL, list: 'edit-task-branches', autocomplete: 'off', spellcheck: 'false' });
    const branches = h('datalist', { id: 'edit-task-branches' });
    get('/projects/' + encodeURIComponent(card.project) + '/branches').then((value) => {
      if (value?.available) branches.replaceChildren(...value.branches.map((item) => h('option', { value: item.name })));
    }).catch(() => {});
    const branchNote = h('p', { class: 'muted small' });
    const syncBranchNote = () => {
      const project = state.projects.find((item) => item.id === card.project);
      const merges = project?.merge_branches || [];
      const publisher = project?.publication?.worker_id;
      branchNote.textContent = 'Where the verified work merges. Leave empty to publish it to a new branch of its own and open a pull request '
        + pullRequestBaseText(card, project) + ', merging nothing.'
        + (merges.length ? ' A named branch must be one of ' + merges.join(', ') + (publisher ? ', the branches ' + workerMachine(publisher) + ' is granted to publish.' : ', the branches the publishing machines are granted.') : '');
    };
    syncBranchNote();
    const scopeNote = h('div', { class: 'scope-note' });
    const error = h('p', { class: 'auth-error', role: 'alert' });
    const save = h('button', { class: 'btn primary', type: 'submit', text: 'Save' });
    const close = (value) => { dialog.close(); resolve(value); };

    function renderScope() {
      const done = card.lane === 'done';
      const held = !done && !!card.edit_blocked;
      title.readOnly = description.readOnly = !!card.run_id || done;
      modeAuto.disabled = modeManual.disabled = done;
      branch.readOnly = done;
      branch.disabled = held;
      branch.placeholder = EMPTY_TARGET_LABEL;
      syncBranchNote();
      scopeNote.replaceChildren();
      if (done) {
        scopeNote.append(h('div', { class: 'banner queued' }, icon('alert'), h('div', { class: 'banner-text', text: 'Completed tasks can’t change. Create a follow-up task for further work.' })));
        return;
      }
      if (!card.run_id) return;
      const canMoveBack = (card.available_transitions || []).includes('backlog');
      const lines = [];
      if (held) {
        lines.push(h('p', null, h('strong', { text: card.edit_blocked + '. ' }), h('span', { text: 'Mode can change now.' })));
      }
      const stoppable = !canMoveBack && canStopRun(card);
      lines.push(h('p', null, h('strong', { text: 'Title and description are locked while this task has a run. ' }),
        h('span', { text: canMoveBack ? 'To change what the task should do, move it back to To do.'
          : stoppable ? 'To change what it should do, stop the run, then move it back to To do.'
            : (card.transition_blocked?.backlog || 'It can’t move back to To do right now') + '.' })));
      const actions = [];
      if (canMoveBack) actions.push(moveAndEditButton());
      else if (stoppable) actions.push(stopButton());
      scopeNote.append(h('div', { class: 'banner queued' }, icon('alert'), h('div', { class: 'banner-text' }, lines), ...actions));
    }
    function stopButton() {
      const button = h('button', { class: 'btn sm', type: 'button', text: 'Stop this run' });
      button.addEventListener('click', async () => {
        button.disabled = true;
        const stopped = await confirmStopRun(card);
        if (stopped) {
          try { card = await loadCard(card.id); } catch { /* the board refresh brings it */ }
          error.textContent = '';
          renderScope();
        } else button.disabled = false;
      });
      return button;
    }
    function moveAndEditButton() {
      const button = h('button', { class: 'btn sm', type: 'button', text: 'Move to To do and edit' });
      button.addEventListener('click', async () => {
        const ok = await confirmDialog({ title: 'Move to To do and edit?', confirm: 'Move to To do',
          body: 'The task goes back to To do so you can change what it should do. Its current run ends and stays in the task history. Start it again with Plan when ready.' });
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
        if (moved) { card = moved; renderScope(); error.textContent = ''; title.focus(); }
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
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Target branch' }), branch, branches, branchNote),
      error,
      h('div', { class: 'dialog-actions' }, h('button', { class: 'btn', type: 'button', text: 'Cancel', on: { click: () => close(null) } }), save));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const fields = {};
      if (!title.readOnly && title.value.trim() !== (card.title || '')) fields.title = title.value.trim();
      if (!description.readOnly && description.value.trim() !== (card.description || '')) fields.description = description.value.trim();
      if (autopilot !== !!card.autopilot) fields.autopilot = autopilot;
      const target = branch.value.trim() || null;
      if (!branch.disabled && !branch.readOnly && target !== (card.target_branch || null)) fields.target_branch = target;
      if (!Object.keys(fields).length) { close(card); return; }
      save.disabled = true; error.textContent = '';
      try {
        const result = await post('/cards/' + encodeURIComponent(card.id), fields);
        const value = result.card || result;
        putCard(value);
        toast('Task saved.', 'success');
        close(value);
      } catch (failure) {
        error.textContent = failure.message;
        // The card may have changed under the dialog (a step was queued, the run stopped): show what holds now.
        loadCard(card.id).then((fresh) => { card = fresh; renderScope(); }).catch(() => {});
      } finally { save.disabled = false; }
    });
    dialog.append(form);
    dialog.addEventListener('close', () => { dialog.remove(); resolve(null); });
    document.body.append(dialog);
    dialog.showModal();
    renderScope();
    autoGrow(description, 360);
    (title.readOnly ? (branch.disabled ? modeAuto : branch) : title).focus();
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

/**
 * Stop a card's run (POST /runs/<id>/cancel), saying first what stops: a queued step has not started and loses
 * nothing; a running step's agent is asked to stop. Finished steps keep their results and nothing restarts on its own.
 */
export async function confirmStopRun(card, run = null) {
  const steps = holdingSteps(card, run);
  const line = (step) => {
    const stage = stageLabel(step.stage);
    if (step.status === 'queued') return stage + ' is queued and has not started, so cancelling it loses no work.';
    const who = [step.harness ? harnessLabel(step.harness) : '', step.worker_id ? workerMachine(step.worker_id) : ''].filter(Boolean).join(' on ');
    return stage + ' is running' + (who ? ' (' + who + ')' : '') + '; its agent is asked to stop, and this stage does not finish.';
  };
  const ok = await confirmDialog({ title: 'Stop this run?', tone: 'danger', confirm: 'Stop run',
    cancel: steps.every((step) => step.status === 'queued') ? 'Keep it queued' : 'Keep running',
    body: [
      ...(steps.length ? steps.map((step) => h('p', { text: line(step) })) : [h('p', { text: 'Queued steps are cancelled and running agents are asked to stop.' })]),
      h('p', { text: 'Stages that already finished keep their results and evidence in the task’s history, and nothing restarts on its own.' }),
      h('p', { text: 'Afterwards you can change the target branch, move the task to To do to edit what it should do, or start it again with Plan, which begins a new run.' }),
    ] });
  return ok ? cancelRun(card.run_id, { card }) : false;
}

/**
 * RESTART-STEP-01: restart a card's running plan, implementation or review on the current execution settings
 * (POST /runs/<id>/restart-step), saying first that its work is kept and that no attempt is spent.
 */
export async function confirmRestartStep(card, step) {
  const who = [step.harness ? harnessLabel(step.harness) : '', step.worker_id ? workerMachine(step.worker_id) : ''].filter(Boolean).join(' on ');
  const ok = await confirmDialog({ title: 'Restart the ' + restartNoun(step.stage) + ' on current settings?',
    confirm: 'Restart and keep work', cancel: 'Keep running',
    body: restartStepLines(step, who).map((text) => h('p', { text })) });
  return ok ? restartStep(card.run_id, step, { card }) : false;
}

/** Cancel a run that has no card (a question or a history follow-up). */
export async function confirmCancelRun(runId) {
  const ok = await confirmDialog({ title: 'Cancel this run?', confirm: 'Cancel run', cancel: 'Keep running', tone: 'danger',
    body: 'Queued jobs are cancelled and running agents are asked to stop. Evidence is kept; the task stays on the board.' });
  return ok ? cancelRun(runId) : false;
}
