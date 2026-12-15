// Small DOM, formatting and feedback helpers shared by every view.
// Nothing here knows about the API or the store.

/**
 * Create an element. `attrs` keys:
 *  class, text, html (never used with untrusted input), on: {event: fn}, data: {k: v},
 *  aria-* / role / title / type / href / value / ... set as attributes, hidden / disabled as properties.
 * Children may be nodes, strings, arrays or null/false (skipped).
 */
export function h(tag, attrs = null, ...children) {
  const node = document.createElement(tag);
  if (attrs) {
    for (const [key, value] of Object.entries(attrs)) {
      if (value === undefined || value === null || value === false) continue;
      if (key === 'class') node.className = value;
      else if (key === 'text') node.textContent = String(value);
      else if (key === 'on') for (const [event, fn] of Object.entries(value)) node.addEventListener(event, fn);
      else if (key === 'data') for (const [k, v] of Object.entries(value)) { if (v !== undefined && v !== null) node.dataset[k] = String(v); }
      else if (key === 'hidden' || key === 'disabled' || key === 'checked' || key === 'open' || key === 'selected' || key === 'readOnly' || key === 'multiple' || key === 'required') node[key] = !!value;
      else if (key === 'value') node.value = value;
      else if (key === 'tabIndex') node.tabIndex = value;
      else node.setAttribute(key, value === true ? '' : String(value));
    }
  }
  append(node, children);
  return node;
}

export function append(node, children) {
  for (const child of children.flat(Infinity)) {
    if (child === null || child === undefined || child === false || child === '') continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

export function clear(node) { node.replaceChildren(); return node; }
/** replaceChildren that skips null/false/'' (plain replaceChildren would print "null"). */
export function fill(node, ...children) { node.replaceChildren(); return append(node, children); }

/** Replace children only when the signature changed; returns true when it rendered. */
export function renderIfChanged(node, signature, build) {
  if (node.dataset.sig === signature) return false;
  node.dataset.sig = signature;
  node.replaceChildren(...[build()].flat(Infinity).filter(Boolean));
  return true;
}

// ---------------------------------------------------------------- icons
// 20×20 stroke icons; kept tiny and consistent.
const PATHS = {
  home: 'M3 9.5 10 4l7 5.5V16a1 1 0 0 1-1 1h-3.5v-4.5h-5V17H4a1 1 0 0 1-1-1z',
  board: 'M3 4h14v12H3zM7.7 4v12M12.3 4v12',
  live: 'M2 10h3l2-5 3 10 2-6 1.5 3H18',
  brainstorm: 'M4 4h12v9h-6l-4 3v-3H4zM7 7.5h6M7 10h3.5',
  machines: 'M3 4h14v9H3zM7 16.5h6M10 13v3.5',
  plus: 'M10 4.5v11M4.5 10h11',
  search: 'm13.5 13.5 3.5 3.5M15 8.5a6.5 6.5 0 1 1-13 0 6.5 6.5 0 0 1 13 0',
  settings: 'M10 12.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zM10 2.5v2M10 15.5v2M2.5 10h2M15.5 10h2M4.7 4.7l1.4 1.4M13.9 13.9l1.4 1.4M4.7 15.3l1.4-1.4M13.9 6.1l1.4-1.4',
  pause: 'M7 4.5v11M13 4.5v11',
  play: 'm6.5 4 9 6-9 6z',
  sun: 'M10 13.5a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7zM10 1.5v2M10 16.5v2M1.5 10h2M16.5 10h2M4 4l1.4 1.4M14.6 14.6 16 16M4 16l1.4-1.4M14.6 5.4 16 4',
  moon: 'M16 12.5A6.5 6.5 0 0 1 7.5 4 6.5 6.5 0 1 0 16 12.5z',
  left: 'm12 4-6 6 6 6',
  right: 'm8 4 6 6-6 6',
  down: 'm4 7.5 6 6 6-6',
  up: 'm4 12.5 6-6 6 6',
  x: 'm5 5 10 10M15 5 5 15',
  check: 'm4 10.5 4 4 8-9',
  alert: 'M10 3 18 17H2zM10 8.5v4M10 14.5v.5',
  external: 'M11 3h6v6M17 3l-8 8M8 4.5H4v11.5h11.5V12',
  copy: 'M7 7h9v10H7zM4 13V3h9',
  terminal: 'M3 4h14v12H3zM6 8l3 2-3 2M10.5 13h3.5',
  file: 'M5 2.5h7l3.5 3.5v11.5H5zM12 2.5V6h3.5',
  send: 'M10 16V4.5M5 9.5l5-5 5 5',
  stop: 'M5.5 5.5h9v9h-9z',
  arrowDown: 'M10 4v11.5M5 10.5l5 5 5-5',
  sidebar: 'M3 4h14v12H3zM8 4v12',
  more: 'M5 10h.01M10 10h.01M15 10h.01',
  branch: 'M6 3v10M6 13a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM14 3a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM14 7c0 4-8 3-8 6',
  refresh: 'M16 7.5A6.5 6.5 0 1 0 16.5 12M16.5 3.5v4h-4',
  trash: 'M4 6h12M8 6V3.5h4V6M5.5 6l1 11h7l1-11',
  user: 'M10 10a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7zM3.5 17.5a6.5 6.5 0 0 1 13 0',
  spark: 'M10 2.5 11.8 8.2 17.5 10l-5.7 1.8L10 17.5l-1.8-5.7L2.5 10l5.7-1.8z',
  clock: 'M10 17.5a7.5 7.5 0 1 0 0-15 7.5 7.5 0 0 0 0 15zM10 6v4l2.5 2',
  plan: 'M5 3h10v14H5zM8 7h4M8 10h4M8 13h2',
  implement: 'm7 6-4 4 4 4M13 6l4 4-4 4',
  test: 'M8 2.5h4M8.5 2.5v5L4 15.5a1.2 1.2 0 0 0 1 1.8h10a1.2 1.2 0 0 0 1-1.8L11.5 7.5v-5M6 12h8',
  review: 'M1.5 10S4.5 4.5 10 4.5s8.5 5.5 8.5 5.5-3 5.5-8.5 5.5S1.5 10 1.5 10zM10 12.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5z',
  merge: 'M6 3v14M6 7c0 4 8 3 8 7v3M14 14a0 0 0 0 0 0 0',
  deploy: 'M10 2.5c3 2 4.5 5 4.5 8.5l-2 2h-5l-2-2c0-3.5 1.5-6.5 4.5-8.5zM8 15.5l2 2 2-2M10 8v.5',
  todo: 'M3.5 4.5h3v3h-3zM9 6h7.5M3.5 12.5h3v3h-3zM9 14h7.5',
  answer: 'M3 4h14v9H9l-4 3v-3H3z',
  keyboard: 'M2.5 5h15v10h-15zM5.5 8h.01M8.5 8h.01M11.5 8h.01M14.5 8h.01M6 12h8',
  logout: 'M8 3H3.5v14H8M12.5 6.5 16 10l-3.5 3.5M16 10H7.5',
};

export function icon(name, cls = '') {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 20 20');
  svg.setAttribute('class', 'icon' + (cls ? ' ' + cls : ''));
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('focusable', 'false');
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  path.setAttribute('d', PATHS[name] || PATHS.spark);
  svg.append(path);
  return svg;
}

export const stageIcon = (stage) => ({ plan: 'plan', implement: 'implement', test: 'test', review: 'review', merge: 'merge',
  deploy: 'deploy', answer: 'answer', backlog: 'todo', done: 'check', brainstorm: 'brainstorm' }[stage] || 'spark');

// ---------------------------------------------------------------- time
/** Parse ISO strings or epoch seconds/milliseconds into a Date (or null). */
export function toDate(value) {
  if (value === null || value === undefined || value === '') return null;
  if (value instanceof Date) return value;
  if (typeof value === 'number') return new Date(value > 1e12 ? value : value * 1000);
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? null : parsed;
}

export function epochMs(value) { return toDate(value)?.getTime() ?? null; }

/** 9s · 3m 04s · 1h 12m · 2d 3h */
export function fmtDuration(seconds) {
  if (!Number.isFinite(seconds) || seconds < 0) return '';
  const s = Math.floor(seconds);
  if (s < 60) return s + 's';
  const m = Math.floor(s / 60);
  if (m < 60) return m + 'm ' + String(s % 60).padStart(2, '0') + 's';
  const hrs = Math.floor(m / 60);
  if (hrs < 48) return hrs + 'h ' + String(m % 60).padStart(2, '0') + 'm';
  return Math.floor(hrs / 24) + 'd ' + (hrs % 24) + 'h';
}

export function fmtAgo(value, now = Date.now()) {
  const date = toDate(value);
  if (!date) return '';
  const seconds = (now - date.getTime()) / 1000;
  if (seconds < 45) return 'just now';
  if (seconds < 3600) return Math.round(seconds / 60) + 'm ago';
  if (seconds < 86400) return Math.round(seconds / 3600) + 'h ago';
  if (seconds < 86400 * 6) return Math.round(seconds / 86400) + 'd ago';
  return date.toLocaleDateString([], { month: 'short', day: 'numeric' });
}

export function fmtClock(value) {
  const date = toDate(value);
  return date ? date.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }) : '';
}

export function fmtDateTime(value) {
  const date = toDate(value);
  return date ? date.toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '';
}

/** Server clock skew (ms) learned from the live feed so client-side timers match the controller. */
let skewMs = 0;
export function setServerTime(serverTime) {
  const ms = epochMs(serverTime);
  if (ms) skewMs = ms - Date.now();
}
export const serverNow = () => Date.now() + skewMs;

/**
 * Make an element show a ticking elapsed time. One global interval updates every
 * `[data-since]` element; finished elements carry `data-until` and stop changing.
 */
export function elapsed(start, end = null, cls = 'elapsed') {
  const node = h('span', { class: cls });
  setElapsed(node, start, end);
  return node;
}
export function setElapsed(node, start, end = null) {
  const s = epochMs(start), e = epochMs(end);
  if (!s) { node.textContent = ''; delete node.dataset.since; return node; }
  node.dataset.since = String(s);
  if (e) node.dataset.until = String(e); else delete node.dataset.until;
  node.textContent = fmtDuration(((e || serverNow()) - s) / 1000);
  return node;
}
let tickerStarted = false;
export function startTicker() {
  if (tickerStarted) return;
  tickerStarted = true;
  setInterval(() => {
    if (document.hidden) return;
    const now = serverNow();
    for (const node of document.querySelectorAll('[data-since]:not([data-until])')) {
      node.textContent = fmtDuration((now - Number(node.dataset.since)) / 1000);
    }
    for (const node of document.querySelectorAll('[data-ago]')) node.textContent = fmtAgo(Number(node.dataset.ago), now);
  }, 1000);
}
export function ago(value, cls = 'ago') {
  const ms = epochMs(value);
  const node = h('time', { class: cls, text: fmtAgo(ms), title: fmtDateTime(ms) });
  if (ms) { node.dataset.ago = String(ms); node.dateTime = new Date(ms).toISOString(); }
  return node;
}

// ---------------------------------------------------------------- text
export function short(value, length = 120) {
  const text = String(value ?? '').replace(/\s+/g, ' ').trim();
  return text.length > length ? text.slice(0, length - 1) + '…' : text;
}
export function firstLine(value, length = 160) {
  const line = String(value ?? '').split('\n').map((part) => part.trim()).find(Boolean) || '';
  return short(line.replace(/^#+\s*/, '').replace(/\*\*/g, ''), length);
}
/** First sentence (or line) of free text; used for terminal-style tickers. */
export function firstSentence(value, length = 150) {
  const text = String(value ?? '').replace(/\s+/g, ' ').replace(/\*\*/g, '').trim();
  const match = text.match(/^(.{20,}?[.!?])(\s|$)/);
  return short(match ? match[1] : text, length);
}
export const harnessLabel = (name) => ({ codex: 'Codex', claude: 'Claude', omp: 'OMP', paseo: 'Paseo' }[name] || (name ? String(name) : 'Agent'));
// The model and reasoning effort a job ran with ("sonnet medium"), marked "(auto)" when the router chose them below
// the owner's profile; empty when its profile named neither.
export const profileLabel = (job) => {
  const profile = job?.harness_profile || {};
  const model = typeof profile.model === 'string' ? profile.model.replace(/^claude-/, '') : '';
  const effort = typeof profile.reasoning_effort === 'string' ? profile.reasoning_effort : '';
  const text = [model, effort].filter(Boolean).join(' ');
  return text && job?.auto_profile ? text + ' (auto)' : text;
};
/** Every agent a project may allow or lead with; Codex and Claude are the default pair. */
export const HARNESSES = ['codex', 'claude', 'omp', 'paseo'];
export const human = (value) => String(value ?? '').replaceAll('_', ' ').replace(/^\w/, (c) => c.toUpperCase());
export const plural = (count, word, many = word + 's') => count + ' ' + (count === 1 ? word : many);
export function fmtTokens(value) {
  if (!Number.isFinite(value)) return '';
  if (value >= 1e6) return (value / 1e6).toFixed(1).replace(/\.0$/, '') + 'M';
  if (value >= 1e3) return (value / 1e3).toFixed(1).replace(/\.0$/, '') + 'k';
  return String(value);
}

export function uid(prefix = 'ui') {
  const random = crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(36).slice(2) + Date.now().toString(36);
  return prefix + '-' + random;
}

export async function copyText(text) {
  try { await navigator.clipboard.writeText(text); toast('Copied to clipboard', 'success'); return true; }
  catch { toast('Clipboard is unavailable here; select the text to copy it.', 'warn'); return false; }
}

// ---------------------------------------------------------------- toasts
let toastHost = null;
/** Transient feedback. tone: info | success | warn | error. */
export function toast(text, tone = 'info', { timeout = tone === 'error' ? 9000 : 4500, action = null } = {}) {
  if (!toastHost) {
    toastHost = h('div', { class: 'toasts', role: 'status', 'aria-live': 'polite' });
    document.body.append(toastHost);
  }
  const item = h('div', { class: 'toast ' + tone },
    h('span', { class: 'toast-text', text }),
    action ? h('button', { class: 'btn ghost sm', type: 'button', text: action.label, on: { click: () => { action.run(); item.remove(); } } }) : null,
    h('button', { class: 'icon-btn sm', type: 'button', 'aria-label': 'Dismiss', on: { click: () => item.remove() } }, icon('x')));
  toastHost.append(item);
  while (toastHost.children.length > 4) toastHost.firstElementChild.remove();
  if (timeout) setTimeout(() => item.remove(), timeout);
  return item;
}

// ---------------------------------------------------------------- dialogs
/**
 * Promise-based confirm dialog using <dialog>. Resolves true when confirmed. `body` is a sentence, or nodes when it
 * needs more than one paragraph.
 */
export function confirmDialog({ title, body = '', confirm = 'Confirm', cancel = 'Cancel', tone = 'primary' }) {
  return new Promise((resolve) => {
    const dialog = h('dialog', { class: 'dialog', 'aria-labelledby': 'confirm-title' });
    const finish = (value) => { dialog.close(); dialog.remove(); resolve(value); };
    const ok = h('button', { class: 'btn ' + (tone === 'danger' ? 'danger' : 'primary'), type: 'button', text: confirm, on: { click: () => finish(true) } });
    dialog.append(h('div', { class: 'dialog-body' },
      h('h2', { id: 'confirm-title', class: 'dialog-title', text: title }),
      body ? (typeof body === 'string' ? h('p', { class: 'muted', text: body }) : h('div', { class: 'muted confirm-body' }, body)) : null,
      h('div', { class: 'dialog-actions' },
        h('button', { class: 'btn', type: 'button', text: cancel, on: { click: () => finish(false) } }), ok)));
    dialog.addEventListener('cancel', (event) => { event.preventDefault(); finish(false); });
    document.body.append(dialog);
    dialog.showModal();
    ok.focus();
  });
}

/**
 * Dropdown/context menu.
 * items: [{label, icon?, run, tone?, disabled?, title?} | {header: 'Group label'} | 'sep']
 * Anchored below `anchor`, or at {x, y} (pointer position for right-click menus).
 */
export function openMenu(anchor, items, at = null) {
  document.querySelector('.menu-pop')?.remove();
  const pop = h('div', { class: 'menu-pop', role: 'menu' });
  const close = () => { pop.remove(); document.removeEventListener('pointerdown', outside, true); document.removeEventListener('keydown', keys, true); window.removeEventListener('blur', close); anchor?.setAttribute('aria-expanded', 'false'); };
  const outside = (event) => { if (!pop.contains(event.target) && !(anchor && !at && anchor.contains(event.target))) close(); };
  const keys = (event) => {
    const buttons = [...pop.querySelectorAll('button:not(:disabled)')];
    const index = buttons.indexOf(document.activeElement);
    if (event.key === 'Escape' || event.key === 'Tab') { event.preventDefault(); event.stopPropagation(); close(); anchor?.focus(); }
    else if (event.key === 'ArrowDown') { event.preventDefault(); buttons[(index + 1) % buttons.length]?.focus(); }
    else if (event.key === 'ArrowUp') { event.preventDefault(); buttons[(index - 1 + buttons.length) % buttons.length]?.focus(); }
    else if (event.key === 'Home') { event.preventDefault(); buttons[0]?.focus(); }
    else if (event.key === 'End') { event.preventDefault(); buttons.at(-1)?.focus(); }
  };
  let previous = null;
  for (const item of items) {
    if (!item) continue;
    if (item === 'sep') { if (previous && previous !== 'sep') pop.append(h('div', { class: 'menu-sep', role: 'separator' })); previous = 'sep'; continue; }
    if (item.header) { pop.append(h('div', { class: 'menu-header', role: 'presentation', text: item.header })); previous = item; continue; }
    pop.append(h('button', { class: 'menu-item' + (item.tone ? ' ' + item.tone : '') + (item.indent ? ' indent' : ''), type: 'button', role: 'menuitem', disabled: item.disabled, title: item.title || null,
      on: { click: (event) => { event.stopPropagation(); close(); item.run(); } } }, item.icon ? icon(item.icon) : h('span', { class: 'menu-icon-gap' }), h('span', { text: item.label })));
    previous = item;
  }
  if (pop.lastElementChild?.classList.contains('menu-sep')) pop.lastElementChild.remove();
  document.body.append(pop);
  const width = Math.max(220, pop.offsetWidth), height = pop.offsetHeight;
  let top, left;
  if (at) { top = at.y; left = at.x; }
  else { const rect = anchor.getBoundingClientRect(); top = rect.bottom + 6; left = rect.right - width; }
  if (top + height > window.innerHeight - 8) top = at ? Math.max(8, at.y - height) : Math.max(8, anchor.getBoundingClientRect().top - height - 6);
  pop.style.top = Math.max(8, top) + 'px';
  pop.style.left = Math.max(8, Math.min(window.innerWidth - width - 8, left)) + 'px';
  anchor?.setAttribute('aria-expanded', 'true');
  document.addEventListener('pointerdown', outside, true);
  document.addEventListener('keydown', keys, true);
  window.addEventListener('blur', close);
  pop.querySelector('button:not(:disabled)')?.focus();
  return close;
}

/**
 * Give an element a right-click menu, a keyboard menu (ContextMenu key / Shift+F10) and return a
 * visible ⋯ button that opens the same items. `items` is a function so menus reflect fresh state.
 */
export function withMenu(element, items, { label = 'Actions', buttonClass = 'row-menu-btn' } = {}) {
  const button = h('button', { class: 'icon-btn sm ' + buttonClass, type: 'button', 'aria-label': label, title: label, 'aria-haspopup': 'menu' }, icon('more'));
  button.addEventListener('click', (event) => { event.preventDefault(); event.stopPropagation(); openMenu(button, items()); });
  button.addEventListener('pointerdown', (event) => event.stopPropagation());
  button.draggable = false;
  element.addEventListener('contextmenu', (event) => {
    if (event.target.closest('input, textarea, [contenteditable]')) return;
    event.preventDefault();
    openMenu(button, items(), { x: event.clientX, y: event.clientY });
  });
  element.addEventListener('keydown', (event) => {
    if (event.key === 'ContextMenu' || (event.key === 'F10' && event.shiftKey)) {
      event.preventDefault();
      const rect = element.getBoundingClientRect();
      openMenu(button, items(), { x: rect.left + 16, y: rect.top + Math.min(rect.height, 32) });
    }
  });
  return button;
}

/** Accessible on/off switch. */
export function toggleSwitch(label, checked, onChange, { disabled = false, title = '' } = {}) {
  const button = h('button', { class: 'switch', type: 'button', role: 'switch', 'aria-checked': String(!!checked), disabled, title: title || null },
    h('span', { class: 'switch-track' }, h('span', { class: 'switch-thumb' })), h('span', { class: 'switch-label', text: label }));
  button.addEventListener('click', async () => {
    const next = button.getAttribute('aria-checked') !== 'true';
    button.disabled = true;
    const ok = await onChange(next);
    button.disabled = disabled;
    if (ok !== false) button.setAttribute('aria-checked', String(next));
  });
  return button;
}

/** Ask for one (optional) value. Resolves the text ('' when left empty) or null when cancelled. */
export function promptDialog({ title, label, confirm = 'Continue', multiline = false, placeholder = '' }) {
  return new Promise((resolve) => {
    const dialog = h('dialog', { class: 'dialog' });
    const field = multiline ? h('textarea', { class: 'input', rows: 4, maxlength: 4000, placeholder }) : h('input', { class: 'input', type: 'text', maxlength: 4000, placeholder });
    let value = null;
    const form = h('form', { class: 'dialog-body' }, h('h2', { class: 'dialog-title', text: title }),
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: label }), field),
      h('div', { class: 'dialog-actions' }, h('button', { class: 'btn', type: 'button', text: 'Cancel', on: { click: () => dialog.close() } }),
        h('button', { class: 'btn primary', type: 'submit', text: confirm })));
    form.addEventListener('submit', (event) => { event.preventDefault(); value = field.value.trim(); dialog.close(); });
    field.addEventListener('keydown', (event) => { if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) { event.preventDefault(); form.requestSubmit(); } });
    dialog.append(form);
    dialog.addEventListener('close', () => { dialog.remove(); resolve(value); });
    document.body.append(dialog);
    dialog.showModal();
    field.focus();
  });
}

// ---------------------------------------------------------------- markdown
// /hub/markdown.js is a classic script whose top-level `const KordletMarkdown` (safe parser, no HTML) is a
// global lexical binding — reachable by name from modules, but not as a property of globalThis.
/* global KordletMarkdown */
function md() { return typeof KordletMarkdown !== 'undefined' ? KordletMarkdown : null; }

function inline(parts) {
  return parts.map((part) => {
    if (part.type === 'text') return document.createTextNode(part.text);
    if (part.type === 'code') return h('code', { text: part.text });
    if (part.type === 'link') {
      const href = md()?.safeHref(part.href);
      const label = part.children.map((child) => child.text || '').join('');
      if (!href) return document.createTextNode(label);
      return h('a', { href, target: '_blank', rel: 'noopener noreferrer' }, inline(part.children));
    }
    return h(part.type === 'strong' ? 'strong' : 'em', null, inline(part.children || []));
  });
}

function blocks(list) {
  return list.map((block) => {
    switch (block.type) {
      case 'paragraph': return h('p', null, inline(block.children));
      case 'heading': return h('h' + Math.min(6, block.level + 2), null, inline(block.children));
      case 'rule': return h('hr');
      case 'quote': return h('blockquote', null, blocks(block.blocks));
      case 'list': {
        const node = h(block.ordered ? 'ol' : 'ul');
        if (block.ordered && block.start !== 1) node.start = block.start;
        for (const item of block.items) node.append(h('li', null, blocks(item)));
        return node;
      }
      case 'table': return h('div', { class: 'md-table', tabIndex: 0, role: 'region', 'aria-label': 'Table' },
        h('table', null,
          h('thead', null, h('tr', null, block.headers.map((cell) => h('th', { scope: 'col' }, inline(cell))))),
          h('tbody', null, block.rows.map((row) => h('tr', null, row.map((cell) => h('td', null, inline(cell))))))));
      case 'code': return codeBlock(block.text, block.language);
      default: return null;
    }
  });
}

export function codeBlock(text, language = '') {
  return h('div', { class: 'md-code' },
    h('div', { class: 'md-code-bar' }, h('span', { text: language || 'code' }),
      h('button', { class: 'link-btn', type: 'button', text: 'Copy', on: { click: () => copyText(text) } })),
    h('pre', { tabIndex: 0 }, h('code', { text })));
}

/** Render untrusted markdown safely into a `.md` element. Falls back to plain text. */
export function markdown(text, cls = '') {
  const node = h('div', { class: 'md' + (cls ? ' ' + cls : '') });
  const lib = md();
  const source = String(text ?? '');
  if (!lib) { node.append(h('p', { text: source })); return node; }
  const content = lib.summaryText(source);
  node.append(...blocks(lib.parseMarkdown(content.text)).filter(Boolean));
  if (content.raw) node.append(h('details', { class: 'raw' }, h('summary', { text: 'Structured response' }), h('pre', { text: content.raw })));
  return node;
}

// ---------------------------------------------------------------- misc components
export function statusDot(tone, label = '') {
  return h('span', { class: 'dot ' + tone, title: label || null, 'aria-hidden': label ? null : 'true', role: label ? 'img' : null, 'aria-label': label || null });
}
export function pill(tone, label) {
  return h('span', { class: 'pill ' + tone }, h('span', { class: 'dot ' + tone, 'aria-hidden': 'true' }), label);
}
export function chip(text, cls = '') { return h('span', { class: 'chip' + (cls ? ' ' + cls : ''), text }); }
export function spinner(label = 'Loading') { return h('span', { class: 'spinner', role: 'img', 'aria-label': label }); }

export function emptyState(title, body = '', action = null) {
  return h('div', { class: 'empty' }, h('p', { class: 'empty-title', text: title }), body ? h('p', { class: 'muted', text: body }) : null, action);
}
export function loadingState(text = 'Loading…') {
  return h('div', { class: 'empty loading' }, spinner(), h('p', { class: 'muted', text }));
}
export function errorState(error, retry = null) {
  return h('div', { class: 'empty error' },
    h('p', { class: 'empty-title', text: 'Could not load this' }),
    h('p', { class: 'muted', text: error?.message || String(error || 'Unknown error') }),
    retry ? h('button', { class: 'btn sm', type: 'button', text: 'Try again', on: { click: retry } }) : null);
}

/** Auto-grow a textarea to fit its content, up to max px. */
export function autoGrow(textarea, max = 280) {
  const fit = () => {
    if (!textarea.isConnected || !textarea.offsetParent) return;   // hidden panes measure 0; refit on focus
    textarea.style.height = 'auto';
    const full = textarea.scrollHeight + 2;
    textarea.style.height = Math.min(max, full) + 'px';
    textarea.style.overflowY = full > max ? 'auto' : 'hidden';
  };
  textarea.addEventListener('input', fit);
  textarea.addEventListener('focus', fit);
  requestAnimationFrame(fit);
  return fit;
}

export const isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
export const modKey = isMac ? '⌘' : 'Ctrl';
export const isTyping = (target) => !!target && (/^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName) || target.isContentEditable);
