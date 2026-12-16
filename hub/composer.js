// The one composer: Start task (Auto) · Add to To do · Brainstorm · Ask the hub.
// Used at the top of Home and in the global "New task" dialog.

import { h, fill, icon, toast, autoGrow, modKey, markdown, spinner, harnessLabel, uid } from './ui.js';
import { state, on } from './store.js';
import { get } from './api.js';
import { createTask, createBrainstorm, askHub } from './actions.js';
import { PUBLISH_MODES, advancedDefaults, advancedChanges } from './model.js';
import { EMPTY_TARGET_LABEL } from './dialogs.js';

export const MODES = [
  { id: 'auto', label: 'Start task', short: 'Start', hint: 'Plans, implements, tests and reviews automatically', placeholder: 'Describe the task. Agents plan, implement, test and review it…', submit: 'Start task' },
  { id: 'todo', label: 'Add to To do', short: 'To do', hint: 'Saved for later; you move it to Plan', placeholder: 'Describe the task to add to To do…', submit: 'Add to To do' },
  { id: 'brainstorm', label: 'Brainstorm', short: 'Brainstorm', hint: 'Discuss and shape a plan before any work starts', placeholder: 'What idea do you want to think through?', submit: 'Start brainstorm' },
  { id: 'ask', label: 'Ask the hub', short: 'Ask', hint: 'Instant answers about progress across every agent', placeholder: 'Ask anything — “what’s running?”, “what needs me?”', submit: 'Ask' },
];

const drafts = new Map();       // mode → unsent text (memory only)
const lastProjectKey = 'kordlet.hub.composer-project';

export const needsSetup = (project) => !!project?.history_only || !!project?.catalog || (!!project?.managed && project.readiness?.status !== 'ready');

function defaultProject() {
  if (state.project) return state.project;
  let saved = '';
  try { saved = localStorage.getItem(lastProjectKey) || ''; } catch { /* ignore */ }
  if (state.projects.some((p) => p.id === saved)) return saved;
  return (state.projects.find((p) => p.managed && !needsSetup(p)) || state.projects.find((p) => !needsSetup(p)) || state.projects[0])?.id || '';
}

/** A status message as a sentence: the readiness texts carry no closing punctuation. */
function sentence(text) { const t = String(text).trim(); return /[.!?…]$/.test(t) ? t : t + '.'; }

/**
 * options: mode, onAsk(text, project) → Promise (Home renders a thread), onDone(), autofocus
 */
export function createComposer({ mode = 'auto', onAsk = null, onDone = null, autofocus = false } = {}) {
  let current = mode;
  const tabs = h('div', { class: 'composer-modes', role: 'tablist', 'aria-label': 'What do you want to do?' });
  const textarea = h('textarea', { class: 'composer-input', rows: 2, maxlength: 12000, 'aria-label': 'Message' });
  const project = h('select', { class: 'select sm', 'aria-label': 'Project' });
  const lead = h('select', { class: 'select sm', 'aria-label': 'Lead agent' });
  // Advanced (docs/v2/ideas.md): how the work publishes, prefilled from the project; only what the owner changes is sent.
  const publish = h('select', { class: 'select sm', 'aria-label': 'Publish mode' }, PUBLISH_MODES.map((item) => h('option', { value: item.id, text: item.id === 'idea_branch' ? 'Idea branch: one branch and one pull request per plan' : item.label })));
  const publishNote = h('p', { class: 'muted small' });
  const listId = 'composer-branches-' + uid();
  const target = h('input', { class: 'input sm mono', type: 'text', list: listId, autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Target branch', placeholder: 'Project default' });
  const targetList = h('datalist', { id: listId });
  const autoMerge = h('input', { type: 'checkbox' });
  const autoMergeLabel = h('label', { class: 'check sm', title: 'Kordlet merges the pull request once its required checks pass' }, autoMerge, h('span', { text: 'Auto-merge the final pull request' }));
  const ci = h('input', { type: 'checkbox' });
  const ciLabel = h('label', { class: 'check sm', title: 'Let agents repair failing checks of the pull request' }, ci, h('span', { text: 'Auto-fix failing checks' }));
  const subagents = h('input', { type: 'checkbox' });
  const subagentsLabel = h('label', { class: 'check sm', title: 'Let each step use its agent’s own subagents' }, subagents, h('span', { text: 'Use subagents' }));
  const advancedSummary = h('span', { class: 'muted small' });
  const advanced = h('details', { class: 'composer-advanced' }, h('summary', null, h('span', { text: 'Advanced' }), ' ', advancedSummary),
    h('div', { class: 'composer-advanced-body' },
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Publish' }), publish, publishNote),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Target branch' }), target, targetList),
      autoMergeLabel, ciLabel, subagentsLabel));
  const hint = h('span', { class: 'composer-hint muted small' });
  const submit = h('button', { class: 'btn primary', type: 'submit' });
  const warning = h('p', { class: 'composer-warning small', hidden: true });
  const answer = h('div', { class: 'composer-answer', hidden: true });
  const form = h('form', { class: 'composer' }, tabs, textarea, warning, advanced,
    h('div', { class: 'composer-bar' }, h('div', { class: 'composer-options' }, project, lead), hint, submit), answer);
  const grow = autoGrow(textarea, 320);
  let busy = false;

  for (const item of MODES) {
    const tab = h('button', { class: 'composer-mode', type: 'button', role: 'tab', data: { mode: item.id }, 'aria-label': item.label },
      h('span', { class: 'lbl-long', text: item.label }), h('span', { class: 'lbl-short', text: item.short }));
    tab.addEventListener('click', () => setMode(item.id, true));
    tabs.append(tab);
  }

  function renderProjects() {
    // Ask defaults to the whole workspace (or the sidebar's project); work modes need a project.
    const value = current === 'ask' ? (project.dataset.mode === 'ask' ? project.value : state.project || '') : (project.dataset.mode !== 'ask' && project.value) || defaultProject();
    project.dataset.mode = current;
    const options = state.projects.map((p) => h('option', { value: p.id, text: (p.name || p.id) + (needsSetup(p) ? ' · needs setup' : '') }));
    if (current === 'ask') options.unshift(h('option', { value: '', text: 'All projects' }));
    project.replaceChildren(...options);
    project.value = state.projects.some((p) => p.id === value) || (current === 'ask' && !value) ? value : defaultProject();
    renderLead();
  }
  function selectedProject() { return state.projects.find((p) => p.id === project.value) || null; }
  function renderLead() {
    const p = selectedProject();
    const allowed = p?.allowed_harnesses || ['codex', 'claude'];
    const previous = lead.value;
    lead.replaceChildren(h('option', { value: '', text: harnessLabel(p?.planner_harness || 'codex') + ' lead' }),
      ...allowed.filter((name) => name !== p?.planner_harness).map((name) => h('option', { value: name, text: harnessLabel(name) + ' lead' })));
    lead.value = [...lead.options].some((option) => option.value === previous) ? previous : '';
    if (advanced.dataset.project !== (p?.id || '')) applyDefaults(p);
    renderState();
  }
  /** The project's own choices; a branch list is read for the target's suggestions. */
  function applyDefaults(p) {
    advanced.dataset.project = p?.id || '';
    const defaults = advancedDefaults(p);
    publish.value = defaults.publish_mode;
    target.value = '';
    autoMerge.checked = defaults.pr_auto_merge;
    ci.checked = defaults.ci_autofix;
    subagents.checked = defaults.subagents;
    targetList.replaceChildren();
    if (p?.id) get('/projects/' + encodeURIComponent(p.id) + '/branches').then((value) => {
      if (value?.available && advanced.dataset.project === p.id) targetList.replaceChildren(...value.branches.map((item) => h('option', { value: item.name })));
    }).catch(() => {});
  }
  function advancedValues() {
    return { publish_mode: publish.value, target_branch: target.value.trim(), pr_auto_merge: autoMerge.checked, ci_autofix: ci.checked, subagents: subagents.checked };
  }
  function renderAdvanced() {
    const item = PUBLISH_MODES.find((mode) => mode.id === publish.value);
    publishNote.textContent = item?.note || '';
    autoMergeLabel.hidden = publish.value !== 'idea_branch';
    ciLabel.hidden = publish.value === 'verify';
    // A task that merges on its own with no target opens a pull request from a branch of its own (EMPTY-TARGET-PR-01).
    target.placeholder = current !== 'brainstorm' && publish.value === 'per_card' ? EMPTY_TARGET_LABEL : 'Project default';
    advancedSummary.textContent = '· ' + [item?.label, target.value.trim()].filter(Boolean).join(' · ');
  }
  function renderState() {
    const item = MODES.find((m) => m.id === current);
    for (const tab of tabs.children) { const on = tab.dataset.mode === current; tab.classList.toggle('active', on); tab.setAttribute('aria-selected', String(on)); }
    textarea.placeholder = item.placeholder;
    submit.textContent = busy ? (current === 'ask' ? 'Asking…' : 'Sending…') : item.submit;
    hint.textContent = item.hint;
    hint.title = item.hint + ' · ↵ to send, Shift↵ for a new line';
    lead.hidden = !(current === 'auto' || current === 'todo' || current === 'brainstorm');
    advanced.hidden = !(current === 'auto' || current === 'todo' || current === 'brainstorm');
    renderAdvanced();
    const p = selectedProject();
    const blocked = current === 'auto' && needsSetup(p);
    warning.hidden = !blocked && !(current !== 'ask' && !state.projects.length && state.projectsLoaded);
    warning.textContent = blocked ? sentence(p?.readiness?.message || 'Finish this project’s setup before starting work.') + ' You can still add it to To do.' : 'Add a project first (Settings › Projects).';
    submit.disabled = busy || blocked || (current !== 'ask' && !project.value);
  }
  function setMode(next, focus = false) {
    drafts.set(current, textarea.value);
    current = next;
    textarea.value = drafts.get(current) || '';
    grow();
    renderProjects();
    if (focus) textarea.focus();
  }

  async function send() {
    const text = textarea.value.trim();
    if (!text || busy || submit.disabled) return;
    busy = true; renderState();
    const projectId = project.value;
    try { localStorage.setItem(lastProjectKey, projectId); } catch { /* ignore */ }
    try {
      if (current === 'ask') {
        if (onAsk) { textarea.value = ''; grow(); await onAsk(text, projectId || null); }
        else await askInline(text, projectId || null);
      } else if (current === 'brainstorm') {
        const settings = advancedChanges(advancedDefaults(selectedProject()), advancedValues());
        const draft = await createBrainstorm({ project: projectId, idea: text, harness: lead.value || null, settings });
        textarea.value = '';
        toast('Brainstorm started — the lead agent is reading the project.', 'success');
        onDone?.();
        location.hash = '#/brainstorms/' + encodeURIComponent(draft.id);
      } else {
        const values = advancedValues();
        const settings = advancedChanges(advancedDefaults(selectedProject()), values);
        const card = await createTask({ project: projectId, text, mode: current, harness: lead.value || null,
          ciAutofix: ci.checked, targetBranch: values.target_branch || null, settings });
        textarea.value = '';
        onDone?.();
        if (current === 'auto') { toast('Task started.', 'success'); location.hash = '#/task/' + encodeURIComponent(card.id); }
        else toast('Added to To do.', 'success', { action: { label: 'Open', run: () => { location.hash = '#/task/' + encodeURIComponent(card.id); } } });
      }
      drafts.delete(current);
    } catch (error) {
      toast(error.message + ' Your text is kept; sending again will not create a duplicate.', 'error');
    } finally {
      busy = false; grow(); renderState();
    }
  }

  async function askInline(text, projectId) {
    answer.hidden = false;
    answer.replaceChildren(h('div', { class: 'ask-q' }, h('strong', { text: 'You' }), h('p', { text })), h('div', { class: 'ask-a' }, spinner(), h('span', { class: 'muted', text: 'Thinking…' })));
    try {
      const result = await askHub(text, projectId);
      textarea.value = '';
      const body = result.answer || result.status_answer || 'Your question was sent to the workspace brain. Its answer will appear on Home.';
      fill(answer.lastElementChild, markdown(body), result.answer ? null : h('p', { class: 'muted small', text: 'A fuller answer is on its way — see Ask the hub on Home.' }));
    } catch (error) {
      answer.lastElementChild.replaceChildren(h('p', { class: 'error', text: error.notFound ? 'Ask the hub is not available on this controller yet.' : error.message }));
    }
  }

  form.addEventListener('submit', (event) => { event.preventDefault(); send(); });
  textarea.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); send(); }
  });
  project.addEventListener('change', renderLead);
  for (const control of [publish, target]) control.addEventListener(control === target ? 'input' : 'change', renderAdvanced);
  const off = on('projects', renderProjects);
  setMode(current);
  if (autofocus) requestAnimationFrame(() => textarea.focus());

  return { el: form, focus: () => textarea.focus(), setMode: (next) => setMode(next, true), destroy: off };
}

/** Global "New task" dialog (N, ⌘K actions, top bar). */
export function openComposerDialog(mode = 'auto') {
  const existing = document.querySelector('dialog.composer-dialog');
  if (existing) { existing.querySelector('textarea')?.focus(); return; }
  const dialog = h('dialog', { class: 'dialog composer-dialog', 'aria-label': 'New' });
  const composer = createComposer({ mode, autofocus: true, onDone: () => dialog.close() });
  dialog.append(h('div', { class: 'dialog-body' },
    h('div', { class: 'dialog-head' }, h('h2', { class: 'dialog-title', text: 'What should the swarm do?' }),
      h('button', { class: 'icon-btn sm', type: 'button', 'aria-label': 'Close', on: { click: () => dialog.close() } }, icon('x'))),
    composer.el,
    h('p', { class: 'muted small', text: 'Tip: ' + modKey + ' K jumps anywhere.' })));
  dialog.addEventListener('close', () => { composer.destroy(); dialog.remove(); });
  dialog.addEventListener('click', (event) => { if (event.target === dialog) dialog.close(); });
  document.body.append(dialog);
  dialog.showModal();
  composer.focus();
}
