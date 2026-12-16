// ⌘K command palette: jump to any task or brainstorm by title, switch views, run actions.

import { h, icon, statusDot } from './ui.js';
import { state, projectName, setProject } from './store.js';
import { cardState, draftState, laneLabel } from './model.js';
import { setPaused } from './actions.js';
import { openComposerDialog } from './composer.js';

/** Subsequence match score; higher is better, -1 means no match. */
function score(query, text) {
  if (!query) return 0;
  const haystack = text.toLowerCase();
  const direct = haystack.indexOf(query);
  if (direct >= 0) return 1000 - direct - (haystack.length - query.length) * 0.1 + (direct === 0 || haystack[direct - 1] === ' ' ? 200 : 0);
  let position = 0, gaps = 0;
  for (const char of query) {
    const found = haystack.indexOf(char, position);
    if (found < 0) return -1;
    gaps += found - position;
    position = found + 1;
  }
  if (gaps > query.length * 3 + 2) return -1;   // scattered letters are noise, not a match
  return 300 - gaps;
}

function commands() {
  const go = (hash) => () => { location.hash = hash; };
  const views = [
    ['Home', 'home', '#/home', 'g h'], ['Board', 'board', '#/board', 'g b'], ['Live agents', 'live', '#/live', 'g l'],
    ['Brainstorms', 'brainstorm', '#/brainstorms', 'g s'], ['Machines & usage', 'machines', '#/machines', 'g m'],
    ['Projects', 'settings', '#/settings/projects', ''], ['Sign-in & devices', 'user', '#/settings/access', ''], ['Trash', 'trash', '#/trash', ''],
  ].map(([label, iconName, hash, keys]) => ({ group: 'Go to', label, icon: iconName, keys, run: go(hash) }));
  const actions = [
    { group: 'Actions', label: 'New task', icon: 'plus', keys: 'N', run: () => openComposerDialog('auto') },
    { group: 'Actions', label: 'Add to To do', icon: 'todo', run: () => openComposerDialog('todo') },
    { group: 'Actions', label: 'Brainstorm an idea', icon: 'brainstorm', run: () => openComposerDialog('brainstorm') },
    { group: 'Actions', label: 'Ask the hub', icon: 'answer', run: () => openComposerDialog('ask') },
    { group: 'Actions', label: state.snapshot.paused ? 'Resume dispatch' : 'Pause dispatch', icon: state.snapshot.paused ? 'play' : 'pause', run: () => setPaused(!state.snapshot.paused) },
    { group: 'Actions', label: 'Toggle light / dark theme', icon: 'moon', run: () => window.dispatchEvent(new CustomEvent('kordlet:toggle-theme')) },
    { group: 'Actions', label: 'Add a project', icon: 'plus', run: go('#/settings/projects/new') },
  ];
  const tasks = [...state.cards.values()].filter((card) => !card.deleted_at).map((card) => {
    const status = cardState(card);
    return { group: 'Tasks', label: card.title, detail: [laneLabel(card.lane), status.label, projectName(card.project)].filter(Boolean).join(' · '), tone: status.tone,
      run: go('#/task/' + encodeURIComponent(card.id)) };
  });
  const drafts = state.brainstorms.map((draft) => ({ group: 'Brainstorms', label: draft.title, detail: draftState(draft).label + ' · ' + projectName(draft.project), tone: draftState(draft).tone,
    run: go('#/brainstorms/' + encodeURIComponent(draft.id)) }));
  const projects = state.projects.map((project) => ({ group: 'Projects', label: 'Switch to ' + (project.name || project.id), icon: 'board',
    run: () => setProject(project.id) }));
  return [...actions, ...views, ...tasks, ...drafts, ...projects];
}

let open = null;
export function openPalette(initial = '') {
  if (open) { open.input.focus(); return; }
  const input = h('input', { class: 'palette-input', type: 'text', placeholder: 'Search tasks, views and actions…', 'aria-label': 'Command', autocomplete: 'off', spellcheck: 'false', role: 'combobox', 'aria-expanded': 'true', 'aria-controls': 'palette-list', value: initial });
  const list = h('ul', { class: 'palette-list', id: 'palette-list', role: 'listbox' });
  const dialog = h('dialog', { class: 'palette', 'aria-label': 'Command palette' }, h('div', { class: 'palette-head' }, icon('search'), input), list,
    h('div', { class: 'palette-foot muted small' }, h('span', null, h('kbd', { text: '↑↓' }), ' move'), h('span', null, h('kbd', { text: '↵' }), ' open'), h('span', null, h('kbd', { text: 'esc' }), ' close')));
  const all = commands();
  let results = [], index = 0;

  const close = () => { dialog.close(); };
  dialog.addEventListener('close', () => { dialog.remove(); open = null; });
  dialog.addEventListener('click', (event) => { if (event.target === dialog) close(); });

  function render() {
    const query = input.value.trim().toLowerCase();
    results = all.map((item) => ({ item, s: score(query, item.label + ' ' + (item.detail || '')) }))
      .filter((entry) => entry.s >= 0)
      .sort((a, b) => (query ? b.s - a.s : 0))
      .slice(0, query ? 40 : 18)
      .map((entry) => entry.item);
    if (!query) results = results.filter((item) => item.group !== 'Projects');
    index = Math.min(index, Math.max(0, results.length - 1));
    let group = null;
    const rows = [];
    results.forEach((item, i) => {
      if (item.group !== group) { group = item.group; rows.push(h('li', { class: 'palette-group', role: 'presentation', text: group })); }
      const row = h('li', { class: 'palette-item' + (i === index ? ' active' : ''), role: 'option', 'aria-selected': String(i === index), id: 'palette-' + i },
        item.tone ? statusDot(item.tone) : icon(item.icon || 'right'),
        h('span', { class: 'palette-label', text: item.label }),
        item.detail ? h('span', { class: 'palette-detail', text: item.detail }) : null,
        item.keys ? h('kbd', { text: item.keys }) : null);
      row.addEventListener('mousemove', () => { if (index !== i) { index = i; render(); } });
      row.addEventListener('click', () => choose(i));
      rows.push(row);
    });
    if (!results.length) rows.push(h('li', { class: 'palette-empty muted', text: 'No matches' }));
    list.replaceChildren(...rows);
    input.setAttribute('aria-activedescendant', results.length ? 'palette-' + index : '');
    list.querySelector('.active')?.scrollIntoView({ block: 'nearest' });
  }
  function choose(i) {
    const item = results[i];
    if (!item) return;
    close();
    item.run();
  }
  input.addEventListener('input', () => { index = 0; render(); });
  input.addEventListener('keydown', (event) => {
    if (event.key === 'ArrowDown') { event.preventDefault(); index = Math.min(results.length - 1, index + 1); render(); }
    else if (event.key === 'ArrowUp') { event.preventDefault(); index = Math.max(0, index - 1); render(); }
    else if (event.key === 'Enter') { event.preventDefault(); choose(index); }
  });
  document.body.append(dialog);
  dialog.showModal();
  open = { dialog, input };
  render();
  input.focus();
}
