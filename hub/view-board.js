// Board: Brainstorming → To do → Plan → Implement → Test → Review → Done.
// Drag a card to request a move; the server decides and the board re-renders from its answer.

import { h, icon, loadingState, errorState, pill, chip, ago, renderIfChanged, toast, withMenu, isTyping, fill } from './ui.js';
import { state, on, visibleCards, visibleDrafts, projectName } from './store.js';
import { LANES, draftState, laneLabel, draftAttention } from './model.js';
import { taskCard, bindTickers } from './cards.js';
import { moveCard } from './actions.js';
import { renderAttention } from './attention.js';
import { draftMenuItems } from './menus.js';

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
  const prev = h('button', { class: 'board-arrow left', type: 'button', 'aria-label': 'Scroll to earlier lanes', hidden: true }, icon('left'));
  const nextBtn = h('button', { class: 'board-arrow right', type: 'button', 'aria-label': 'Scroll to later lanes', hidden: true }, icon('right'));
  const page = h('div', { class: 'page board-page' },
    h('div', { class: 'board-toolbar' }, h('label', { class: 'search-field' }, icon('search'), search), summary,
      h('span', { class: 'spacer' }), h('span', { class: 'muted small board-hint', text: 'Scroll, drag empty space or use ← → to move between lanes' })),
    h('div', { class: 'board-wrap' }, lanesEl, prev, nextBtn));
  root.append(page);

  // ---------------------------------------------------------------- horizontal navigation
  const laneStep = () => { const lane = lanesEl.querySelector('.lane'); return lane ? lane.getBoundingClientRect().width + 12 : 300; };
  const updateArrows = () => {
    const max = lanesEl.scrollWidth - lanesEl.clientWidth;
    prev.hidden = lanesEl.scrollLeft <= 2;
    nextBtn.hidden = max <= 2 || lanesEl.scrollLeft >= max - 2;
  };
  lanesEl.addEventListener('scroll', updateArrows, { passive: true });
  const resizeObserver = new ResizeObserver(updateArrows);
  resizeObserver.observe(lanesEl);
  prev.addEventListener('click', () => lanesEl.scrollBy({ left: -laneStep(), behavior: 'smooth' }));
  nextBtn.addEventListener('click', () => lanesEl.scrollBy({ left: laneStep(), behavior: 'smooth' }));
  // A vertical wheel scrolls the board sideways over lane headers and gaps, or when the lane under
  // the pointer cannot scroll further that way. Horizontal trackpad gestures stay native.
  lanesEl.addEventListener('wheel', (event) => {
    if (event.ctrlKey || !event.deltaY || Math.abs(event.deltaX) >= Math.abs(event.deltaY)) return;
    if (lanesEl.scrollWidth <= lanesEl.clientWidth) return;
    const list = event.target.closest('.lane-list');
    if (list) {
      const canScroll = event.deltaY > 0 ? list.scrollTop + list.clientHeight < list.scrollHeight - 1 : list.scrollTop > 0;
      if (canScroll) return;
    }
    const amount = event.deltaMode === 1 ? event.deltaY * 32 : event.deltaMode === 2 ? event.deltaY * lanesEl.clientWidth : event.deltaY;
    const before = lanesEl.scrollLeft;
    lanesEl.scrollLeft += amount;
    if (lanesEl.scrollLeft !== before) event.preventDefault();
  }, { passive: false });
  // Click-and-drag on empty board space pans (cards keep their own drag-and-drop).
  lanesEl.addEventListener('pointerdown', (event) => {
    if (event.button !== 0 || event.pointerType !== 'mouse' || event.target.closest('.task-card, button, a, input, select, textarea')) return;
    const startX = event.clientX, startLeft = lanesEl.scrollLeft;
    let panning = false;
    const move = (moveEvent) => {
      const dx = moveEvent.clientX - startX;
      if (!panning && Math.abs(dx) > 4) { panning = true; lanesEl.classList.add('panning'); }
      if (panning) { lanesEl.scrollLeft = startLeft - dx; moveEvent.preventDefault(); }
    };
    const up = () => { window.removeEventListener('pointermove', move); window.removeEventListener('pointerup', up); lanesEl.classList.remove('panning'); };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  });
  // ←/→ move between lanes: focus the card at the same position in the next lane, or scroll a lane.
  const onKey = (event) => {
    if (!['ArrowLeft', 'ArrowRight'].includes(event.key) || event.metaKey || event.ctrlKey || event.altKey || isTyping(event.target) || document.querySelector('dialog[open], .menu-pop')) return;
    const direction = event.key === 'ArrowRight' ? 1 : -1;
    const lanes = [...lanesEl.querySelectorAll('.lane')];
    const current = document.activeElement?.closest?.('.lane');
    if (current && lanesEl.contains(current)) {
      const cardsIn = (lane) => [...lane.querySelectorAll('.task-card [data-nav-item]')];
      const index = cardsIn(current).indexOf(document.activeElement);
      let target = lanes[lanes.indexOf(current) + direction];
      while (target && !cardsIn(target).length) target = lanes[lanes.indexOf(target) + direction];
      if (!target) return;
      event.preventDefault();
      const list = cardsIn(target);
      const card = list[Math.min(Math.max(index, 0), list.length - 1)];
      card.focus({ preventScroll: true });
      card.closest('.lane').scrollIntoView({ inline: 'nearest', block: 'nearest', behavior: 'smooth' });
      card.scrollIntoView({ block: 'nearest' });
      return;
    }
    event.preventDefault();
    lanesEl.scrollBy({ left: direction * laneStep(), behavior: 'smooth' });
  };
  document.addEventListener('keydown', onKey);
  cleanups.push(() => { document.removeEventListener('keydown', onKey); resizeObserver.disconnect(); });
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

  function draftCard(thin) {
    const draft = state.drafts.get(thin.id)?.data || thin;
    const status = draftState(draft);
    const attention = draftAttention(draft);
    const node = h('div', { class: 'task-card draft tone-' + status.tone + (attention && attention.level !== 'info' ? ' has-attention' : '') });
    fill(node, 
      h('div', { class: 'task-card-top' }, pill(status.tone, status.label), withMenu(node, () => draftMenuItems(draft))),
      h('a', { class: 'task-card-title stretched', href: '#/brainstorms/' + encodeURIComponent(draft.id), data: { navItem: '' }, text: draft.title }),
      attention && attention.level !== 'info' ? renderAttention(attention, { draft }, { variant: 'badge' }) : null,
      h('div', { class: 'task-card-meta' }, !state.project ? chip(projectName(draft.project), 'project') : null,
        thin.task_count ? chip(thin.task_count + ' tasks', 'muted') : null, h('span', { class: 'spacer' }), ago(draft.updated_at, 'ago small')));
    return node;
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
    const sig = JSON.stringify([query, doneExpanded, state.project, state.live.workers.map((w) => w.id + ':' + w.machine), cards.map((card) => [card.id, card.updated_at, card.status, card.lane, (card.active_jobs || []).map((job) => job.id + job.status), card.pending_approvals?.length, card.attention?.title, card.attention?.actions?.length]),
      drafts.map((draft) => [draft.id, draft.status, draft.updated_at, draft.title, state.drafts.get(draft.id)?.data?.attention?.title])]);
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
    requestAnimationFrame(updateArrows);
  }

  cleanups.push(on('board', render), on('live', render), bindTickers(lanesEl));
  render();

  return {
    update() { setTitle('Board', state.project ? [{ label: projectName(state.project) }] : []); render(); return true; },
    destroy() { for (const off of cleanups) off(); },
  };
}

