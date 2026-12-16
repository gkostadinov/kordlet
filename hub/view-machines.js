// Machines: one card per worker (online state, harness sign-in and limits, current job with a
// live activity line, accept-work toggle, agent settings, removal), workspace agent defaults,
// usage totals and machine enrollment.

import { h, fill, icon, emptyState, loadingState, errorState, renderIfChanged, harnessLabel, ago, chip, toast, confirmDialog, fmtDateTime, fmtTokens, toggleSwitch, elapsed, human } from './ui.js';
import { state, on, loadNodes, loadUsage, watchNodes, projectName, loadLive } from './store.js';
import { stageLabel } from './model.js';
import { ticker, bindTickers } from './cards.js';
import { setNodeEnabled, setNodeMaxJobs, removeNode, enrollNode, saveNodeProfile, saveExecutionDefaults, loadExecutionDefaults } from './actions.js';

const PROVIDERS = ['codex', 'claude'];
// Agents that run with each machine's own settings: workspace and machine profiles never apply to them.
const OWN_SETTINGS = ['omp'];
// Paseo takes the owner's model and reasoning for the provider each machine runs; provider and permissions stay the machine's own.
const PASEO = 'paseo';
const SOURCE_LABELS = { worker: 'worker.toml', env: 'environment', cli_config: 'CLI settings', cli_builtin: 'CLI built-in' };

/** What each machine reports a field of an agent resolves to when nothing overrides it: [{machine, value, source}]. */
function reported(provider, field, onlyId) {
  return (execution?.machines || []).filter((row) => (!onlyId || row.id === onlyId) && row.effective?.[provider])
    .map((row) => ({ machine: row.machine || row.id, value: row.effective[provider][field] ?? null, source: row.effective[provider][field + '_source'] }));
}

/** "sonnet", or "MacBook: sonnet · Ubuntu: opus" when machines differ; a value nobody can read is "CLI built-in". */
function actualText(rows) {
  if (!rows.length) return '';
  const shown = rows.map((row) => row.value ?? 'CLI built-in');
  if (shown.every((value) => value === shown[0])) return shown[0];
  return rows.map((row, i) => row.machine + ': ' + shown[i]).join(' · ');
}

/** The one value every reporting machine shows, or ''. */
function agreed(rows) {
  const shown = rows.map((row) => row.value ?? 'CLI built-in');
  return shown.length && shown.every((value) => value === shown[0]) ? shown[0] : '';
}

/** Whether reporting machines show different values. */
const differs = (rows) => rows.length > 1 && !agreed(rows);

/** Where the values came from, for a tooltip. */
function sourceText(rows) {
  return rows.map((row) => row.machine + ': ' + (row.value ?? 'not set') + ' (' + (SOURCE_LABELS[row.source] || 'unknown') + ')').join('\n');
}
/** A Codex model's label, naming the machines whose Codex lists it when not all that report a list do. */
function modelLabel(item) {
  const label = item.label || item.id;
  const all = execution?.model_catalog?.machines || [];
  const on = item.machines || [];
  if (!all.length || on.length === all.length) return label;
  return label + ' (' + (on.length ? on.join(', ') : 'controller') + ' only)';
}

const FALLBACK_MODES = { codex: [['full_access', 'Full access'], ['workspace_write', 'Workspace write'], ['read_only', 'Read only']],
  claude: [['bypass_permissions', 'Bypass permissions'], ['accept_edits', 'Accept edits'], ['default', 'Standard permissions']] };

let execution = null;   // {defaults, options}
const nodeDrafts = new Map();
const openSettings = new Set();   // machine ids whose settings disclosure is open

/** Permission / model / reasoning selects for both providers. `inherit` adds "Inherit workspace" choices. */
function profileFields(profiles, options, { inherit = false, disabled = false, onChange = () => {}, machineId = null } = {}) {
  const box = h('div', { class: 'profile-grid' });
  for (const provider of PROVIDERS) {
    const profile = profiles[provider] ||= {};
    const providerOptions = options?.[provider] || {};
    const set = (field, value) => { if (value === undefined) delete profile[field]; else profile[field] = value; onChange(); };
    const select = (label, choices, value) => {
      const control = h('select', { class: 'select sm', disabled, 'aria-label': harnessLabel(provider) + ' ' + label.toLowerCase() }, choices.map(([id, text]) => h('option', { value: id, text })));
      control.value = choices.some(([id]) => id === value) ? value : choices[0]?.[0];
      return [control, h('label', { class: 'field' }, h('span', { class: 'field-label', text: label }), control)];
    };
    const modes = (providerOptions.options || []).map((item) => [item.id, item.label]);
    const modeChoices = [...(inherit ? [['inherit', 'Inherit workspace']] : []), ...(modes.length ? modes : FALLBACK_MODES[provider])];
    const [mode, modeField] = select('Permissions', modeChoices, profile.permission_mode ?? 'inherit');
    mode.addEventListener('change', () => set('permission_mode', mode.value === 'inherit' ? undefined : mode.value));
    const models = (providerOptions.models || []).map((item) => typeof item === 'string' ? { id: item, label: item } : item).filter((item) => item.visibility !== 'hide');
    const actualModel = reported(provider, 'model', machineId);
    const modelDefault = 'Worker default' + (agreed(actualModel) ? ' · ' + agreed(actualModel) : '');
    const modelChoices = [...(inherit ? [['inherit', 'Inherit workspace']] : []), ['default', modelDefault], ...models.map((item) => ['model:' + item.id, modelLabel(item)]), ['custom', 'Custom model ID']];
    const modelValue = !Object.hasOwn(profile, 'model') && inherit ? 'inherit' : profile.model == null ? 'default' : models.some((item) => item.id === profile.model) ? 'model:' + profile.model : 'custom';
    const [model, modelField] = select('Model', modelChoices, modelValue);
    if (actualModel.length) model.title = 'Worker default resolves to\n' + sourceText(actualModel);
    const modelHint = differs(actualModel) ? h('span', { class: 'muted small field-hint', text: 'Worker default: ' + actualText(actualModel) }) : null;
    const custom = h('input', { class: 'input sm', type: 'text', maxlength: 120, placeholder: 'Model ID', value: modelValue === 'custom' ? profile.model || '' : '', hidden: modelValue !== 'custom', disabled, 'aria-label': harnessLabel(provider) + ' custom model' });
    modelField.append(custom);
    if (modelHint) modelField.append(modelHint);
    const effortField = h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Reasoning' }));
    let effort = null;
    let effortHint = null;
    const renderEffort = () => {
      const efforts = models.find((item) => item.id === profile.model)?.reasoning_efforts || providerOptions.reasoning_efforts || (provider === 'codex' ? ['low', 'medium', 'high', 'xhigh'] : ['low', 'medium', 'high', 'max']);
      const actualEffort = reported(provider, 'reasoning_effort', machineId);
      const effortDefault = 'Provider default' + (agreed(actualEffort) ? ' · ' + agreed(actualEffort) : '');
      const choices = [...(inherit ? [['inherit', 'Inherit workspace']] : []), ['default', effortDefault], ...efforts.map((value) => [value, value])];
      if (profile.reasoning_effort && !efforts.includes(profile.reasoning_effort)) choices.push([profile.reasoning_effort, profile.reasoning_effort + ' (saved)']);
      effort?.remove();
      effort = h('select', { class: 'select sm', disabled, 'aria-label': harnessLabel(provider) + ' reasoning effort' }, choices.map(([id, text]) => h('option', { value: id, text })));
      effort.value = !Object.hasOwn(profile, 'reasoning_effort') && inherit ? 'inherit' : profile.reasoning_effort ?? 'default';
      if (actualEffort.length) effort.title = 'Provider default resolves to\n' + sourceText(actualEffort);
      effortHint?.remove();
      effortHint = differs(actualEffort) ? h('span', { class: 'muted small field-hint', text: 'Provider default: ' + actualText(actualEffort) }) : null;
      effort.addEventListener('change', () => set('reasoning_effort', effort.value === 'inherit' ? undefined : effort.value === 'default' ? null : effort.value));
      effortField.append(effort);
      if (effortHint) effortField.append(effortHint);
    };
    renderEffort();
    model.addEventListener('change', () => {
      custom.hidden = model.value !== 'custom';
      set('model', model.value === 'inherit' ? undefined : model.value === 'default' ? null : model.value === 'custom' ? custom.value.trim() || null : model.value.slice(6));
      renderEffort();
      if (!custom.hidden) custom.focus();
    });
    custom.addEventListener('input', () => { set('model', custom.value.trim() || null); });
    box.append(h('fieldset', { class: 'profile' }, h('legend', { text: harnessLabel(provider) }), modeField, modelField, effortField));
  }
  if (options?.[PASEO]) box.append(paseoFields(profiles[PASEO] ||= {}, options, { inherit, disabled, onChange, machineId }));
  return box;
}

/** Paseo's model and reasoning, for the provider each machine's Paseo runs. The provider and permissions stay each
 * machine's own: another provider would run in its own modes, and not every provider has a read-only one. */
function paseoFields(profile, options, { inherit, disabled, onChange, machineId }) {
  const paseo = options[PASEO] || {};
  const providers = reported(PASEO, 'provider', machineId);
  const provider = agreed(providers);
  const select = (label, choices, value) => {
    const control = h('select', { class: 'select sm', disabled, 'aria-label': 'Paseo ' + label.toLowerCase() }, choices.map(([id, text]) => h('option', { value: id, text })));
    control.value = choices.some(([id]) => id === value) ? value : choices[0]?.[0];
    return [control, h('label', { class: 'field' }, h('span', { class: 'field-label', text: label }), control)];
  };
  // Codex's models are offered only where every machine's Paseo runs Codex; otherwise a model is entered by ID.
  const models = provider === 'codex' ? (options.codex?.models || []).map((item) => typeof item === 'string' ? { id: item, label: item } : item).filter((item) => item.visibility !== 'hide') : [];
  const providerLine = h('p', { class: 'muted small field-hint', text: 'Provider: ' + (providers.length ? actualText(providers.map((row) => ({ ...row, value: row.value ? harnessLabel(row.value) : null }))) : "each machine's own") + ' · permissions stay each machine\'s own.' });
  const actualModel = reported(PASEO, 'model', machineId);
  const modelDefault = 'Worker default' + (agreed(actualModel) ? ' · ' + agreed(actualModel) : '');
  const modelChoices = [...(inherit ? [['inherit', 'Inherit workspace']] : []), ['default', modelDefault], ...models.map((item) => ['model:' + item.id, modelLabel(item)]), ['custom', 'Custom model ID']];
  const modelValue = !Object.hasOwn(profile, 'model') && inherit ? 'inherit' : profile.model == null ? 'default' : models.some((item) => item.id === profile.model) ? 'model:' + profile.model : 'custom';
  const [model, modelField] = select('Model', modelChoices, modelValue);
  if (actualModel.length) model.title = 'Worker default resolves to\n' + sourceText(actualModel);
  const custom = h('input', { class: 'input sm', type: 'text', maxlength: 120, placeholder: 'Model ID', value: modelValue === 'custom' ? profile.model || '' : '', hidden: modelValue !== 'custom', disabled, 'aria-label': 'Paseo custom model' });
  modelField.append(custom);
  if (differs(actualModel)) modelField.append(h('span', { class: 'muted small field-hint', text: 'Worker default: ' + actualText(actualModel) }));
  const effortField = h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Reasoning' }));
  let effort = null;
  const renderEffort = () => {
    const own = paseo.reasoning_efforts || ['low', 'medium', 'high'];
    const efforts = (models.find((item) => item.id === profile.model)?.reasoning_efforts || own).filter((item) => own.includes(item));
    const actualEffort = reported(PASEO, 'reasoning_effort', machineId);
    const effortDefault = 'Provider default' + (agreed(actualEffort) ? ' · ' + agreed(actualEffort) : '');
    const choices = [...(inherit ? [['inherit', 'Inherit workspace']] : []), ['default', effortDefault], ...efforts.map((item) => [item, item])];
    if (profile.reasoning_effort && !efforts.includes(profile.reasoning_effort)) choices.push([profile.reasoning_effort, profile.reasoning_effort + ' (saved)']);
    effortField.replaceChildren(effortField.firstChild);
    [effort] = select('Reasoning', choices, !Object.hasOwn(profile, 'reasoning_effort') && inherit ? 'inherit' : profile.reasoning_effort ?? 'default');
    if (actualEffort.length) effort.title = 'Provider default resolves to\n' + sourceText(actualEffort);
    effort.addEventListener('change', () => {
      if (effort.value === 'inherit') delete profile.reasoning_effort; else profile.reasoning_effort = effort.value === 'default' ? null : effort.value;
      onChange();
    });
    effortField.append(effort);
    if (differs(actualEffort)) effortField.append(h('span', { class: 'muted small field-hint', text: 'Provider default: ' + actualText(actualEffort) }));
  };
  renderEffort();
  model.addEventListener('change', () => {
    custom.hidden = model.value !== 'custom';
    if (model.value === 'inherit') delete profile.model;
    else profile.model = model.value === 'default' ? null : model.value === 'custom' ? custom.value.trim() || null : model.value.slice(6);
    onChange();
    renderEffort();
    if (!custom.hidden) custom.focus();
  });
  custom.addEventListener('input', () => { profile.model = custom.value.trim() || null; onChange(); });
  return h('fieldset', { class: 'profile' }, h('legend', { text: harnessLabel(PASEO) }), modelField, effortField, providerLine);
}

function nodeSettings(node) {
  const customized = Object.values(node.execution_profiles || {}).some((profile) => profile && Object.keys(profile).length);
  let draft = nodeDrafts.get(node.id);
  if (!draft) {
    draft = { profiles: { codex: { ...node.execution_profiles?.codex }, claude: { ...node.execution_profiles?.claude }, paseo: { ...node.execution_profiles?.paseo } }, inherit: !customized };
    nodeDrafts.set(node.id, draft);
  }
  const status = h('p', { class: 'muted small', role: 'status', text: 'Applies to the next coding job; running jobs keep their settings.' });
  const fieldsSlot = h('div');
  const renderFields = () => fieldsSlot.replaceChildren(draft.inherit ? h('p', { class: 'muted small', text: 'Uses the workspace defaults below.' })
    : profileFields(draft.profiles, execution?.options, { inherit: true, machineId: node.id, onChange: () => { status.textContent = 'Unsaved changes.'; } }));
  const inherit = h('input', { type: 'checkbox', checked: draft.inherit });
  inherit.addEventListener('change', () => { draft.inherit = inherit.checked; renderFields(); status.textContent = 'Unsaved changes.'; });
  const save = h('button', { class: 'btn sm', type: 'submit', text: 'Save settings' });
  const form = h('form', { class: 'node-settings' }, h('label', { class: 'check' }, inherit, h('span', { text: 'Use workspace defaults' })), fieldsSlot, h('div', { class: 'form-actions' }, save, status));
  renderFields();
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    const modes = {}, profiles = {};
    for (const provider of [...PROVIDERS, ...(execution?.options?.[PASEO] ? [PASEO] : [])]) {
      const raw = draft.profiles[provider] || {};
      if (provider !== PASEO) modes[provider] = draft.inherit ? null : raw.permission_mode ?? null;
      const selected = {};
      for (const key of ['model', 'reasoning_effort']) if (!draft.inherit && Object.hasOwn(raw, key)) selected[key] = raw[key];
      profiles[provider] = Object.keys(selected).length ? selected : null;
    }
    save.disabled = true;
    try { await saveNodeProfile(node, { modes, profiles }); nodeDrafts.delete(node.id); status.textContent = 'Saved for the next job.'; toast('Agent settings saved for ' + (node.machine || node.id) + '.', 'success'); loadNodes(); }
    catch (error) { status.textContent = error.message + ' Retrying reuses the same request.'; }
    finally { save.disabled = false; }
  });
  const details = h('details', { class: 'node-details', open: openSettings.has(node.id) }, h('summary', { text: customized ? 'Agent settings · customized' : 'Agent settings · workspace defaults' }), form);
  details.addEventListener('toggle', () => { if (details.open) openSettings.add(node.id); else openSettings.delete(node.id); });
  return details;
}

/** How many jobs the machine runs at once: the owner's limit, up to what its worker offers. Only a controller that
 * reports `capacity` on its nodes takes the limit. */
function jobsAtOnce(node) {
  const capacity = Number.isInteger(node.capacity) ? node.capacity : null;
  const current = Number.isInteger(node.max_jobs) ? node.max_jobs : null;
  const choices = [['', 'All it offers' + (capacity ? ' (' + capacity + ')' : '')], ...Array.from({ length: 8 }, (_, i) => [String(i + 1), String(i + 1)])];
  const control = h('select', { class: 'select sm', 'aria-label': 'Jobs at once on ' + (node.machine || node.id) }, choices.map(([id, text]) => h('option', { value: id, text })));
  control.value = current ? String(current) : '';
  control.addEventListener('change', async () => {
    control.disabled = true;
    const next = control.value ? Number(control.value) : null;
    if (!(await setNodeMaxJobs(node, next))) control.value = current ? String(current) : '';
    control.disabled = false;
  });
  const short = capacity && current && current > capacity
    ? h('span', { class: 'muted small', text: 'Its worker offers ' + capacity + '; raise [link] slots in its worker.toml to run more.' }) : null;
  return h('label', { class: 'field inline' }, h('span', { class: 'field-label', text: 'Jobs at once' }), control, short);
}

function limitMeter(limit) {
  const used = Math.max(0, Math.min(100, Number(limit.used_percent) || 0));
  const tone = used >= 95 ? 'failed' : used >= 75 ? 'attention' : 'success';
  const meter = h('div', { class: 'meter ' + tone, role: 'meter', 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': used, 'aria-label': (limit.name || 'Window') + ' used' }, h('span', { class: 'meter-fill' }));
  meter.firstElementChild.style.width = used + '%';
  const window = limit.window_minutes ? (limit.window_minutes >= 1440 ? Math.round(limit.window_minutes / 1440) + '-day' : Math.round(limit.window_minutes / 60) + '-hour') + ' window' : limit.name || 'Window';
  return h('div', { class: 'limit' }, h('div', { class: 'limit-head small' }, h('span', { text: window }), h('strong', { text: used.toFixed(0) + '% used' })), meter,
    limit.reset_at ? h('span', { class: 'muted small', text: 'Resets ' + fmtDateTime(limit.reset_at) }) : null);
}

function harnessRow(provider, account) {
  let state = 'Not reported', tone = 'queued';
  if (account) {
    if (account.reason === 'login_required') { state = 'Sign-in required'; tone = 'failed'; }
    else if (account.availability === 'available') { state = 'Signed in'; tone = 'success'; }
    else if (account.reason === 'no_supported_account_reader_configured') { state = 'Signed in · limits not reported'; tone = 'success'; }
    else { state = human(account.reason || account.availability); tone = 'attention'; }
  }
  const limits = (account?.limits || []).filter((limit) => Number.isFinite(limit.used_percent));
  return h('div', { class: 'harness-row' },
    h('div', { class: 'harness-head' }, h('span', { class: 'dot ' + tone }), h('strong', { text: harnessLabel(provider) }), h('span', { class: 'muted small', text: state })),
    account?.reason === 'login_required' ? h('p', { class: 'muted small' }, 'Run ', h('code', { class: 'mono', text: provider === 'claude' ? 'claude auth login' : 'codex login' }), ' on this machine.') : null,
    limits.map(limitMeter));
}

export function mount(root, route, { setTitle }) {
  setTitle('Machines');
  const cleanups = [watchNodes()];
  const summary = h('p', { class: 'muted' });
  const grid = h('div', { class: 'machine-grid' });
  const defaultsBox = h('section', { class: 'panel' });
  const totalsBox = h('section', { class: 'panel' });
  const add = h('button', { class: 'btn primary sm', type: 'button', on: { click: () => enrollDialog() } }, icon('plus'), h('span', { text: 'Add machine' }));
  root.append(h('div', { class: 'page machines-page' },
    h('div', { class: 'page-head' }, summary, h('span', { class: 'spacer' }), add),
    grid,
    h('div', { class: 'two-col' }, defaultsBox, totalsBox)));

  function renderGrid() {
    const nodes = state.nodes.list;
    const liveById = new Map(state.live.workers.map((worker) => [worker.id, worker]));
    const ids = [...new Set([...nodes.map((node) => node.id), ...state.live.workers.map((worker) => worker.id)])];
    const online = ids.filter((id) => liveById.get(id)?.online ?? nodes.find((node) => node.id === id)?.online).length;
    summary.textContent = ids.length ? online + ' of ' + ids.length + ' machines online' + (state.snapshot.paused ? ' · dispatch paused' : '') : '';
    const accounts = state.usage.data?.accounts || [];
    const sig = JSON.stringify([nodes, state.live.release, state.live.workers.map((w) => [w.id, w.online, w.enabled, w.version, w.update, w.jobs.map((j) => j.id)]), accounts.map((a) => [a.provider, a.worker_id, a.availability, a.reason, a.limits]), state.nodes.error?.message]);
    if (!state.nodes.loaded && !state.live.workers.length) { renderIfChanged(grid, 'loading', () => loadingState('Loading machines…')); return; }
    renderIfChanged(grid, sig, () => {
      if (state.nodes.error && !ids.length) return errorState(state.nodes.error, () => loadNodes());
      if (!ids.length) return emptyState('No machines enrolled', 'Add a machine to create its private enrollment credential, then start its worker.');
      return ids.map((id) => {
        const node = nodes.find((item) => item.id === id) || { id };
        const live = liveById.get(id) || {};
        const isOnline = live.online ?? node.online;
        const enabled = (live.enabled ?? node.enabled) !== false && node.status !== 'revoked';
        const harnesses = node.harnesses || live.harnesses || [];
        const jobs = live.jobs || [];
        const lastSeen = Number.isFinite(live.last_seen_s) ? Date.now() / 1000 - live.last_seen_s : node.last_seen || null;
        return h('article', { class: 'machine' + (isOnline ? ' online' : ' offline') },
          h('header', { class: 'machine-head' },
            h('span', { class: 'dot ' + (isOnline ? 'success' : 'muted') + (jobs.length ? ' pulse' : '') }),
            h('div', { class: 'machine-name' }, h('strong', { text: node.machine || live.machine || id }), h('span', { class: 'muted small mono', text: id })),
            h('span', { class: 'spacer' }),
            node.status === 'revoked' ? chip('Revoked', 'failed') : !enabled ? chip('Not taking work', 'attention') : chip(isOnline ? 'Online' : 'Offline', isOnline ? 'success' : 'muted')),
          h('p', { class: 'muted small', text: isOnline ? 'Heartbeat ' + (lastSeen ? ago(lastSeen).textContent : 'now') : lastSeen ? 'Last seen ' + fmtDateTime(lastSeen) : 'Waiting for the first heartbeat' }),
          versionLine(live, state.live.release),
          jobs.length ? h('div', { class: 'machine-jobs' }, jobs.map((job) => h('a', { class: 'machine-job', href: job.card_id ? '#/task/' + encodeURIComponent(job.card_id) + '?job=' + encodeURIComponent(job.id) : '#/live' },
            h('div', { class: 'machine-job-head' }, h('strong', { text: job.task_title }), elapsed(job.started_at, null, 'elapsed mono small')),
            h('span', { class: 'muted small', text: stageLabel(job.stage) + ' · ' + (job.harness ? harnessLabel(job.harness) : 'Trusted checks') }), ticker(job.id))))
            : h('p', { class: 'muted small', text: isOnline ? 'Idle' : '' }),
          h('div', { class: 'harnesses' }, (harnesses.length ? harnesses : PROVIDERS).map((provider) => harnessRow(provider, accounts.find((a) => a.worker_id === id && a.provider === provider)))),
          node.projects?.length ? h('div', { class: 'chips' }, node.projects.map((project) => chip(projectName(project), 'project'))) : null,
          node.status !== 'revoked' && state.nodes.list.some((item) => item.id === id) ? h('div', { class: 'machine-actions' },
            toggleSwitch('Accept new work', enabled, (next) => setNodeEnabled(node, next)),
            Object.hasOwn(node, 'capacity') ? jobsAtOnce(node) : null,
            h('span', { class: 'spacer' }),
            !(node.active_jobs || jobs.length) ? h('button', { class: 'btn ghost sm danger', type: 'button', text: 'Remove', on: { click: async () => {
              if (await confirmDialog({ title: 'Remove ' + (node.machine || id) + '?', body: 'Its enrollment credential is revoked. Run history stays recorded.', confirm: 'Remove machine', tone: 'danger' })) removeNode(node);
            } } }) : null) : null,
          node.status !== 'revoked' && state.nodes.list.some((item) => item.id === id) && execution ? nodeSettings(node) : null);
      });
    });
  }

  function renderDefaults() {
    if (!execution) { renderIfChanged(defaultsBox, 'loading', () => [h('h2', { text: 'Workspace agent defaults' }), loadingState()]); return; }
    if (execution.error) { renderIfChanged(defaultsBox, 'error', () => [h('h2', { text: 'Workspace agent defaults' }), h('p', { class: 'muted', text: execution.error.message })]); return; }
    if (defaultsBox.dataset.sig === 'ready') return;
    defaultsBox.dataset.sig = 'ready';
    const draft = structuredClone(execution.defaults || {});
    const status = h('p', { class: 'muted small', role: 'status', text: 'Changes apply to new jobs.' });
    const save = h('button', { class: 'btn primary sm', type: 'submit', text: 'Save defaults' });
    const form = h('form', null, profileFields(draft, execution.options, { onChange: () => { status.textContent = 'Unsaved changes.'; } }), h('div', { class: 'form-actions' }, save, status));
    form.addEventListener('submit', async (event) => {
      event.preventDefault(); save.disabled = true;
      try { const saved = await saveExecutionDefaults(draft); execution = saved.defaults ? { ...execution, ...saved } : { ...execution, defaults: draft }; status.textContent = 'Saved for new jobs.'; toast('Workspace defaults saved.', 'success'); }
      catch (error) { status.textContent = error.message + ' Retrying reuses the same request.'; }
      finally { save.disabled = false; }
    });
    defaultsBox.replaceChildren(h('h2', { text: 'Workspace agent defaults' }),
      h('p', { class: 'muted small', text: 'Permissions, model and reasoning for every machine unless customized on the machine. Planning and review always stay read-only.' }), form,
      ...[ownSettings()].filter(Boolean));
  }

  /** Paseo and OMP run with each machine's own settings; show what that is, read-only. */
  function ownSettings() {
    const cards = OWN_SETTINGS.map((provider) => {
      const rows = (execution.machines || []).filter((row) => row.effective?.[provider]);
      if (!rows.length) return null;
      return h('fieldset', { class: 'profile' }, h('legend', { text: harnessLabel(provider) }),
        h('dl', { class: 'kv' }, rows.flatMap((row) => {
          const e = row.effective[provider];
          const parts = [e.provider ? harnessLabel(e.provider) + ' provider' : null, e.model ?? 'CLI built-in model',
            (e.reasoning_effort ?? 'built-in') + ' effort'].filter(Boolean);
          const detail = 'Model from ' + (SOURCE_LABELS[e.model_source] || 'unknown') + ', effort from ' + (SOURCE_LABELS[e.reasoning_effort_source] || 'unknown');
          return [h('dt', { text: row.machine || row.id }), h('dd', { text: parts.join(' · '), title: detail })];
        })));
    }).filter(Boolean);
    if (!cards.length) return null;
    return h('div', { class: 'own-settings' }, h('h3', { class: 'small', text: 'Agents with their own settings' }),
      h('p', { class: 'muted small', text: "OMP runs with each machine's own settings (worker.toml, else the CLI's); the defaults above don't apply to it." }),
      h('div', { class: 'profile-grid' }, cards));
  }

  function renderTotals() {
    const totals = state.usage.data?.totals || [];
    renderIfChanged(totalsBox, JSON.stringify([totals, state.usage.error?.message]), () => [h('h2', { text: 'Usage' }),
      state.usage.error && !totals.length ? h('p', { class: 'muted', text: state.usage.error.message })
        : totals.length ? h('dl', { class: 'kv' }, totals.flatMap((total) => [h('dt', { text: harnessLabel(total.harness) }),
          h('dd', { text: [total.jobs + ' jobs', total.observed_jobs ? fmtTokens(total.input_tokens) + ' in · ' + fmtTokens(total.output_tokens) + ' out' : 'tokens not reported', Number.isFinite(total.cost_usd) ? '$' + total.cost_usd.toFixed(2) : ''].filter(Boolean).join(' · ') })]))
          : h('p', { class: 'muted', text: 'No job usage recorded yet.' })]);
  }

  function enrollDialog() {
    const id = h('input', { class: 'input', required: true, pattern: '[A-Za-z0-9][A-Za-z0-9_.-]{0,80}', placeholder: 'e.g. studio-worker', 'aria-label': 'Worker ID' });
    const machine = h('input', { class: 'input', required: true, pattern: '[A-Za-z0-9][A-Za-z0-9_.-]{0,80}', placeholder: 'e.g. studio-mac', 'aria-label': 'Machine name' });
    const projects = h('div', { class: 'choices' }, state.projects.map((project) => h('label', { class: 'choice compact' }, h('input', { type: 'checkbox', value: project.id }), h('span', { text: project.name || project.id }))));
    const result = h('div', { class: 'enroll-result' });
    const submit = h('button', { class: 'btn primary', type: 'submit', text: 'Create enrollment' });
    const dialog = h('dialog', { class: 'dialog' });
    const form = h('form', { class: 'dialog-body' }, h('h2', { class: 'dialog-title', text: 'Add a machine' }),
      h('p', { class: 'muted small', text: 'Creates a private worker credential on the controller. Its contents are never shown in the browser.' }),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Worker ID' }), id),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Machine name' }), machine),
      h('div', { class: 'field' }, h('span', { class: 'field-label', text: 'Projects it may work on' }), projects),
      result,
      h('div', { class: 'dialog-actions' }, h('button', { class: 'btn', type: 'button', text: 'Close', on: { click: () => dialog.close() } }), submit));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const chosen = [...projects.querySelectorAll('input:checked')].map((input) => input.value);
      if (!chosen.length) { toast('Select at least one project.', 'warn'); return; }
      submit.disabled = true;
      try {
        const value = await enrollNode({ id: id.value.trim(), machine: machine.value.trim(), projects: chosen });
        fill(result, h('div', { class: 'banner success' }, icon('check'), h('div', { class: 'banner-text' }, h('strong', { text: 'Enrollment created.' }), h('span', { text: ' Connect the worker next.' }))),
          value.credential_path ? h('p', { class: 'small' }, 'Private credential on the controller: ', h('code', { class: 'mono', text: value.credential_path })) : null,
          value.instructions ? h('pre', { class: 'tx-pre', text: typeof value.instructions === 'string' ? value.instructions : JSON.stringify(value.instructions, null, 2) }) : null);
        loadNodes();
      } catch (error) { toast(error.message, 'error'); }
      finally { submit.disabled = false; }
    });
    dialog.append(form);
    dialog.addEventListener('close', () => dialog.remove());
    document.body.append(dialog);
    dialog.showModal();
    id.focus();
  }

  cleanups.push(on('nodes', renderGrid), on('usage', () => { renderGrid(); renderTotals(); }), on('live', renderGrid), bindTickers(grid));
  loadNodes(); loadUsage(); loadLive();
  loadExecutionDefaults().then((value) => { execution = value; }).catch((error) => { execution = { error }; }).finally(() => { renderDefaults(); grid.dataset.sig = ''; renderGrid(); });
  const refresh = setInterval(() => { if (!document.hidden) loadUsage(); }, 60000);
  cleanups.push(() => clearInterval(refresh));
  renderGrid(); renderDefaults(); renderTotals();

  return { update() { return true; }, destroy() { for (const off of cleanups) off(); } };
}


// Self-updating install (swarmhub/release.py): machines follow the controller's code when idle.
function versionLine(live, release) {
  if (!live?.version) return null;
  const short = (value) => String(value || '').slice(0, 7);
  const update = live.update || {};
  let text = 'Version ' + short(live.version);
  let tone = 'muted';
  if (release && live.version === release) text += ' · up to date';
  else if (update.status === 'updating') { text += ' · updating to ' + short(update.version) + '…'; tone = 'attention'; }
  else if (update.status === 'failed') { text += ' · update to ' + short(update.version) + ' failed: ' + (update.reason || 'unknown reason'); tone = 'failed'; }
  else if (update.status === 'manual') { text += ' · ' + (update.reason || 'self-update disabled'); tone = 'attention'; }
  else if (release) { text += ' · update to ' + short(release) + ' when idle'; tone = 'attention'; }
  return h('p', { class: 'small ' + (tone === 'muted' ? 'muted' : 'text-' + tone), text });
}
