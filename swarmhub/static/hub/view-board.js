// Board: Brainstorming → To do → Plan → Implement → Test → Review → Done.
// Drag a card to request a move; the server decides and the board re-renders from its answer.

import { h, icon, loadingState, errorState, pill, chip, ago, renderIfChanged, toast } from './ui.js';
import { state, on, visibleCards, visibleDrafts, projectName } from './store.js';
import { LANES, draftState, laneLabel } from './model.js';
import { taskCard, bindTickers } from './cards.js';
import { moveCard } from './actions.js';

const DONE_LIMIT = 8;

function matches(card, query) {
  if (!query) return true;
  const haystack = [card.title, card.description, projectName(card.project), card.assignee?.harness, card.status, card.summary].join(' ').toLowerCase();
  return query.split(/\s+/).every((word) => haystack.includes(word));
}

export function mount(root, route, { setTitle }) {
  setTitle('Board', state.project ? [{ label: projectName(state.project) }] : []);
  const cleanups = [];
  let query = route.params.get('q') || '';
  let doneExpanded = false;
  let dragging = null;

  const search = h('input', { class: 'input sm board-search', type: 'search', placeholder: 'Filter tasks…', 'aria-label': 'Filter tasks', value: query });
  const summary = h('span', { class: 'muted small' });
  const lanesEl = h('div', { class: 'board', role: 'list' });
  const page = h('div', { class: 'page board-page' },
    h('div', { class: 'board-toolbar' }, h('label', { class: 'search-field' }, icon('search'), search), summary),
    lanesEl);
  root.append(page);
  search.addEventListener('input', () => { query = search.value.trim().toLowerCase(); render(); });
  search.addEventListener('keydown', (event) => { if (event.key === 'Escape') { search.value = ''; query = ''; render(); search.blur(); } });

  function laneColumn(id, label, items, { footer = null, count = items.length } = {}) {
    const list = h('div', { class: 'lane-list', data: { lane: id } }, items.length ? items : h('p', { class: 'lane-empty muted small', text: id === 'brainstorm' ? 'No open brainstorms' : 'Nothing here' }));
    const column = h('section', { class: 'lane', role: 'listitem', 'aria-label': label, data: { lane: id } },
      h('header', { class: 'lane-head' }, h('h2', { text: label }), h('span', { class: 'count', text: String(count) })),
      list, footer);
    if (id !== 'brainstorm') {
      column.addEventListener('dragover', (event) => {
        if (!dragging) return;
        const allowed = (dragging.available_transitions || []).includes(id);
        event.preventDefault();
        event.dataTransfer.dropEffect = allowed ? 'move' : 'none';
        column.classList.toggle('drop-ok', allowed); column.classList.toggle('drop-no', !allowed);
      });
      column.addEventListener('dragleave', (event) => { if (!column.contains(event.relatedTarget)) column.classList.remove('drop-ok', 'drop-no'); });
      column.addEventListener('drop', async (event) => {
        event.preventDefault();
        column.classList.remove('drop-ok', 'drop-no');
        const card = dragging; dragging = null;
        if (!card || card.lane === id && !(card.available_transitions || []).includes(id)) return;
        if (!(card.available_transitions || []).includes(id)) {
          toast(card.transition_blocked?.[id] || card.mutation_blocked || laneLabel(id) + ' is not available for this task right now.', 'warn');
          return;
        }
        column.classList.add('busy');
        await moveCard(card, id);   // server-authoritative; the board re-renders from the returned card
        column.classList.remove('busy');
      });
    }
    return column;
  }

  function draftCard(draft) {
    const status = draftState(draft);
    return h('a', { class: 'task-card draft tone-' + status.tone, href: '#/brainstorms/' + encodeURIComponent(draft.id), data: { navItem: '' } },
      h('div', { class: 'task-card-top' }, pill(status.tone, status.label)),
      h('div', { class: 'task-card-title', text: draft.title }),
      h('div', { class: 'task-card-meta' }, !state.project ? chip(projectName(draft.project), 'project') : null,
        draft.task_count ? chip(draft.task_count + ' tasks', 'muted') : null, h('span', { class: 'spacer' }), ago(draft.updated_at, 'ago small')));
  }

  function render() {
    setTitle('Board', state.project ? [{ label: projectName(state.project) }] : []);
    if (!state.boardLoaded) {
      renderIfChanged(lanesEl, 'loading:' + !!state.boardError, () => state.boardError ? errorState(state.boardError) : loadingState('Loading board…'));
      return;
    }
    const cards = visibleCards().filter((card) => !card.deleted_at && matches(card, query));
    const drafts = visibleDrafts().filter((draft) => !query || draft.title.toLowerCase().includes(query));
    summary.textContent = cards.length + ' task' + (cards.length === 1 ? '' : 's') + (query ? ' match' : '');
    const sig = JSON.stringify([query, doneExpanded, state.project, state.live.workers.map((w) => w.id + ':' + w.machine), cards.map((card) => [card.id, card.updated_at, card.status, card.lane, (card.active_jobs || []).map((job) => job.id + job.status), card.pending_approvals?.length]),
      drafts.map((draft) => [draft.id, draft.status, draft.updated_at])]);
    if (lanesEl.dataset.sig === sig) return;
    lanesEl.dataset.sig = sig;
    const scroll = lanesEl.scrollLeft;
    const columns = [laneColumn('brainstorm', 'Brainstorming', drafts.map(draftCard))];
    for (const lane of LANES) {
      let items = cards.filter((card) => card.lane === lane.id);
      items.sort((a, b) => String(b.completion?.completed_at || b.external_reported_at || b.updated_at).localeCompare(String(a.completion?.completed_at || a.external_reported_at || a.updated_at)));
      let footer = null;
      const total = items.length;
      if (lane.id === 'done' && items.length > DONE_LIMIT && !doneExpanded && !query) {
        footer = h('button', { class: 'link-btn lane-more', type: 'button', text: 'Show ' + (items.length - DONE_LIMIT) + ' more', on: { click: () => { doneExpanded = true; render(); } } });
        items = items.slice(0, DONE_LIMIT);
      }
      const nodes = items.map((card) => {
        const node = taskCard(card, { draggable: !card.read_only && !card.deleted_at });
        node.addEventListener('dragstart', (event) => {
          dragging = card;
          event.dataTransfer.effectAllowed = 'move';
          event.dataTransfer.setData('text/plain', card.id);
          node.classList.add('dragging');
          lanesEl.classList.add('is-dragging');
          for (const column of lanesEl.querySelectorAll('.lane')) column.classList.toggle('drop-target', (card.available_transitions || []).includes(column.dataset.lane));
        });
        node.addEventListener('dragend', () => {
          dragging = null; node.classList.remove('dragging'); lanesEl.classList.remove('is-dragging');
          for (const column of lanesEl.querySelectorAll('.lane')) column.classList.remove('drop-target', 'drop-ok', 'drop-no');
        });
        return node;
      });
      columns.push(laneColumn(lane.id, lane.label, nodes, { footer, count: total }));
    }
    lanesEl.replaceChildren(...columns);
    lanesEl.scrollLeft = scroll;
  }

  cleanups.push(on('board', render), on('live', render), bindTickers(lanesEl));
  render();

  return {
    update() { setTitle('Board', state.project ? [{ label: projectName(state.project) }] : []); render(); return true; },
    destroy() { for (const off of cleanups) off(); },
  };
}

