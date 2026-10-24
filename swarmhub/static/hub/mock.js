// Dev-only demo data (load the app with ?demo=1; add &poll=1 to force the no-stream polling fallback). Adds three synthetic tasks with running
// agents on top of the real controller data and streams realistic transcripts, steering
// acknowledgements and a pending production approval, so the live UI can be checked without
// connected workers. Nothing here is sent to the controller.

import { rawApi, ApiError } from './api.js';
import { applyTranscript, applyLive, loadRun, loadBoard, state } from './store.js';

const now = () => Date.now() / 1000;
const iso = (seconds) => new Date(seconds * 1000).toISOString();
const T0 = now();
let seq = 9_000_000;
let project = null;

const SESSION = { claude: '7f3c9a2e-41d8-4b9e-a3f1-2c6d8e0b5a17', codex: '019a3c5e-7b21-7d40-9c55-3f8e2a6b1d09', review: '019a3c61-2e4f-7a18-b0c2-91d7f4e3a6c8' };
const JOBS = {
  'job-demo-impl-1': { id: 'job-demo-impl-1', run_id: 'run-demo-csv', card_id: 'card-demo-csv', stage: 'implement', title: 'Export service and column mapping', harness: 'claude', worker_id: 'macbook-worker', machine: 'macbook', started_at: iso(T0 - 252), session_id: SESSION.claude },
  'job-demo-impl-2': { id: 'job-demo-impl-2', run_id: 'run-demo-csv', card_id: 'card-demo-csv', stage: 'implement', title: 'Toolbar export button', harness: 'codex', worker_id: 'ubuntu-worker', machine: 'ubuntu-vm', started_at: iso(T0 - 188), session_id: SESSION.codex },
  'job-demo-test': { id: 'job-demo-test', run_id: 'run-demo-flaky', card_id: 'card-demo-flaky', stage: 'test', title: 'Test', harness: null, worker_id: 'windows-worker', machine: 'trinitypc-win', started_at: iso(T0 - 61), session_id: null },
};
const entries = new Map(Object.keys(JOBS).map((id) => [id, new Map()]));
const steers = new Map(Object.keys(JOBS).map((id) => [id, []]));
const finished = new Set();
const approvals = [{ id: 'approval-demo-prod', environment: 'production', head: '9f2c4e1a7b3d5f60e8c2a1b4d6f8e0c2a4b6d8f0', status: 'pending', created_at: iso(T0 - 900) }];
const deployments = [{ environment: 'staging', head: '9f2c4e1a7b3d5f60e8c2a1b4d6f8e0c2a4b6d8f0', status: 'healthy', health: { ok: true }, completed_at: iso(T0 - 960) }];
const extraMessages = { 'run-demo-csv': [], 'run-demo-flaky': [], 'run-demo-onboard': [] };

function emit(jobId, entry) {
  const job = JOBS[jobId];
  const value = { ts: now(), turn: 0, ...entry, seq: ++seq, job_id: jobId, run_id: job.run_id, worker_id: job.worker_id, updated_at: iso(now()) };
  const map = entries.get(jobId);
  map.set(value.id, { ...(map.get(value.id) || {}), ...value });
  applyTranscript([map.get(value.id)]);
  return value;
}
const update = (jobId, id, fields) => emit(jobId, { ...entries.get(jobId).get(id), ...fields });

// ---------------------------------------------------------------- scripted sessions
const FILE = `<script lang="ts">
  import { exportCsv } from './export';
  import type { JobRow } from './types';
  export let rows: JobRow[] = [];
  export let filter: (row: JobRow) => boolean = () => true;
  $: visible = rows.filter(filter);
</script>

<table class="jobs">
  <thead><tr>{#each columns as column}<th>{column.label}</th>{/each}</tr></thead>
  <tbody>{#each visible as row (row.id)}<tr>…</tr>{/each}</tbody>
</table>`;

const claudeScript = [
  [0, (j) => emit(j, { id: 'init-0', kind: 'system', text: 'Claude Code · claude-opus-4 · session ' + SESSION.claude.slice(0, 8) + ' · /work/acme (worktree)' })],
  [600, (j) => emit(j, { id: 'r1', kind: 'reasoning', text: 'The task wants CSV export that respects the current filters. I should find where the jobs table keeps its filter state, then add a pure export function so it is easy to test, and only then wire the UI.' })],
  [900, (j) => emit(j, { id: 'm1', kind: 'message', text: 'I’ll start by finding how the jobs table is rendered and where its **filter state** lives, then add a small, testable `exportCsv()` helper.' })],
  [700, (j) => emit(j, { id: 'todo', kind: 'todo', items: [{ text: 'Find the jobs table and its filter state', done: false }, { text: 'Add exportCsv() with column mapping', done: false }, { text: 'Cover quoting and filtering with tests', done: false }, { text: 'Run the jobs test suite', done: false }] })],
  [500, (j) => emit(j, { id: 't1', kind: 'tool', status: 'running', tool: { name: 'Grep', title: 'JobsTable', input: '{"pattern":"JobsTable","path":"apps/desktop/src"}' } })],
  [900, (j) => update(j, 't1', { status: 'ok', output: 'apps/desktop/src/lib/jobs/JobsTable.svelte\napps/desktop/src/lib/routes/jobs/+page.svelte:14:  import JobsTable from \'$lib/jobs/JobsTable.svelte\';' })],
  [500, (j) => emit(j, { id: 't2', kind: 'tool', status: 'running', tool: { name: 'Read', title: 'apps/desktop/src/lib/jobs/JobsTable.svelte', input: '{"file_path":"apps/desktop/src/lib/jobs/JobsTable.svelte"}' } })],
  [700, (j) => update(j, 't2', { status: 'ok', output: FILE })],
  [400, (j) => update(j, 'todo', { items: [{ text: 'Find the jobs table and its filter state', done: true }, { text: 'Add exportCsv() with column mapping', done: false }, { text: 'Cover quoting and filtering with tests', done: false }, { text: 'Run the jobs test suite', done: false }] })],
  [800, (j) => emit(j, { id: 'm2', kind: 'message', text: 'The table filters `rows` reactively, so the export can take the already-filtered `visible` rows. Adding the helper now.' })],
  [700, (j) => emit(j, { id: 't3', kind: 'tool', status: 'running', tool: { name: 'Write', title: 'apps/desktop/src/lib/jobs/export.ts', input: JSON.stringify({ file_path: 'apps/desktop/src/lib/jobs/export.ts', content: 'export function exportCsv(rows, columns) { … }' }) }, files: [{ path: 'apps/desktop/src/lib/jobs/export.ts', change: 'add' }] })],
  [600, (j) => update(j, 't3', { status: 'ok', output: 'File created successfully.' })],
  [600, (j) => emit(j, { id: 't4', kind: 'tool', status: 'running', tool: { name: 'Edit', title: 'apps/desktop/src/lib/jobs/JobsTable.svelte', input: JSON.stringify({ file_path: 'apps/desktop/src/lib/jobs/JobsTable.svelte', old_string: "  $: visible = rows.filter(filter);", new_string: "  $: visible = rows.filter(filter);\n  export const toCsv = () => exportCsv(visible, columns);" }) }, files: [{ path: 'apps/desktop/src/lib/jobs/JobsTable.svelte', change: 'update' }] })],
  [500, (j) => update(j, 't4', { status: 'ok', output: 'Edited 1 location.' })],
  [400, (j) => update(j, 'todo', { items: [{ text: 'Find the jobs table and its filter state', done: true }, { text: 'Add exportCsv() with column mapping', done: true }, { text: 'Cover quoting and filtering with tests', done: false }, { text: 'Run the jobs test suite', done: false }] })],
  [700, (j) => emit(j, { id: 't5', kind: 'tool', status: 'running', tool: { name: 'Write', title: 'apps/desktop/src/lib/jobs/export.test.ts', input: '{"file_path":"apps/desktop/src/lib/jobs/export.test.ts"}' }, files: [{ path: 'apps/desktop/src/lib/jobs/export.test.ts', change: 'add' }] })],
  [500, (j) => update(j, 't5', { status: 'ok', output: 'File created successfully.' })],
  [600, (j) => emit(j, { id: 't6', kind: 'tool', status: 'running', tool: { name: 'Bash', title: 'npm --prefix apps/desktop test -- src/lib/jobs', input: '{"command":"npm --prefix apps/desktop test -- src/lib/jobs","description":"Run jobs tests"}' } })],
  [1600, (j) => update(j, 't6', { output: '> desktop@1.7.0 test\n> vitest run src/lib/jobs\n\n ✓ src/lib/jobs/filter.test.ts (6 tests) 41ms' })],
  [1400, (j) => update(j, 't6', { status: 'error', exit_code: 1, output: '> desktop@1.7.0 test\n> vitest run src/lib/jobs\n\n ✓ src/lib/jobs/filter.test.ts (6 tests) 41ms\n ❯ src/lib/jobs/export.test.ts (4 tests | 1 failed) 12ms\n   × uses column labels as the header row\n     → expected "id,status,started" to be "ID,Status,Started"\n\n Test Files  1 failed | 1 passed (2)\n      Tests  1 failed | 9 passed (10)' })],
  [900, (j) => emit(j, { id: 'm3', kind: 'message', text: 'One test fails: the header row uses column **keys** instead of the display **labels**. Fixing the mapping.' })],
  [700, (j) => emit(j, { id: 't7', kind: 'tool', status: 'running', tool: { name: 'Edit', title: 'apps/desktop/src/lib/jobs/export.ts', input: JSON.stringify({ file_path: 'apps/desktop/src/lib/jobs/export.ts', old_string: '  const header = columns.map((c) => c.key);', new_string: '  const header = columns.map((c) => quote(c.label));' }) }, files: [{ path: 'apps/desktop/src/lib/jobs/export.ts', change: 'update' }] })],
  [500, (j) => update(j, 't7', { status: 'ok', output: 'Edited 1 location.' })],
  [600, (j) => emit(j, { id: 't8', kind: 'tool', status: 'running', tool: { name: 'Bash', title: 'npm --prefix apps/desktop test -- src/lib/jobs', input: '{"command":"npm --prefix apps/desktop test -- src/lib/jobs"}' } })],
  [2200, (j) => update(j, 't8', { status: 'ok', exit_code: 0, output: ' ✓ src/lib/jobs/filter.test.ts (6 tests) 39ms\n ✓ src/lib/jobs/export.test.ts (4 tests) 11ms\n\n Test Files  2 passed (2)\n      Tests  10 passed (10)' })],
  [400, (j) => update(j, 'todo', { items: [{ text: 'Find the jobs table and its filter state', done: true }, { text: 'Add exportCsv() with column mapping', done: true }, { text: 'Cover quoting and filtering with tests', done: true }, { text: 'Run the jobs test suite', done: true }] })],
  [900, (j) => emit(j, { id: 'm4', kind: 'message', text: 'Export is in place:\n\n- `exportCsv(rows, columns)` quotes fields (commas, quotes, newlines) and uses column labels for the header.\n- `JobsTable` exposes `toCsv()` over the **filtered** rows.\n- 4 new tests; the jobs suite passes (10/10).\n\nWaiting for the toolbar button from the other agent before wiring the download.' })],
  [700, (j) => emit(j, { id: 'result-0', kind: 'result', text: '', usage: { input_tokens: 184200, output_tokens: 6120, total_cost_usd: 0.41 } })],
];

const codexScript = [
  [0, (j) => emit(j, { id: 'init-0', kind: 'system', text: 'Codex · gpt-6.1-sol (xhigh) · thread ' + SESSION.codex.slice(0, 8) })],
  [1200, (j) => emit(j, { id: 'c-r1', kind: 'reasoning', text: 'Need to locate the jobs toolbar component and see how other actions (Refresh, Filter) are rendered so the new button matches.' })],
  [900, (j) => emit(j, { id: 'c1', kind: 'tool', status: 'running', tool: { name: 'shell', title: 'rg -n "JobsToolbar" apps/desktop/src', input: '{"command":["bash","-lc","rg -n \\"JobsToolbar\\" apps/desktop/src"]}' } })],
  [800, (j) => update(j, 'c1', { status: 'ok', exit_code: 0, output: 'apps/desktop/src/lib/jobs/JobsToolbar.svelte:1:<script lang="ts">\napps/desktop/src/lib/routes/jobs/+page.svelte:15:  import JobsToolbar from \'$lib/jobs/JobsToolbar.svelte\';' })],
  [900, (j) => emit(j, { id: 'c2', kind: 'tool', status: 'running', tool: { name: 'shell', title: 'sed -n 1,80p apps/desktop/src/lib/jobs/JobsToolbar.svelte' } })],
  [600, (j) => update(j, 'c2', { status: 'ok', exit_code: 0, output: '<script lang="ts">\n  import { Button } from \'$lib/ui\';\n  export let onRefresh: () => void;\n</script>\n\n<div class="toolbar">\n  <Button icon="refresh" on:click={onRefresh}>Refresh</Button>\n</div>' })],
  [1100, (j) => emit(j, { id: 'c-m1', kind: 'message', text: 'Adding an **Export CSV** button next to Refresh, disabled while the table is empty.' })],
  [900, (j) => emit(j, { id: 'c3', kind: 'tool', status: 'running', tool: { name: 'edit', title: '' }, files: [{ path: 'apps/desktop/src/lib/jobs/JobsToolbar.svelte', change: 'update' }, { path: 'apps/desktop/src/lib/routes/jobs/+page.svelte', change: 'update' }] })],
  [700, (j) => update(j, 'c3', { status: 'ok' })],
  [900, (j) => emit(j, { id: 'c4', kind: 'tool', status: 'running', tool: { name: 'shell', title: 'npm --prefix apps/desktop run check' } })],
];
const codexTail = [
  'svelte-check found 0 errors and 0 warnings', 'Checking 1,284 files…', 'Loading svelte-check in workspace: apps/desktop',
];

const testScript = [
  [0, (j) => emit(j, { id: 'cmd-deps', kind: 'command', status: 'ok', exit_code: 0, tool: { name: 'command', title: 'npm ci --include=dev --ignore-scripts --no-audit' }, output: 'added 1184 packages in 12s' })],
  [500, (j) => emit(j, { id: 'cmd-1', kind: 'command', status: 'running', tool: { name: 'command', title: 'npm --prefix apps/desktop run check' }, output: '> desktop@1.7.0 check\n> svelte-kit sync && svelte-check --tsconfig ./tsconfig.json' })],
];

function runScript(jobId, script, onDone) {
  let index = 0;
  const step = () => {
    if (index >= script.length) { onDone?.(); return; }
    const [delay, fn] = script[index++];
    setTimeout(() => { fn(jobId); step(); }, delay * 1.6);
  };
  step();
}

/** Keep sessions alive after their script: periodic small tool calls / output lines. */
function keepAlive() {
  let n = 0;
  setInterval(() => {
    n += 1;
    // Codex job: streaming check output that finishes and starts again.
    const codex = entries.get('job-demo-impl-2').get('c4');
    if (codex) {
      const lines = (codex.output || '').split('\n').filter(Boolean);
      if (codex.status === 'running') {
        lines.push(codexTail[(n) % codexTail.length].replace('1,284', String(1200 + (n * 17) % 300)));
        update('job-demo-impl-2', 'c4', { output: lines.slice(-30).join('\n'), status: n % 7 === 0 ? 'ok' : 'running', exit_code: n % 7 === 0 ? 0 : undefined });
      } else if (n % 9 === 0) {
        update('job-demo-impl-2', 'c4', { status: 'running', output: '> desktop@1.7.0 check' });
      }
    }
    // Test job: live tail of the trusted check command.
    const test = entries.get('job-demo-test').get('cmd-1');
    if (test && test.status === 'running') {
      const out = (test.output || '').split('\n');
      out.push(n % 5 === 0 ? '' : '  ✓ src/lib/upload/' + ['retry', 'queue', 'chunk', 'resume', 'abort'][n % 5] + '.test.ts (' + (3 + n % 6) + ' tests) ' + (8 + n * 3 % 40) + 'ms');
      update('job-demo-test', 'cmd-1', { output: out.slice(-40).join('\n') });
    }
    // Claude job after its script: light ongoing activity.
    if (finished.has('job-demo-impl-1') && n % 4 === 0) {
      const id = 'k' + n;
      emit('job-demo-impl-1', { id, kind: 'tool', status: 'running', tool: { name: 'Read', title: 'apps/desktop/src/lib/jobs/' + ['types.ts', 'filter.ts', 'columns.ts'][n % 3] } });
      setTimeout(() => update('job-demo-impl-1', id, { status: 'ok', output: 'export type JobRow = { id: string; status: string; started: string };' }), 1500);
    }
  }, 2000);
}

// ---------------------------------------------------------------- records
function activeJob(id) {
  const job = JOBS[id];
  const list = [...entries.get(id).values()].sort((a, b) => a.seq - b.seq);
  const last = [...list].reverse().find((entry) => ['message', 'tool', 'command', 'todo', 'error', 'result', 'user'].includes(entry.kind)) || null;
  const steering = steers.get(id);
  return { ...job, project, task_title: card(job.card_id)?.title, status: 'running', attempt: 1, finished_at: null,
    elapsed_s: Math.round(now() - Date.parse(job.started_at) / 1000), steerable: job.stage !== 'test', pending_steer: steering.filter((s) => s.status === 'pending').length,
    steering, last, activity: last ? (last.tool?.title || last.text || '') : '', evidence_only: false,
    counts: { messages: list.filter((e) => e.kind === 'message').length, tools: list.filter((e) => e.kind === 'tool').length, edits: list.filter((e) => e.files?.length).length, errors: list.filter((e) => e.status === 'error').length },
    links: job.session_id ? { machine: job.machine, app_url: job.harness === 'claude' ? 'claude://resume?session=' + job.session_id : 'codex://threads/' + job.session_id, resume_command: job.harness === 'claude' ? 'claude --resume ' + job.session_id : 'codex resume ' + job.session_id } : { machine: job.machine } };
}

function card(id) {
  const base = { project, autopilot: true, assignee: { harness: 'claude' }, target_branch: 'main', source_context: { branch: 'main', github_repo: 'demo/acme' }, completion_action: 'merge',
    created_at: iso(T0 - 1800), updated_at: iso(now() - 5), retry: { available: false }, available_transitions: [], revision: 0, ci_autofix: true, _demo: true };
  if (id === 'card-demo-csv') return { ...base, id, title: 'Add CSV export to the jobs table', description: 'Let users export the jobs table as CSV.\n\n- Respect the current filters\n- Use the visible column labels as the header\n- Add a toolbar button', lane: 'implement', status: 'implementing', run_id: 'run-demo-csv',
    active_jobs: ['job-demo-impl-1', 'job-demo-impl-2'].map((job) => ({ id: job, stage: 'implement', status: 'running', worker_id: JOBS[job].worker_id, harness: JOBS[job].harness, started_at: JOBS[job].started_at })),
    current_stage_started_at: JOBS['job-demo-impl-1'].started_at, current_stage_dispatched_at: JOBS['job-demo-impl-1'].started_at, first_action_at: iso(T0 - 600), started_at: iso(T0 - 600), summary: 'Implementing 2 of 3 planned tasks' };
  if (id === 'card-demo-flaky') return { ...base, id, title: 'Fix flaky upload retry after network loss', assignee: { harness: 'codex' }, lane: 'test', status: 'testing', run_id: 'run-demo-flaky',
    active_jobs: [{ id: 'job-demo-test', stage: 'test', status: 'running', worker_id: 'windows-worker', harness: null, started_at: JOBS['job-demo-test'].started_at }],
    current_stage_started_at: JOBS['job-demo-test'].started_at, summary: 'Running trusted checks' };
  if (id === 'card-demo-onboard') return { ...base, id, title: 'Ship the onboarding checklist', lane: 'done', status: 'completed', run_id: 'run-demo-onboard', completion_action: 'deploy',
    active_jobs: [], completion: { action: 'merge', head: approvals[0].head, target_branch: 'main', completed_at: iso(T0 - 1000) }, summary: 'Merged into main; staging is healthy',
    deployments: [...deployments], deployment: deployments.at(-1), pending_approvals: approvals.filter((a) => a.status === 'pending') };
  return null;
}
const DEMO_CARDS = ['card-demo-csv', 'card-demo-flaky', 'card-demo-onboard'];

function runRecord(id) {
  const plan = { summary: 'Add a pure, tested CSV export helper and a toolbar button; then document it.', tasks: [
    { id: 'export', title: 'Export service and column mapping', harness: 'claude', depends_on: [], prompt: 'Add `exportCsv(rows, columns)` that respects filters and quotes fields. Cover it with tests.' },
    { id: 'toolbar', title: 'Toolbar export button', harness: 'codex', depends_on: [], prompt: 'Add an Export CSV button to `JobsToolbar` next to Refresh; disabled while empty.' },
    { id: 'docs', title: 'Document CSV export', harness: 'claude', depends_on: ['export', 'toolbar'], prompt: 'Update the user guide with the export flow.' }] };
  const job = (jobId, extra) => ({ id: jobId, run_id: id, project, cycle: 0, attempt: 1, depends_on: [], created_at: iso(T0 - 700), ...extra });
  if (id === 'run-demo-csv') return { id, card_id: 'card-demo-csv', project, idea: 'Add CSV export to the jobs table', status: 'implementing', cycle: 0, plan, target_branch: 'main', source_context: { branch: 'main' },
    created_at: iso(T0 - 1800), updated_at: iso(now()), approvals: [], deployments: [], artifacts: [],
    jobs: [job('job-demo-plan', { stage: 'plan', title: 'Plan', status: 'succeeded', harness: 'codex', worker_id: 'ubuntu-worker', machine: 'ubuntu-vm', started_at: iso(T0 - 600), completed_at: iso(T0 - 512), result: { ok: true, summary: plan.summary, session_id: SESSION.codex } }),
      ...['job-demo-impl-1', 'job-demo-impl-2'].map((jobId) => job(jobId, { stage: 'implement', title: JOBS[jobId].title, status: 'running', harness: JOBS[jobId].harness, worker_id: JOBS[jobId].worker_id, machine: JOBS[jobId].machine, started_at: JOBS[jobId].started_at, steering: steers.get(jobId) })),
      job('job-demo-docs', { stage: 'implement', title: 'Document CSV export', status: 'queued', harness: 'claude', depends_on: ['job-demo-impl-1', 'job-demo-impl-2'] }),
      job('job-demo-test-csv', { stage: 'test', title: 'Test', status: 'queued', harness: null })],
    messages: [{ id: 'msg-demo-1', run_id: id, role: 'user', text: 'Add CSV export to the jobs table. It must respect the current filters and use the visible column labels.', created_at: iso(T0 - 1800) },
      ...extraMessages[id]],
    events: [{ id: 1, run_id: id, kind: 'job.started', data: { job_id: 'job-demo-plan', stage: 'plan', machine: 'ubuntu-vm' }, created_at: iso(T0 - 600) },
      { id: 2, run_id: id, kind: 'job.succeeded', data: { job_id: 'job-demo-plan', stage: 'plan' }, created_at: iso(T0 - 512) },
      { id: 3, run_id: id, kind: 'job.started', data: { job_id: 'job-demo-impl-1', stage: 'implement', machine: 'macbook' }, created_at: JOBS['job-demo-impl-1'].started_at },
      { id: 4, run_id: id, kind: 'job.started', data: { job_id: 'job-demo-impl-2', stage: 'implement', machine: 'ubuntu-vm' }, created_at: JOBS['job-demo-impl-2'].started_at }] };
  if (id === 'run-demo-flaky') return { id, card_id: 'card-demo-flaky', project, idea: 'Fix flaky upload retry after network loss', status: 'testing', cycle: 0, created_at: iso(T0 - 2400), updated_at: iso(now()), approvals: [], deployments: [], artifacts: [],
    jobs: [job('job-demo-test', { stage: 'test', title: 'Test', status: 'running', worker_id: 'windows-worker', machine: 'trinitypc-win', started_at: JOBS['job-demo-test'].started_at })],
    messages: [{ id: 'msg-demo-2', run_id: id, role: 'user', text: 'Uploads sometimes never resume after the network drops. Fix the retry.', created_at: iso(T0 - 2400) }, ...extraMessages[id]], events: [] };
  if (id === 'run-demo-onboard') return { id, card_id: 'card-demo-onboard', project, idea: 'Ship the onboarding checklist', status: 'completed', cycle: 0, created_at: iso(T0 - 5000), updated_at: iso(now()), approvals, deployments, deployment: deployments.at(-1), artifacts: [], jobs: [],
    messages: [{ id: 'msg-demo-3', run_id: id, role: 'assistant', source: 'controller_deploy', status: approvals[0].status === 'pending' ? 'awaiting_approval' : 'answered', approval_id: approvals[0].id, in_reply_to: 'x',
      text: 'Staging is healthy on `9f2c4e1`. **Approve the production deploy?**', created_at: iso(T0 - 900) }, ...extraMessages[id]], events: [] };
  return null;
}

function liveWorkers(real) {
  const active = Object.keys(JOBS).map(activeJob);
  const byWorker = (id) => active.filter((job) => job.worker_id === id);
  const base = (real?.workers?.length ? real.workers : [{ id: 'macbook-worker', machine: 'macbook', harnesses: ['codex', 'claude'] }, { id: 'ubuntu-worker', machine: 'ubuntu-vm', harnesses: ['codex'] }, { id: 'windows-worker', machine: 'trinitypc-win', harnesses: ['codex', 'claude'] }, { id: 'macos-worker', machine: 'macos-vm', harnesses: ['codex'] }]);
  return base.map((worker) => ({ ...worker, online: worker.id !== 'macos-worker', last_seen_s: worker.id !== 'macos-worker' ? 3 : 4200, enabled: true, capacity: 1, interactive_lane: true, jobs: byWorker(worker.id) }));
}
let lastReal = null;
function augmentLive(real) {
  lastReal = real || lastReal;
  return { ...(lastReal || {}), server_time: iso(now()), workers: liveWorkers(lastReal), active: [...(lastReal?.active || []), ...Object.keys(JOBS).map(activeJob)],
    recent: lastReal?.recent || [], queue: { queued: 2, running: 3, blocked: 0 }, paused: lastReal?.paused ?? false };
}

const PROGRESS = /^(status|progress|any update|how('s| is) it going|what('s| is) happening|where are we)/i;

// ---------------------------------------------------------------- request interception
function request(path, options = {}) {
  const method = options.method || 'GET';
  const [route] = path.split('?');
  if (method === 'GET' && route === '/board') return rawApi(path, options).then((board) => {
    project = project || board.cards?.find((c) => !c.managed_externally)?.project || board.cards?.[0]?.project || 'demo';
    return { ...board, cards: [...DEMO_CARDS.map(card), ...(board.cards || [])] };
  });
  if (method === 'GET' && route === '/live') return rawApi(path, options).catch(() => null).then(augmentLive);
  const cardMatch = route.match(/^\/cards\/(card-demo-[a-z]+)(\/.*)?$/);
  if (cardMatch) return Promise.resolve(card(cardMatch[1]));
  const runMatch = route.match(/^\/runs\/(run-demo-[a-z]+)(\/.*)?$/);
  if (runMatch) {
    const [, runId, rest] = runMatch;
    if (method === 'GET' && !rest) return Promise.resolve(runRecord(runId));
    if (rest === '/messages') return Promise.resolve(fakeMessage(runId, options.body));
    if (rest?.startsWith('/approvals/')) return Promise.resolve(fakeApproval(rest.split('/')[2], options.body.decision));
    if (rest === '/cancel') return Promise.resolve({ ok: true });
  }
  const jobMatch = route.match(/^\/jobs\/(job-demo-[a-z0-9-]+)\/(transcript|steer)$/);
  if (jobMatch) {
    const [, jobId, action] = jobMatch;
    if (!JOBS[jobId]) return Promise.resolve({ job: null, entries: [], next_after: 0 });
    if (action === 'transcript') {
      const after = Number(new URLSearchParams(path.split('?')[1] || '').get('after') || 0);
      const list = [...entries.get(jobId).values()].filter((entry) => entry.seq > after).sort((a, b) => a.seq - b.seq);
      return Promise.resolve({ job: activeJob(jobId), entries: list, next_after: list.at(-1)?.seq || after });
    }
    return Promise.resolve(fakeSteer(jobId, options.body));
  }
  return undefined;
}

function fakeMessage(runId, body) {
  const at = iso(now());
  const question = { id: 'msg-demo-q' + seq++, run_id: runId, role: 'user', text: body.text, created_at: at };
  extraMessages[runId].push(question);
  if (PROGRESS.test(body.text.trim())) {
    const reply = { id: 'msg-demo-a' + seq++, run_id: runId, role: 'assistant', source: 'controller_live', in_reply_to: question.id, status: 'answered', created_at: at,
      text: '**Implementing · 2 agents working.**\n\n- Claude on macbook: *Export service* — tests pass (10/10), waiting for the toolbar.\n- Codex on ubuntu-vm: *Toolbar button* — running `npm run check`.\n\nNext: Test, then independent review.' };
    extraMessages[runId].push(reply);
    return { message: reply };
  }
  const pending = { id: 'msg-demo-p' + seq++, run_id: runId, role: 'assistant', job_id: 'job-demo-answer', in_reply_to: question.id, status: 'queued', source: 'controller', text: 'Queued for an answer agent.', created_at: at };
  extraMessages[runId].push(pending);
  setTimeout(() => {
    Object.assign(pending, { status: 'answered', source: 'agent_evidence', text: 'The export keeps the active filters because it reads the table’s `visible` rows. Column order follows the visible columns; hidden columns are skipped.', created_at: iso(now()) });
    loadRun(runId);
  }, 5000);
  return { message: pending, job: { id: 'job-demo-answer', status: 'queued' } };
}

function fakeSteer(jobId, body) {
  const item = { id: 'steer-demo-' + seq++, text: body.text, mode: body.mode, status: 'pending', created_at: iso(now()) };
  steers.get(jobId).push(item);
  extraMessages[JOBS[jobId].run_id].push({ id: 'msg-steer-' + item.id, run_id: JOBS[jobId].run_id, role: 'user', kind: 'steer', job_id: jobId, steer_id: item.id, mode: body.mode, text: body.text, created_at: item.created_at });
  emit(jobId, { id: 'steer-' + item.id, kind: 'user', steer_id: item.id, text: body.text, mode: body.mode, status: 'pending', turn: 1 });
  setTimeout(() => {
    item.status = 'applied'; item.applied_at = iso(now());
    update(jobId, 'steer-' + item.id, { status: 'applied' });
    setTimeout(() => emit(jobId, { id: 'ack-' + item.id, kind: 'message', turn: 1, text: 'Got it — ' + (body.mode === 'interrupt' ? 'stopping the current step and ' : '') + 'adjusting: “' + body.text.slice(0, 80) + '”.' }), 900);
    loadRun(JOBS[jobId].run_id);
  }, body.mode === 'interrupt' ? 1500 : 3500);
  return { steer: item, job: activeJob(jobId) };
}

function fakeApproval(id, decision) {
  const approval = approvals.find((item) => item.id === id);
  if (approval) approval.status = decision === 'approve' ? 'approved' : 'rejected';
  if (decision === 'approve') {
    deployments.push({ environment: 'production', head: approval.head, status: 'deploying', completed_at: null });
    setTimeout(() => { deployments.at(-1).status = 'healthy'; deployments.at(-1).completed_at = iso(now()); loadBoard(); loadRun('run-demo-onboard'); }, 4000);
  }
  setTimeout(() => { loadBoard(); loadRun('run-demo-onboard'); }, 50);
  return { ok: true, approval };
}

function stream(path, options, real) {
  // ?demo=1&poll=1 simulates an older controller without /stream to exercise the polling fallback.
  if (new URLSearchParams(location.search).has('poll')) return Promise.reject(new ApiError('Unknown route', 404));
  // Wrap the real stream so its live frames keep the demo agents.
  return real(path, { ...options, onFrame: (frame) => options.onFrame(frame.event === 'live' ? { ...frame, data: augmentLive(frame.data) } : frame) })
    .catch((error) => { if (error.status === 404) return new Promise(() => {}); throw error; });
}

export function install(setMock) {
  setMock({ request, stream });
  runScript('job-demo-impl-1', claudeScript, () => finished.add('job-demo-impl-1'));
  runScript('job-demo-impl-2', codexScript);
  runScript('job-demo-test', testScript);
  keepAlive();
  setInterval(() => { if (state.liveAvailable !== false) applyLive(augmentLive(null)); }, 2000);
  console.info('[kordlet] demo mode: synthetic agents are streaming');
}
