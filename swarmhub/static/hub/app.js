// Mission control entry point: auth gate, app shell (sidebar, top bar, mobile tab bar),
// hash router, keyboard shortcuts and theme.

import { h, icon, startTicker, toast, modKey, isTyping, withMenu, statusDot, fill } from './ui.js';
import { onAuthExpired, setMock } from './api.js';
import { state, on, bootstrap, setProject, visibleCards, visibleDrafts, attentionDrafts, activeJobs, resetState } from './store.js';
import { needsYou, cardState, draftState } from './model.js';
import { cardMenuItems, draftMenuItems } from './menus.js';
import { setPaused } from './actions.js';
import { ensureSignedIn, showSignIn, signOut } from './auth.js';
import { openPalette } from './palette.js';
import { openComposerDialog } from './composer.js';
import * as home from './view-home.js';
import * as task from './view-task.js';
import * as board from './view-board.js';
import * as live from './view-live.js';
import * as brainstorms from './view-brainstorms.js';
import * as machines from './view-machines.js';
import * as settings from './view-settings.js';

// ---------------------------------------------------------------- theme
const THEME_KEY = 'kordlet.hub.theme';
function storedTheme() { try { return localStorage.getItem(THEME_KEY) || 'system'; } catch { return 'system'; } }
function applyTheme(value) {
  if (value === 'light' || value === 'dark') document.documentElement.dataset.theme = value;
  else delete document.documentElement.dataset.theme;
}
function effectiveTheme() {
  const value = storedTheme();
  if (value !== 'system') return value;
  return matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}
export function toggleTheme() {
  const next = effectiveTheme() === 'dark' ? 'light' : 'dark';
  try { localStorage.setItem(THEME_KEY, next); } catch { /* ignore */ }
  applyTheme(next);
  renderThemeButton();
}
applyTheme(storedTheme());

// ---------------------------------------------------------------- routes
const VIEWS = { home, task, run: task, board, live, brainstorms, machines, settings, trash: settings };

export function parseRoute() {
  const raw = location.hash.replace(/^#\/?/, '');
  const [path, query = ''] = raw.split('?');
  const parts = path.split('/').filter(Boolean).map((part) => { try { return decodeURIComponent(part); } catch { return part; } });
  const name = parts[0] && VIEWS[parts[0]] ? parts[0] : 'home';
  return { name, parts, params: new URLSearchParams(query), raw };
}
export function navigate(hash) { if (location.hash !== hash) location.hash = hash; else route(); }

// ---------------------------------------------------------------- shell
const shell = {};
let current = null;

function navItem(id, label, iconName, hash, key) {
  const badge = h('span', { class: 'nav-badge', hidden: true });
  const link = h('a', { class: 'nav-item', href: hash, data: { nav: id }, title: label + (key ? ' (g ' + key + ')' : '') }, icon(iconName), h('span', { class: 'nav-label', text: label }), badge);
  return { link, badge };
}

function buildShell() {
  const nav = {
    home: navItem('home', 'Home', 'home', '#/home', 'h'),
    board: navItem('board', 'Board', 'board', '#/board', 'b'),
    live: navItem('live', 'Live', 'live', '#/live', 'l'),
    brainstorms: navItem('brainstorms', 'Brainstorms', 'brainstorm', '#/brainstorms', 's'),
    machines: navItem('machines', 'Machines', 'machines', '#/machines', 'm'),
  };
  const settingsNav = {
    projects: navItem('settings', 'Projects', 'settings', '#/settings/projects'),
    access: navItem('access', 'Sign-in & devices', 'user', '#/settings/access'),
    trash: navItem('trash', 'Trash', 'trash', '#/trash'),
  };
  shell.nav = nav; shell.settingsNav = settingsNav;
  shell.project = h('select', { class: 'project-select', 'aria-label': 'Project' });
  shell.project.addEventListener('change', () => setProject(shell.project.value));
  shell.pause = h('button', { class: 'side-btn', type: 'button' });
  shell.pause.addEventListener('click', async () => {
    shell.pause.disabled = true;
    await setPaused(!state.snapshot.paused);
    shell.pause.disabled = false;
  });
  shell.theme = h('button', { class: 'side-btn', type: 'button', on: { click: toggleTheme } });
  shell.conn = h('div', { class: 'conn', role: 'status', 'aria-live': 'polite' });
  shell.signout = h('button', { class: 'side-btn', type: 'button', on: { click: () => signOut() } }, icon('logout'), h('span', { text: 'Sign out' }));
  const collapse = h('button', { class: 'icon-btn sm collapse-btn', type: 'button', 'aria-label': 'Collapse sidebar', title: 'Collapse sidebar', on: { click: () => toggleSidebar() } }, icon('sidebar'));
  shell.sidebar = h('aside', { class: 'sidebar', id: 'sidebar', 'aria-label': 'Navigation' },
    h('div', { class: 'brand' },
      h('a', { class: 'brand-link', href: '#/home', 'aria-label': 'Kordlet home' }, h('img', { src: '/icon.svg', alt: '', width: 22, height: 22 }), h('span', { class: 'brand-name', text: 'Kordlet' })),
      collapse),
    h('label', { class: 'project-switch' }, h('span', { class: 'sr-only', text: 'Project' }), shell.project, icon('down', 'select-chevron')),
    h('button', { class: 'btn primary new-task-side', type: 'button', on: { click: () => openComposerDialog() } }, icon('plus'), h('span', { text: 'New task' }), h('kbd', { text: 'N' })),
    h('nav', { class: 'nav', 'aria-label': 'Views' }, Object.values(nav).map((item) => item.link)),
    shell.recent = h('div', { class: 'side-section recent', 'aria-label': 'Recently opened' }),
    h('div', { class: 'side-spacer' }),
    h('div', { class: 'side-section' }, h('p', { class: 'side-label', text: 'Settings' }), Object.values(settingsNav).map((item) => item.link)),
    h('div', { class: 'side-foot' }, shell.pause, shell.theme, shell.signout, shell.conn));

  shell.title = h('h1', { class: 'page-title', text: '' });
  shell.crumbs = h('div', { class: 'crumbs' });
  const menu = h('button', { class: 'icon-btn menu-btn', type: 'button', 'aria-label': 'Open navigation', 'aria-controls': 'sidebar', on: { click: () => toggleDrawer(true) } }, icon('sidebar'));
  const search = h('button', { class: 'search-btn', type: 'button', on: { click: () => openPalette() } }, icon('search'), h('span', { class: 'search-label', text: 'Search or jump to…' }), h('kbd', { text: modKey + ' K' }));
  shell.topbar = h('header', { class: 'topbar' },
    menu, h('div', { class: 'title-wrap' }, shell.crumbs, shell.title), h('div', { class: 'top-actions' }, search,
      h('button', { class: 'btn primary top-new', type: 'button', on: { click: () => openComposerDialog() } }, icon('plus'), h('span', { text: 'New task' }))));
  shell.main = h('main', { id: 'main', class: 'main', tabIndex: -1 });
  shell.scrim = h('button', { class: 'scrim', type: 'button', 'aria-label': 'Close navigation', hidden: true, on: { click: () => toggleDrawer(false) } });

  const tab = (id, label, iconName, hash) => {
    const badge = h('span', { class: 'nav-badge', hidden: true });
    return { link: h('a', { class: 'tab', href: hash, data: { nav: id } }, icon(iconName), h('span', { text: label }), badge), badge };
  };
  shell.tabs = { home: tab('home', 'Home', 'home', '#/home'), board: tab('board', 'Board', 'board', '#/board'), live: tab('live', 'Live', 'live', '#/live'), brainstorms: tab('brainstorms', 'Ideas', 'brainstorm', '#/brainstorms') };
  const more = h('button', { class: 'tab', type: 'button', on: { click: () => toggleDrawer(true) } }, icon('more'), h('span', { text: 'More' }));
  shell.tabbar = h('nav', { class: 'tabbar', 'aria-label': 'Views' }, Object.values(shell.tabs).map((item) => item.link), more);

  shell.root = h('div', { class: 'app' + (sidebarCollapsed() ? ' collapsed' : '') },
    shell.sidebar, shell.scrim, h('div', { class: 'main-col' }, shell.topbar, shell.main), shell.tabbar);
  document.body.append(shell.root);
  shell.sidebar.addEventListener('click', (event) => { if (event.target.closest('a')) toggleDrawer(false); });

  on('projects', renderProjects);
  on('board', renderBadges); on('needs', renderBadges); on('live', renderBadges);
  on('board', renderRecent); on('needs', renderRecent);
  on('snapshot', renderPause);
  on('conn', renderConn);
  renderProjects(); renderBadges(); renderPause(); renderConn(); renderThemeButton();
}

// ---------------------------------------------------------------- recent items (sidebar)
const RECENT_KEY = 'kordlet.hub.recent';
function recentItems() { try { return JSON.parse(localStorage.getItem(RECENT_KEY) || '[]'); } catch { return []; } }
function rememberRecent(type, id) {
  const items = [{ type, id }, ...recentItems().filter((item) => !(item.type === type && item.id === id))].slice(0, 6);
  try { localStorage.setItem(RECENT_KEY, JSON.stringify(items)); } catch { /* ignore */ }
  renderRecent();
}
function renderRecent() {
  if (!shell.recent) return;
  const rows = [];
  for (const item of recentItems()) {
    const record = item.type === 'task' ? state.cards.get(item.id) : state.drafts.get(item.id)?.data || state.brainstorms.find((draft) => draft.id === item.id);
    if (!record || record.deleted_at) continue;
    const tone = item.type === 'task' ? cardState(record).tone : draftState(record).tone;
    const href = item.type === 'task' ? '#/task/' + encodeURIComponent(item.id) : '#/brainstorms/' + encodeURIComponent(item.id);
    const row = h('div', { class: 'recent-row' + (location.hash.startsWith(href) ? ' active' : '') });
    fill(row, statusDot(tone), h('a', { class: 'recent-link stretched', href, title: record.title, text: record.title }),
      withMenu(row, () => item.type === 'task' ? cardMenuItems(record) : draftMenuItems(record)));
    rows.push(row);
  }
  shell.recent.replaceChildren(...(rows.length ? [h('p', { class: 'side-label', text: 'Recent' }), ...rows] : []));
}

function sidebarCollapsed() { try { return localStorage.getItem('kordlet.hub.sidebar') === 'collapsed'; } catch { return false; } }
function toggleSidebar() {
  const collapsed = !shell.root.classList.contains('collapsed');
  shell.root.classList.toggle('collapsed', collapsed);
  try { localStorage.setItem('kordlet.hub.sidebar', collapsed ? 'collapsed' : 'open'); } catch { /* ignore */ }
}
function toggleDrawer(open) {
  shell.root.classList.toggle('drawer-open', open);
  shell.scrim.hidden = !open;
  if (open) shell.sidebar.querySelector('a,button,select')?.focus();
}

function renderProjects() {
  const select = shell.project;
  const options = [h('option', { value: '', text: 'All projects' }),
    ...state.projects.map((project) => h('option', { value: project.id, text: project.name || project.id }))];
  select.replaceChildren(...options);
  select.value = state.project;
}

function setBadge(item, count, tone = '') {
  item.badge.hidden = !count;
  item.badge.textContent = count > 99 ? '99+' : String(count || '');
  item.badge.className = 'nav-badge' + (tone ? ' ' + tone : '');
}
function renderBadges() {
  const needs = needsYou(visibleCards(), attentionDrafts()).length;
  const running = activeJobs().length;
  const ideas = visibleDrafts().filter((draft) => ['needs_answers', 'ready'].includes(draft.status)).length;
  setBadge(shell.nav.home, needs, 'attention'); setBadge(shell.tabs.home, needs, 'attention');
  setBadge(shell.nav.live, running, 'running'); setBadge(shell.tabs.live, running, 'running');
  setBadge(shell.nav.brainstorms, ideas, 'attention'); setBadge(shell.tabs.brainstorms, ideas, 'attention');
  const online = state.live.workers.filter((worker) => worker.online).length;
  shell.nav.machines.badge.hidden = !state.live.workers.length;
  shell.nav.machines.badge.className = 'nav-badge plain';
  shell.nav.machines.badge.textContent = online + '/' + state.live.workers.length;
}
function renderPause() {
  const paused = state.snapshot.paused;
  shell.pause.replaceChildren(icon(paused ? 'play' : 'pause'), h('span', { text: paused ? 'Resume dispatch' : 'Pause dispatch' }));
  shell.pause.classList.toggle('warn', !!paused);
  shell.root.classList.toggle('paused', !!paused);
}
function renderThemeButton() {
  if (!shell.theme) return;
  const dark = effectiveTheme() === 'dark';
  shell.theme.replaceChildren(icon(dark ? 'sun' : 'moon'), h('span', { text: dark ? 'Light theme' : 'Dark theme' }));
}
function renderConn() {
  const { ok, detail, mode } = state.conn;
  const tone = ok ? (mode === 'poll' ? 'attention' : 'success') : detail === 'Connecting…' ? 'queued' : 'failed';
  shell.conn.replaceChildren(h('span', { class: 'dot ' + tone + (ok && mode === 'stream' ? ' pulse' : '') }),
    h('span', { text: ok ? (mode === 'poll' ? 'Polling for updates' : 'Live') : detail }));
  shell.conn.title = mode === 'poll' ? 'The controller has no live stream; updates are polled.' : ok ? 'Connected to the live stream' : detail;
}

/** Views call this to set the page heading and breadcrumb. */
export function setTitle(title, crumbs = []) {
  shell.title.textContent = title;
  shell.crumbs.replaceChildren(...crumbs.flatMap((crumb, index) => [index ? h('span', { class: 'crumb-sep', text: '/' }) : null,
    crumb.href ? h('a', { href: crumb.href, text: crumb.label }) : h('span', { text: crumb.label })]).filter(Boolean));
  shell.crumbs.hidden = !crumbs.length;
  document.title = title ? title + ' · Kordlet' : 'Kordlet';
}

function route() {
  const next = parseRoute();
  if ((next.name === 'task' || next.name === 'brainstorms') && next.parts[1]) rememberRecent(next.name === 'task' ? 'task' : 'draft', next.parts[1]);
  else renderRecent();
  for (const [id, item] of Object.entries({ ...shell.nav, ...shell.settingsNav })) item.link.classList.toggle('active', id === next.name || (id === 'projects' && next.name === 'settings' && next.parts[1] !== 'access') || (id === 'access' && next.parts[1] === 'access'));
  for (const [id, item] of Object.entries(shell.tabs)) item.link.classList.toggle('active', id === next.name);
  const module = VIEWS[next.name];
  if (current && current.module === module && current.view.update && current.view.update(next) !== false) return;
  current?.view.destroy?.();
  shell.main.replaceChildren();
  shell.main.scrollTop = 0;
  shell.main.dataset.view = next.name;
  const view = module.mount(shell.main, next, { setTitle, navigate });
  current = { module, view };
}

// ---------------------------------------------------------------- keyboard
let pendingG = 0;
function onKey(event) {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') { event.preventDefault(); openPalette(); return; }
  if (event.key === 'Escape' && shell.root.classList.contains('drawer-open')) { toggleDrawer(false); return; }
  if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey || isTyping(event.target) || document.querySelector('dialog[open]')) return;
  const key = event.key;
  if (pendingG && Date.now() - pendingG < 1200) {
    pendingG = 0;
    const target = { h: '#/home', b: '#/board', l: '#/live', m: '#/machines', s: '#/brainstorms', t: '#/trash', p: '#/settings/projects' }[key];
    if (target) { event.preventDefault(); navigate(target); }
    return;
  }
  if (key === 'g') { pendingG = Date.now(); return; }
  if (key === 'n' || key === 'c') { event.preventDefault(); openComposerDialog(); return; }
  if (key === '/') { event.preventDefault(); openPalette(); return; }
  if (key === '?') { event.preventDefault(); showShortcuts(); return; }
  if (key === 'Enter' && event.target.matches?.('[data-nav-item]:not(a):not(button)')) {
    const link = event.target.querySelector('a[href]');
    if (link) { event.preventDefault(); link.click(); }
    return;
  }
  if (key === 'j' || key === 'k') {
    // Move focus through the current view's list items.
    const items = [...shell.main.querySelectorAll('[data-nav-item]')].filter((item) => item.offsetParent !== null);
    if (!items.length) return;
    event.preventDefault();
    const index = items.indexOf(document.activeElement.closest?.('[data-nav-item]'));
    const next = items[Math.max(0, Math.min(items.length - 1, index < 0 ? 0 : index + (key === 'j' ? 1 : -1)))];
    next.focus(); next.scrollIntoView({ block: 'nearest' });
  }
}

function showShortcuts() {
  const rows = [[modKey + ' K', 'Search, jump and run commands'], ['N', 'New task'], ['g h · g b · g l', 'Home · Board · Live'], ['g s · g m', 'Brainstorms · Machines'],
    ['j / k', 'Next / previous item'], ['Enter', 'Open the focused item'], ['Esc', 'Close dialogs'], ['?', 'This help']];
  const dialog = h('dialog', { class: 'dialog', 'aria-label': 'Keyboard shortcuts' },
    h('div', { class: 'dialog-body' }, h('h2', { class: 'dialog-title', text: 'Keyboard shortcuts' }),
      h('dl', { class: 'shortcuts' }, rows.flatMap(([keys, label]) => [h('dt', null, h('kbd', { text: keys })), h('dd', { text: label })])),
      h('div', { class: 'dialog-actions' }, h('button', { class: 'btn', type: 'button', text: 'Close', on: { click: () => dialog.close() } }))));
  dialog.addEventListener('close', () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

// ---------------------------------------------------------------- boot
async function start() {
  startTicker();
  if (new URLSearchParams(location.search).has('demo')) {
    const mock = await import('./mock.js');
    mock.install(setMock);
  }
  await ensureSignedIn();
  if (!shell.root) buildShell();
  document.querySelector('.boot')?.remove();
  shell.root.hidden = false;
  window.addEventListener('hashchange', route);
  document.addEventListener('keydown', onKey);
  route();
  await bootstrap();
}

onAuthExpired(() => {
  if (!shell.root || shell.root.hidden) return;
  resetState();
  shell.root.hidden = true;
  showSignIn('Your session ended. Sign in again to continue.').then(async () => { shell.root.hidden = false; route(); await bootstrap(); });
});

window.addEventListener('kordlet:toggle-theme', () => toggleTheme());
window.addEventListener('kordlet:signed-out', () => { if (shell.root) shell.root.hidden = true; resetState(); showSignIn().then(async () => { shell.root.hidden = false; route(); await bootstrap(); }); });

if ('serviceWorker' in navigator && window.isSecureContext) {
  navigator.serviceWorker.register('/sw.js', { scope: '/' }).catch(() => { /* installation is optional */ });
}

start().catch((error) => { console.error(error); toast('Kordlet failed to start: ' + error.message, 'error'); });

