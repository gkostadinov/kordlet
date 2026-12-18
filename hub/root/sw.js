'use strict';
// Only this public shell is cached. API requests, credentials, messages and artifacts never enter Cache Storage.
const CACHE = 'kordlet-public-shell-v25';
const HUB = ['hub.css', 'markdown.js', 'app.js', 'api.js', 'store.js', 'actions.js', 'model.js', 'ui.js', 'cards.js', 'chat.js', 'agent.js',
  'transcript.js', 'composer.js', 'palette.js', 'auth.js', 'attention.js', 'dialogs.js', 'menus.js', 'view-home.js', 'view-task.js', 'view-board.js', 'view-live.js',
  'view-brainstorms.js', 'view-machines.js', 'view-settings.js', 'notifications.js', 'proposals.js'].map((name) => '/hub/' + name);
const SHELL = ['/', ...HUB, '/manifest.webmanifest', '/icon.svg', '/fonts/InterVariable.woff2'];
self.addEventListener('install', (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)));
  self.skipWaiting();
});
self.addEventListener('activate', (event) => {
  event.waitUntil(caches.keys().then((keys) => Promise.all(keys.filter((key) => key.startsWith('kordlet-public-shell-') && key !== CACHE).map((key) => caches.delete(key)))).then(() => self.clients.claim()));
});
self.addEventListener('fetch', (event) => {
  const request = event.request;
  const url = new URL(request.url);
  // Network first; the cache only answers when the controller is unreachable.
  if (request.method !== 'GET' || url.origin !== self.location.origin || request.headers.has('Authorization') || url.search || !SHELL.includes(url.pathname)) return;
  event.respondWith(fetch(request).then((response) => {
    if (response.ok && response.type === 'basic') {
      const copy = response.clone();
      event.waitUntil(caches.open(CACHE).then((cache) => cache.put(url.pathname, copy)));
    }
    return response;
  }).catch(async () => (await caches.match(url.pathname)) || Response.error()));
});
// A push carries an opaque id and a generic title only; the hub shows the details after sign-in.
self.addEventListener('push', (event) => {
  let data = {};
  try { data = event.data ? event.data.json() : {}; } catch { data = {}; }
  const title = typeof data.title === 'string' && data.title ? data.title.slice(0, 120) : 'Kordlet';
  const id = typeof data.id === 'string' ? data.id.slice(0, 120) : '';
  event.waitUntil(self.registration.showNotification(title, { tag: id || 'kordlet', data: { id }, icon: '/icon.svg' }));
});
self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  // The id is opaque; the home view shows what needs the owner.
  const target = '/#/home';
  event.waitUntil(self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((windows) => {
    for (const client of windows) {
      if (new URL(client.url).origin === self.location.origin && 'focus' in client) { client.navigate(target); return client.focus(); }
    }
    return self.clients.openWindow(target);
  }));
});
