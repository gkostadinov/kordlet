// Settings: projects (add / edit with GitHub preview), sign-in & devices, and Trash.
// Routes: #/settings[/projects[/new|/<id>]] · #/settings/access · #/trash

import { h, icon, chip, pill, emptyState, loadingState, errorState, toast, harnessLabel, HARNESSES, fmtDateTime, human, withMenu, fill } from './ui.js';
import { state, on, loadProjects, loadNodes, projectName, loadBoard } from './store.js';
import { previewProject, saveProject, loadTrash, restoreCard, loadDeletedDrafts, restoreDraft, loadArchivedProjects, restoreProject } from './actions.js';
import { projectMenuItems } from './menus.js';
import { confirmDeleteProject } from './dialogs.js';
import { devicesPanel } from './auth.js';
import { needsSetup } from './composer.js';
import { notificationsControl } from './notifications.js';
import { branchPrefixProblem, AGENT_KORDLET_ACCESS, agentAccessLabel } from './model.js';

const PUBLICATION = {
  idea_branch: ['One branch and one pull request per plan', 'Cards of one plan merge into a shared branch; when all are done the whole branch is tested and reviewed and one pull request goes into the target. A task made on its own is a plan of one.'],
  verify: ['Verify only', 'Stop after trusted tests and independent review. Nothing is merged or deployed.'],
  auto_merge: ['Merge into the task branch', 'Merge after tests and review. Needs an enrolled publishing worker and normal branch protection.'],
  manual_merge: ['Manual merge (current policy)', 'Keeps the existing manual merge policy.'],
};

/** The value of the Publisher choice that lets any available machine publish (PUBLISHER-ANY-01). */
export const ANY_PUBLISHER = 'any';

const machineName = (id) => state.nodes.list.find((node) => node.id === id)?.machine || id;

/** The idea settings of a project's publication as the form starts them (docs/v2/ideas.md, Settings). */
export function ideaSettings(project) {
  const publication = project?.publication || {};
  return {
    branch_prefix: typeof publication.branch_prefix === 'string' ? publication.branch_prefix : 'kordlet/',
    pr_auto_merge: publication.pr_auto_merge === true,
    auto_fix: (publication.auto_fix ?? project?.ci_autofix) !== false,
    subagents: publication.subagents !== false,
  };
}

/**
 * The `publication` a project save sends, or null when nothing changed. A new project sends the whole choice. An edit
 * sends the mode and publisher together, and only when either changed (the controller needs the mode with a publisher,
 * and a mode without one unpins it), plus each idea setting the owner changed. Idea settings alone keep the mode and
 * the publisher, and the controller takes them while the project has work.
 */
export function publicationPayload({ existing, mode, initialMode, publisher, initialPublisher, settings, initialSettings }) {
  const changed = Object.fromEntries(Object.entries(settings).filter(([key, value]) => value !== initialSettings[key]));
  // The branch prefix and auto-merge belong to the idea branch; the others hold in every mode that publishes.
  if (mode !== 'idea_branch') { delete changed.branch_prefix; delete changed.pr_auto_merge; }
  if (mode === 'verify') delete changed.auto_fix;
  const modeChanged = !existing || mode !== initialMode || (mode !== 'verify' && publisher !== initialPublisher);
  if (!modeChanged) return Object.keys(changed).length ? changed : null;
  const base = mode === 'verify' ? { mode } : { mode, worker_id: publisher === ANY_PUBLISHER ? null : publisher };
  return { ...base, ...changed };
}

const sameSet = (a, b) => a.length === b.length && a.every((item) => b.includes(item));

/** NEW-TARGET-BRANCH-01: the new merge branches typed in the form, one per line or separated by commas, each once. */
export function newBranchNames(text) {
  const names = String(text || '').split(/[\n,]/).map((name) => name.trim()).filter(Boolean);
  return [...new Set(names)];
}

/**
 * NEW-TARGET-BRANCH-01: the `publication` a save sends with the new merge branches the owner named: `new_branches`
 * beside whatever else changed, or alone (the controller takes them alone while the project has work). Nothing is
 * added when none is named.
 */
export function withNewBranches(publication, names) {
  if (!names.length) return publication;
  return { ...(publication || {}), new_branches: names };
}

/** NEW-TARGET-BRANCH-01: where a named new merge branch stands, as the owner reads it. */
export function newBranchState(branch) {
  const from = branch?.from || 'the default branch';
  if (branch?.created?.commit) return 'created from ' + from + ' at ' + String(branch.created.commit).slice(0, 7);
  if (branch?.exists) return 'exists on GitHub';
  return 'not created yet: the first task that merges into it creates it from ' + from;
}

/**
 * The body a project save sends. A new project sends the whole form; an edit sends only the fields the owner changed,
 * so a change the controller takes while the project has work (idea settings alone) is not refused for the others.
 * `allowed_harnesses` goes only when it differs from `initialAllowed`.
 */
export function projectPayload(existing, form, initialAllowed, publication) {
  const payload = {};
  if (form.name && form.name !== (existing?.name || '')) payload.name = form.name;
  if (!existing) payload.github_repo = form.github_repo;
  if (!existing || form.planner_harness !== (existing.planner_harness || 'codex')) payload.planner_harness = form.planner_harness;
  if (!existing || form.test_command !== (existing.test_command || '').trim()) payload.test_command = form.test_command;
  if (!existing || form.auto_install_dependencies !== (existing.auto_install_dependencies !== false)) payload.auto_install_dependencies = form.auto_install_dependencies;
  if (!existing || !sameSet(form.worker_ids, existing.selected_workers || [])) payload.worker_ids = form.worker_ids;
  if (!sameSet(form.allowed_harnesses, initialAllowed)) payload.allowed_harnesses = form.allowed_harnesses;
  // AGENT-KORDLET-01: sent only when the owner changed it (a new project starts off unless the owner chose otherwise).
  if (form.agent_kordlet_access && form.agent_kordlet_access !== (existing?.agent_kordlet_access || 'off')) payload.agent_kordlet_access = form.agent_kordlet_access;
  // The step time limits are set on an existing project only, each when the owner changed it.
  if (existing) {
    for (const key of ['implement_timeout_s', 'timeout_s']) {
      if (Number.isInteger(form[key]) && form[key] !== existing.step_limits?.[key]) payload[key] = form[key];
    }
    // An implementation with no limit of its own follows the other steps' (at least an hour): a change to those keeps
    // the implementation limit shown, so it never moves unseen.
    const shown = existing.step_limits?.implement_timeout_s;
    if ('timeout_s' in payload && !('implement_timeout_s' in payload) && Number.isInteger(shown)) payload.implement_timeout_s = shown;
  }
  if (publication) payload.publication = publication;
  return payload;
}

/** The longest and shortest step time limit, in seconds, the controller accepts. */
export const STEP_LIMIT_RANGE = [60, 14400];

/** Seconds from a number of hours or minutes typed in the form (`unit` 3600 or 60), or null when it is not a number. */
export function limitSeconds(value, unit) {
  const number = Number.parseFloat(String(value ?? '').trim().replace(',', '.'));
  return Number.isFinite(number) ? Math.round(number * unit) : null;
}

/** A time limit as the owner reads it: `3 h`, `1 h 30 min`, `30 min`. */
export function limitText(seconds) {
  if (!Number.isFinite(seconds) || seconds <= 0) return '';
  const minutes = Math.round(seconds / 60);
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return [hours ? hours + ' h' : '', rest ? rest + ' min' : ''].filter(Boolean).join(' ') || '1 min';
}

/** The project's step time limits in one line, or '' when the controller sent none. */
export function limitsText(project) {
  const limits = project?.step_limits || {};
  const implement = limitText(limits.implement_timeout_s);
  const other = limitText(limits.timeout_s);
  return [implement ? 'Implementation ' + implement : '', other ? 'other steps ' + other : ''].filter(Boolean).join(' · ');
}

/** `owner/name` of a GitHub repository typed as `owner/name` or as its address, lowercased as the controller stores it. */
export function repoKey(value) {
  return String(value || '').trim().replace(/^https?:\/\/github\.com\//i, '').replace(/\.git$/i, '').replace(/\/+$/, '').toLowerCase();
}

/**
 * The machines the Publisher choice offers (PUBLISHER-ANY-01): only the machines selected for the project, each with
 * whether its GitHub publishing access covers the project's repository (`scoped`). A pinned machine that is no longer
 * selected stays listed, marked, so saving never changes the pin silently.
 */
export function publisherChoices(nodes, selectedIds, repo, chosen = ANY_PUBLISHER) {
  const wanted = repoKey(repo);
  const selected = new Set(selectedIds);
  const label = (node) => node.machine || node.id;
  const choices = nodes.filter((node) => selected.has(node.id) && node.status !== 'revoked').map((node) => {
    const scoped = !!wanted && (node.publication_scopes || []).some((scope) => repoKey(scope.repo) === wanted);
    return { id: node.id, selected: true, scoped,
      text: label(node) + (scoped ? ' · can publish ' + wanted : ' · no access to publish ' + (wanted || 'this repository')) + (node.online ? '' : ' · offline') };
  });
  if (chosen && chosen !== ANY_PUBLISHER && !choices.some((choice) => choice.id === chosen)) {
    const node = nodes.find((item) => item.id === chosen);
    choices.push({ id: chosen, selected: false, scoped: false, text: (node ? label(node) : chosen) + ' · not selected for this project' });
  }
  return choices;
}

/** Who publishes a project's merges: one pinned machine, or any available machine that may (PUBLISHER-ANY-01). */
export function publisherText(project) {
  const pinned = project.publication?.worker_id;
  if (pinned) return machineName(pinned);
  const available = project.publication?.available_workers || [];
  return 'Any available machine' + (available.length ? ' (now: ' + available.map(machineName).join(', ') + ')' : '');
}

/** Where tasks merge: the default merge branch, the branches the publishing machines are granted and who publishes (read-only). */
function mergeRows(project) {
  const branches = project.merge_branches || [];
  if (!project.default_target_branch && !branches.length) return [];
  const publisher = project.publication?.worker_id;
  const machine = publisher ? machineName(publisher) : null;
  return [
    project.default_target_branch ? [h('dt', { text: 'Merges into' }), h('dd', null, h('span', { class: 'mono', text: project.default_target_branch }),
      h('span', { class: 'muted small', text: 'new tasks’ target branch; a task whose target is cleared gets its own branch and a pull request' }))] : null,
    branches.length ? [h('dt', { text: 'Merge branches' }), h('dd', null, ...branches.map((name) => chip(name, 'mono')),
      h('span', { class: 'muted small', text: machine ? 'granted by ' + machine + '’s publishing access' : 'granted by the publishing machines’ access' }))] : null,
    project.new_branches?.length ? [h('dt', { text: 'New merge branches' }), h('dd', null, ...project.new_branches.map((branch) =>
      h('div', null, chip(branch.name, 'mono'), h('span', { class: 'muted small', text: newBranchState(branch) }))))] : null,
    project.publication?.mode && project.publication.mode !== 'verify' ? [h('dt', { text: 'Publisher' }), h('dd', { text: publisherText(project) })] : null,
  ].filter(Boolean);
}

function tabsNav(active) {
  const item = (id, label, href) => h('a', { class: 'tab-btn' + (active === id ? ' active' : ''), href, 'aria-current': active === id ? 'page' : null, text: label });
  return h('nav', { class: 'tabs settings-tabs', 'aria-label': 'Settings' }, item('projects', 'Projects', '#/settings/projects'), item('access', 'Sign-in & devices', '#/settings/access'), item('trash', 'Trash', '#/trash'));
}

export function mount(root, route, { setTitle }) {
  const cleanups = [];
  const page = h('div', { class: 'page settings-page' });
  root.append(page);

  function show(next) {
    for (const off of cleanups.splice(0)) off();
    const section = next.name === 'trash' ? 'trash' : next.parts[1] === 'access' ? 'access' : 'projects';
    const body = h('div', { class: 'settings-body' });
    page.replaceChildren(tabsNav(section), body);
    if (section === 'access') { setTitle('Sign-in & devices', [{ label: 'Settings' }]); body.append(notificationsControl(), devicesPanel()); }
    else if (section === 'trash') { setTitle('Trash', [{ label: 'Settings' }]); trash(body); }
    else if (next.parts[2]) projectForm(body, next.parts[2] === 'new' ? null : next.parts[2]);
    else { setTitle('Projects', [{ label: 'Settings' }]); projectList(body); }
  }

  // ---------------------------------------------------------------- projects
  function projectList(body) {
    const render = () => {
      if (!state.projectsLoaded) { body.replaceChildren(loadingState('Loading projects…')); return; }
      if (state.projectsError && !state.projects.length) { body.replaceChildren(errorState(state.projectsError, loadProjects)); return; }
      body.replaceChildren(
        h('div', { class: 'page-head' }, h('p', { class: 'muted', text: 'Projects connect a GitHub repository, its verification checks and the machines that may work on it.' }),
          h('span', { class: 'spacer' }), h('a', { class: 'btn primary sm', href: '#/settings/projects/new' }, icon('plus'), h('span', { text: 'Add project' }))),
        state.projects.length ? h('div', { class: 'project-list' }, state.projects.map((project) => {
          const ready = !needsSetup(project) && project.readiness?.status !== 'error';
          const panel = h('article', { class: 'panel project' });
          fill(panel, 
            h('div', { class: 'panel-head' },
              h('div', null, h('h2', { text: project.name || project.id }), h('span', { class: 'muted small mono', text: project.github_repo || project.id })),
              h('span', { class: 'spacer' }),
              pill(ready ? 'success' : 'attention', ready ? 'Ready' : human(project.readiness?.status || 'Needs setup')),
              project.managed ? h('a', { class: 'btn sm', href: '#/settings/projects/' + encodeURIComponent(project.id), text: 'Edit' })
                : project.catalog || project.history_only ? h('a', { class: 'btn sm', href: '#/settings/projects/new', title: 'History is imported; connect its GitHub repository and checks before starting work', text: 'Connect repository' })
                  : chip(project.kind === 'fixture' ? 'Operator-managed' : human(project.kind || 'config'), 'muted'),
              withMenu(panel, () => projectMenuItems(project), { label: 'Project actions', buttonClass: 'row-menu-btn always' })),
            project.readiness?.message ? h('p', { class: 'muted small', text: project.readiness.message }) : null,
            h('dl', { class: 'kv compact' },
              h('dt', { text: 'Lead' }), h('dd', { text: harnessLabel(project.planner_harness) + ' · ' + (project.allowed_harnesses || []).map(harnessLabel).join(', ') }),
              h('dt', { text: 'When done' }), h('dd', { text: (PUBLICATION[project.publication?.mode]?.[0] || human(project.completion_action)) + (project.publication?.reason ? ' — ' + project.publication.reason : '') }),
              project.default_branch ? [h('dt', { text: project.default_target_branch ? 'GitHub default' : 'Default branch' }), h('dd', { class: 'mono', text: project.default_branch })] : null,
              ...mergeRows(project),
              project.test_command ? [h('dt', { text: 'Checks' }), h('dd', null, h('pre', { class: 'tx-pre compact', text: project.test_command }))] : null,
              limitsText(project) ? [h('dt', { text: 'Time limits' }), h('dd', { text: limitsText(project) })] : null,
              project.agent_kordlet_access && project.agent_kordlet_access !== 'off' ? [h('dt', { text: 'Card agents' }), h('dd', { text: agentAccessLabel(project) })] : null,
              project.selected_workers?.length ? [h('dt', { text: 'Machines' }), h('dd', null, project.selected_workers.map((id) => chip(state.nodes.list.find((n) => n.id === id)?.machine || id, 'chip-machine')))] : null));
          return panel;
        })) : emptyState('No projects yet', 'Add a GitHub repository to start giving the swarm work.'));
    };
    cleanups.push(on('projects', render), on('nodes', render));
    loadProjects(); loadNodes();
    render();
  }

  function projectForm(body, projectId) {
    const existing = projectId ? state.projects.find((project) => project.id === projectId) : null;
    if (projectId && !existing) {
      body.replaceChildren(state.projectsLoaded ? emptyState('Project not found', 'Only owner-managed GitHub projects can be edited here.') : loadingState());
      if (!state.projectsLoaded) { const off = on('projects', () => { off(); show({ name: 'settings', parts: ['settings', 'projects', projectId] }); }); cleanups.push(off); }
      return;
    }
    if (existing && !existing.managed) { body.replaceChildren(emptyState('This project is operator-managed', 'Its settings live in the controller configuration file.')); return; }
    setTitle(existing ? 'Edit ' + (existing.name || existing.id) : 'Add project', [{ label: 'Settings' }, { label: 'Projects', href: '#/settings/projects' }]);
    const repo = h('input', { class: 'input', type: 'text', required: !existing, readOnly: !!existing, value: existing?.github_repo ? 'https://github.com/' + existing.github_repo : '', placeholder: 'owner/repository or https://github.com/owner/repository', autocomplete: 'off', spellcheck: 'false' });
    const preview = h('p', { class: 'muted small', role: 'status', text: existing ? [existing.github_repo, existing.default_branch ? 'Default branch ' + existing.default_branch : ''].filter(Boolean).join(' · ') : 'Uses your machines’ existing GitHub access to read the repository.' });
    const name = h('input', { class: 'input', type: 'text', maxlength: 120, value: existing?.name || '' });
    const lead = h('select', { class: 'select' }, HARNESSES.map((id) => h('option', { value: id, text: harnessLabel(id) })));
    lead.value = existing?.planner_harness || 'codex';
    // The agents tasks may use. The lead is always one of them; the list is sent only when the owner changed it.
    const initialAllowed = existing?.allowed_harnesses || ['codex', 'claude'];
    const agents = h('div', { class: 'choices' }, HARNESSES.map((id) => h('label', { class: 'choice compact' },
      h('input', { type: 'checkbox', value: id, checked: initialAllowed.includes(id) }), h('span', { text: harnessLabel(id) }))));
    const allowedNow = () => [...agents.querySelectorAll('input:checked')].map((input) => input.value);
    // A box ticked only because its agent became the lead is unticked again when the lead moves on; a box the owner
    // ticked by hand stays ticked.
    const autoTicked = new Set();
    const syncAgents = () => {
      for (const input of agents.querySelectorAll('input')) {
        const isLead = input.value === lead.value;
        if (isLead && !input.checked) { input.checked = true; autoTicked.add(input.value); }
        else if (!isLead && autoTicked.has(input.value)) { input.checked = false; autoTicked.delete(input.value); }
        input.disabled = isLead;
      }
    };
    agents.addEventListener('change', (event) => autoTicked.delete(event.target.value));
    lead.addEventListener('change', syncAgents); syncAgents();
    const checks = h('textarea', { class: 'input mono', rows: 3, value: existing?.test_command || '', placeholder: 'npm test', spellcheck: 'false' });
    const install = h('input', { type: 'checkbox', checked: existing ? existing.auto_install_dependencies !== false : true });
    // How long one step may run: implementation in hours, every other step in minutes (an existing project only).
    const limits = existing?.step_limits || {};
    // A box left as it was shown sends nothing, so a limit the boxes round (4000 s shows as 1.11 h) never changes.
    const shownHours = Number.isFinite(limits.implement_timeout_s) ? String(+(limits.implement_timeout_s / 3600).toFixed(2)) : '';
    const shownMinutes = Number.isFinite(limits.timeout_s) ? String(Math.round(limits.timeout_s / 60)) : '';
    const implementHours = h('input', { class: 'input', type: 'number', max: 4, step: 'any', inputmode: 'decimal', value: shownHours });
    const otherMinutes = h('input', { class: 'input', type: 'number', min: 1, max: 240, step: 1, inputmode: 'numeric', value: shownMinutes });
    const limitsField = existing ? h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Time limits' }),
      h('div', { class: 'limit-fields' },
        h('label', { class: 'field' }, h('span', { class: 'muted small', text: 'Implementation (hours)' }), implementHours),
        h('label', { class: 'field' }, h('span', { class: 'muted small', text: 'Other steps (minutes)' }), otherMinutes)),
      h('p', { class: 'muted small', text: 'How long one step may run: an implementation, and every other step (plan, test, review, merge). A step that runs out of time keeps its work and is retried with twice the time, up to 4 hours. New limits apply to steps that start after saving.' })) : null;
    // A new project starts in the idea branch mode (docs/v2/ideas.md); an existing one keeps its mode.
    const initialMode = existing?.publication?.mode || (existing ? (existing.completion_action === 'verify' ? 'verify' : 'manual_merge') : 'idea_branch');
    const publication = h('select', { class: 'select' }, Object.entries(PUBLICATION).filter(([id]) => id !== 'manual_merge' || initialMode === 'manual_merge').map(([id, [label]]) => h('option', { value: id, text: label })));
    publication.value = initialMode;
    const publicationNote = h('p', { class: 'muted small' });
    const syncNote = () => { publicationNote.textContent = existing?.publication?.mode === publication.value && existing.publication.reason ? existing.publication.reason : PUBLICATION[publication.value][1]; };
    publication.addEventListener('change', syncNote); syncNote();
    const initialSettings = ideaSettings(existing);
    const prefix = h('input', { class: 'input mono', type: 'text', maxlength: 32, value: initialSettings.branch_prefix, autocomplete: 'off', spellcheck: 'false' });
    const prefixNote = h('p', { class: 'muted small' });
    const prefixField = h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Branch prefix' }), prefix, prefixNote);
    const syncPrefix = () => { const problem = branchPrefixProblem(prefix.value); prefixNote.textContent = problem || 'Each plan’s branch is this prefix and the plan’s name, for example ' + prefix.value + 'csv-export.'; prefixNote.classList.toggle('error', !!problem); };
    prefix.addEventListener('input', syncPrefix); syncPrefix();
    const autoMerge = h('input', { type: 'checkbox', checked: initialSettings.pr_auto_merge });
    const autoMergeField = h('label', { class: 'check' }, autoMerge, h('span', { text: 'Auto-merge a plan’s pull request: Kordlet merges it once its required checks pass' }));
    const autoFix = h('input', { type: 'checkbox', checked: initialSettings.auto_fix });
    const autoFixField = h('label', { class: 'check' }, autoFix, h('span', { text: 'Auto-fix failing checks of pull requests' }));
    const subagents = h('input', { type: 'checkbox', checked: initialSettings.subagents });
    const subagentsField = h('label', { class: 'check' }, subagents, h('span', { text: 'Let each step use its agent’s own subagents' }));
    // AGENT-KORDLET-01: what a card's agent may do with Kordlet's own tools while its step runs.
    const agentAccess = h('select', { class: 'select' }, AGENT_KORDLET_ACCESS.map(([id, label]) => h('option', { value: id, text: label })));
    agentAccess.value = existing?.agent_kordlet_access || 'off';
    const agentAccessField = h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Card agents’ Kordlet access' }), agentAccess, h('p', { class: 'muted small', text: 'Lets the agent of each card’s plan, implementation and review read this project’s board and machines, and with messaging talk with the agents of its other cards (each card’s chat shows every message). They never move, merge or change cards or machines, and never see credentials, transcripts or other projects.' }));
    const syncIdea = () => {
      prefixField.hidden = autoMergeField.hidden = publication.value !== 'idea_branch';
      autoFixField.hidden = publication.value === 'verify';
    };
    publication.addEventListener('change', syncIdea); syncIdea();
    // NEW-TARGET-BRANCH-01: merge branches that do not exist yet, named on an existing project that merges.
    const newBranches = h('textarea', { class: 'input mono', rows: 2, placeholder: 'releases/v1.8.0', spellcheck: 'false', autocomplete: 'off' });
    const newBranchesField = existing ? h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Add new merge branches' }), newBranches,
      h('p', { class: 'muted small', text: 'Branches that do not exist on GitHub yet, one per line or separated by commas. Tasks can target one at once and start from ' + (existing.default_branch || 'the default branch') + '; the first task that merges into it creates it from ' + (existing.default_branch || 'the default branch') + '’s head. The publishing machine’s own GitHub access must list the branch too.' })) : null;
    const syncNewBranches = () => { if (newBranchesField) newBranchesField.hidden = publication.value === 'verify'; };
    publication.addEventListener('change', syncNewBranches); syncNewBranches();
    // PUBLISHER-ANY-01: any available machine that may publish the repository (the default), or one named machine.
    const initialPublisher = existing?.publication?.worker_id || ANY_PUBLISHER;
    const publisher = h('select', { class: 'select' });
    const publisherNote = h('p', { class: 'muted small' });
    const publisherField = h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Publisher' }), publisher, publisherNote);
    const workers = h('div', { class: 'choices' });
    const tickedWorkers = () => [...workers.querySelectorAll('input:checked')].map((input) => input.value);
    const renderWorkers = () => {
      // A refreshed machine list keeps the boxes the owner already changed.
      const rendered = workers.querySelector('input[type=checkbox]');
      const selected = new Set(rendered ? tickedWorkers() : existing?.selected_workers || state.nodes.list.filter((node) => node.online && node.enabled !== false).map((node) => node.id));
      workers.replaceChildren(...(state.nodes.list.length ? state.nodes.list.map((node) => h('label', { class: 'choice compact' },
        h('input', { type: 'checkbox', value: node.id, checked: selected.has(node.id), disabled: node.status === 'revoked' }),
        h('span', { text: (node.machine || node.id) + (node.online ? '' : ' · offline') }))) : [h('p', { class: 'muted small', text: 'Add a machine under Machines first.' })]));
    };
    renderWorkers();
    // Only the machines selected below may publish; each says whether its GitHub access covers this repository.
    let choices = [];
    const projectRepo = () => existing?.github_repo || repo.value;
    const renderPublisher = () => {
      const chosen = publisher.value || initialPublisher;
      choices = publisherChoices(state.nodes.list, tickedWorkers(), projectRepo(), chosen);
      publisher.replaceChildren(h('option', { value: ANY_PUBLISHER, text: 'Any available machine' }),
        ...choices.map((choice) => h('option', { value: choice.id, text: choice.text })));
      publisher.value = chosen;
    };
    const syncPublisher = () => {
      publisherField.hidden = publication.value === 'verify';
      const choice = choices.find((item) => item.id === publisher.value);
      publisherNote.textContent = publisher.value === ANY_PUBLISHER
        ? 'Any machine selected below whose GitHub access covers this repository takes the merge.'
        : choice && !choice.selected ? 'This machine is not selected below, so it cannot publish. Select it, or choose another publisher.'
          : choice && !choice.scoped ? 'This machine has no GitHub access to publish this repository, so it cannot take the merge. Choose another publisher.'
            : 'Only this machine publishes this project’s merges.';
    };
    const refreshPublisher = () => { renderPublisher(); syncPublisher(); };
    refreshPublisher();
    publication.addEventListener('change', syncPublisher);
    publisher.addEventListener('change', syncPublisher);
    workers.addEventListener('change', refreshPublisher);
    repo.addEventListener('change', refreshPublisher);
    cleanups.push(on('nodes', () => { renderWorkers(); refreshPublisher(); }));
    loadNodes();
    let previewEpoch = 0;
    repo.addEventListener('blur', async () => {
      if (existing || !repo.value.trim()) return;
      const epoch = ++previewEpoch;
      preview.textContent = 'Reading repository details…';
      try {
        const result = await previewProject(repo.value.trim());
        if (epoch !== previewEpoch) return;
        if (!name.value) name.value = result.name || '';
        if (!checks.value && result.suggested_test_command) checks.value = result.suggested_test_command;
        preview.textContent = result.available ? result.github_repo + ' · default branch ' + result.default_branch + ' · ' + (result.branches || []).length + ' branches' : result.reason || 'Repository details are not available yet.';
      } catch (error) { if (epoch === previewEpoch) preview.textContent = error.message; }
    });
    const error = h('p', { class: 'auth-error', role: 'alert' });
    const save = h('button', { class: 'btn primary', type: 'submit', text: existing ? 'Save project' : 'Add project' });
    const field = (label, control, note = null) => h('label', { class: 'field' }, h('span', { class: 'field-label', text: label }), control, note);
    const form = h('form', { class: 'panel form' },
      field('GitHub repository', repo, preview),
      field('Name', name),
      field('Lead agent', lead, h('p', { class: 'muted small', text: 'Plans and reviews. Implementation tasks can use any allowed agent.' })),
      h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Allowed agents' }), agents,
        h('p', { class: 'muted small', text: 'A machine takes a task only with an agent it runs. OMP and Paseo need a machine set up for them.' })),
      field('Verification commands', checks, h('p', { class: 'muted small', text: 'One command per line. These trusted checks run after implementation.' })),
      h('label', { class: 'check' }, install, h('span', { text: 'Install dependencies automatically before checks' })),
      limitsField,
      field('When a task is done', publication, publicationNote),
      prefixField, autoMergeField, autoFixField, subagentsField, agentAccessField,
      publisherField,
      existing && mergeRows(existing).length ? h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Where tasks merge' }),
        h('dl', { class: 'kv compact' }, mergeRows(existing)),
        h('p', { class: 'muted small', text: 'Read-only: these come from the publishing machines’ own GitHub access. A task’s target branch must be one of them to merge; a task with no target branch gets its own branch and a pull request instead.' })) : null,
      newBranchesField,
      h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Machines that may work on it' }), workers),
      error,
      h('div', { class: 'form-actions' },
        existing ? h('button', { class: 'btn ghost danger', type: 'button', text: 'Delete project', on: { click: async () => { if (await confirmDeleteProject(existing)) location.hash = '#/settings/projects'; } } }) : null,
        h('span', { class: 'spacer' }), h('a', { class: 'btn ghost', href: '#/settings/projects', text: 'Cancel' }), save));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      if (publication.value === 'idea_branch' && branchPrefixProblem(prefix.value)) { error.textContent = 'Branch prefix: ' + branchPrefixProblem(prefix.value); prefix.focus(); return; }
      const implementLimit = implementHours.value === shownHours ? null : limitSeconds(implementHours.value, 3600);
      const otherLimit = otherMinutes.value === shownMinutes ? null : limitSeconds(otherMinutes.value, 60);
      const outside = (value) => value !== null && (value < STEP_LIMIT_RANGE[0] || value > STEP_LIMIT_RANGE[1]);
      if (existing && (outside(implementLimit) || outside(otherLimit))) {
        error.textContent = 'Time limits: each step may run from 1 minute to 4 hours.';
        (outside(implementLimit) ? implementHours : otherMinutes).focus();
        return;
      }
      const settings = { branch_prefix: prefix.value, pr_auto_merge: autoMerge.checked, auto_fix: autoFix.checked, subagents: subagents.checked };
      const named = existing && publication.value !== 'verify' ? newBranchNames(newBranches.value) : [];
      const publicationBody = withNewBranches(publicationPayload({ existing, mode: publication.value, initialMode, publisher: publisher.value, initialPublisher, settings, initialSettings }), named);
      const payload = projectPayload(existing, { name: name.value.trim(), github_repo: repo.value.trim(), planner_harness: lead.value, test_command: checks.value.trim(),
        auto_install_dependencies: install.checked, worker_ids: tickedWorkers(), allowed_harnesses: allowedNow(), agent_kordlet_access: agentAccess.value,
        implement_timeout_s: implementLimit, timeout_s: otherLimit }, initialAllowed, publicationBody);
      save.disabled = true; error.textContent = '';
      try {
        const result = await saveProject(existing, payload);
        const project = result.project;
        await loadProjects();
        loadBoard();
        toast(project?.readiness?.status === 'ready' ? 'Project saved — ready for tasks.' : 'Project saved. ' + (project?.readiness?.message || 'Connecting machines…'), 'success');
        location.hash = '#/settings/projects';
      } catch (failure) {
        error.textContent = failure.message + ' Your settings are kept; saving again will not create a duplicate.';
      } finally { save.disabled = false; }
    });
    body.replaceChildren(form);
    (existing ? name : repo).focus();
  }

  // ---------------------------------------------------------------- trash
  // Trash: deleted tasks, deleted brainstorms and archived projects, each restorable.
  function trash(body) {
    const render = async () => {
      body.replaceChildren(loadingState('Loading Trash…'));
      const [tasks, drafts, projects] = await Promise.allSettled([loadTrash(state.project || null), loadDeletedDrafts(), loadArchivedProjects()]);
      const restoreButton = (run, label = 'Restore') => {
        const button = h('button', { class: 'btn sm', type: 'button', text: label });
        button.addEventListener('click', async () => { button.disabled = true; if (await run()) render(); else button.disabled = false; });
        return button;
      };
      const section = (title, result, rows, empty) => h('section', { class: 'panel' },
        h('div', { class: 'panel-head' }, h('h2', { text: title }), result.status === 'fulfilled' ? h('span', { class: 'count', text: String(rows.length) }) : null),
        result.status === 'rejected' ? h('p', { class: 'muted small', text: result.reason?.notFound ? 'Needs the updated controller.' : result.reason?.message })
          : rows.length ? h('ul', { class: 'rows' }, rows) : h('p', { class: 'muted small', text: empty }));
      const cardRows = (tasks.value?.cards || []).map((card) => h('li', { class: 'row' },
        h('div', { class: 'row-main' }, h('a', { href: '#/task/' + encodeURIComponent(card.id), text: card.title }),
          h('span', { class: 'muted small', text: [projectName(card.project), 'deleted ' + fmtDateTime(card.deleted_at), card.deletion?.status === 'cancellation_requested' ? 'waiting for agents to stop' : 'evidence kept'].join(' · ') })),
        restoreButton(() => restoreCard(card))));
      const draftRows = (drafts.value?.drafts || []).filter((draft) => !state.project || draft.project === state.project).map((draft) => h('li', { class: 'row' },
        h('div', { class: 'row-main' }, h('strong', { text: draft.title }),
          h('span', { class: 'muted small', text: [projectName(draft.project), draft.deleted_at ? 'deleted ' + fmtDateTime(draft.deleted_at) : '', (draft.plan?.tasks?.length || 0) + ' planned tasks'].filter(Boolean).join(' · ') })),
        restoreButton(() => restoreDraft(draft))));
      const projectRows = (projects.value?.projects || []).map((project) => h('li', { class: 'row' },
        h('div', { class: 'row-main' }, h('strong', { text: project.name || project.id }),
          h('span', { class: 'muted small', text: [project.github_repo || project.id, project.archived_at ? 'deleted ' + fmtDateTime(project.archived_at) : ''].filter(Boolean).join(' · ') })),
        restoreButton(() => restoreProject(project))));
      body.replaceChildren(
        h('p', { class: 'muted', text: 'Nothing here is lost. Restored tasks come back paused (Auto off); restart them with a new Plan when ready.' }),
        h('div', { class: 'stack' },
          section('Tasks', tasks, cardRows, state.project ? 'No deleted tasks in ' + projectName(state.project) + '.' : 'No deleted tasks.'),
          section('Brainstorms', drafts, draftRows, 'No deleted brainstorms.'),
          section('Projects', projects, projectRows, 'No deleted projects.')));
    };
    render();
  }

  show(route);
  return {
    update(next) { show(next); return true; },
    destroy() { for (const off of cleanups) off(); },
  };
}

