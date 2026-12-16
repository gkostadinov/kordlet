// Live: every running agent as a compact streaming transcript with a mini steer box —
// a wall of terminals to watch at once. Recently finished agents are listed below.

import { h, icon, emptyState, loadingState, renderIfChanged, pill, harnessLabel, ago, plural, elapsed } from './ui.js';
import { state, on, activeJobs, projectName } from './store.js';
import { stageLabel, jobTone, jobStatusLabel } from './model.js';
import { createAgentPanel } from './agent.js';

export function mount(root, route, { setTitle }) {
  setTitle('Live');
  const panels = new Map();   // jobId → panel
  const grid = h('div', { class: 'live-wall' });
  const notice = h('div', { class: 'live-notice' });
  const recent = h('div', { class: 'live-recent' });
  const counts = h('span', { class: 'muted small' });
  root.append(h('div', { class: 'page live-page' },
    h('div', { class: 'live-toolbar' }, counts),
    notice, grid,
    h('section', { class: 'home-section' }, h('div', { class: 'section-head' }, h('h2', { text: 'Recently finished' })), recent)));

  function render() {
    const jobs = activeJobs();
    const queue = state.live.queue || state.snapshot.queue;
    counts.textContent = plural(jobs.length, 'agent') + ' running' + (queue?.queued ? ' · ' + queue.queued + ' queued' : '') + (state.snapshot.paused ? ' · dispatch paused' : '');
    renderIfChanged(notice, String(state.liveAvailable), () => state.liveAvailable === false
      ? h('div', { class: 'banner queued' }, icon('alert'), h('div', { class: 'banner-text', text: 'This controller has no live feed yet; tiles show recorded job state only.' })) : null);

    // Patch the wall: add new agents, drop finished ones, keep existing panels (and their scroll).
    const ids = new Set(jobs.map((job) => job.id));
    for (const [id, panel] of panels) if (!ids.has(id)) { panel.destroy(); panel.el.remove(); panels.delete(id); }
    for (const job of jobs) {
      if (panels.has(job.id)) continue;
      const panel = createAgentPanel(job.id, { compact: true, showTask: true });
      panels.set(job.id, panel);
      grid.append(panel.el);
    }
    grid.classList.toggle('single', jobs.length === 1);
    if (!jobs.length) {
      if (!grid.querySelector('.empty')) grid.replaceChildren(state.liveAvailable === null && !state.boardLoaded ? loadingState('Connecting to agents…')
        : emptyState('No agents running', 'Start a task from Home and its agents will stream here.', h('a', { class: 'btn primary', href: '#/home', text: 'Go to Home' })));
    } else grid.querySelector('.empty')?.remove();

    const finished = state.live.recent.filter((job) => !state.project || job.project === state.project);
    renderIfChanged(recent, JSON.stringify(finished.map((job) => [job.id, job.status])), () => finished.length
      ? h('ul', { class: 'rows' }, finished.map((job) => h('li', null, h('a', { class: 'row link-row', href: job.card_id ? '#/task/' + encodeURIComponent(job.card_id) + '?job=' + encodeURIComponent(job.id) : '#/live', data: { navItem: '' } },
        pill(jobTone(job.status), jobStatusLabel(job.status)),
        h('div', { class: 'row-main' }, h('strong', { text: job.task_title }), h('span', { class: 'muted small', text: [stageLabel(job.stage), job.title !== stageLabel(job.stage) ? job.title : '', harnessLabel(job.harness), job.machine, projectName(job.project)].filter(Boolean).join(' · ') })),
        job.started_at ? elapsed(job.started_at, job.finished_at || job.started_at, 'elapsed mono small') : null,
        ago(job.finished_at, 'ago small')))))
      : h('p', { class: 'muted small', text: 'Agents that finish in the next hours are listed here.' }));
  }
  const offs = [on('live', render), on('board', render)];
  render();
  return {
    update() { render(); return true; },
    destroy() { for (const off of offs) off(); for (const panel of panels.values()) panel.destroy(); },
  };
}
