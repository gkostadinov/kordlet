// Web Push for the owner's phone: one control that subscribes this browser to the controller's pushes.
//
// It feature-detects the controller: `GET /api/v2/push/key` answers only on a controller that sends pushes, so the
// control hides itself on a 404 (a v1 controller). A push carries an opaque id and a generic title; the hub shows the
// details after sign-in. Tokens never go into URLs.

import { h, toast } from './ui.js';
import { auth } from './api.js';

function headers(extra = {}) {
  const result = { Accept: 'application/json', ...extra };
  if (auth.token) result.Authorization = 'Bearer ' + auth.token;
  return result;
}

async function call(method, path, body) {
  const response = await fetch('/api/v2/push' + path, {
    method, cache: 'no-store', credentials: 'same-origin', referrerPolicy: 'no-referrer',
    headers: headers(body ? { 'Content-Type': 'application/json' } : {}),
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!response.ok) { const error = new Error('HTTP ' + response.status); error.status = response.status; throw error; }
  return response.json();
}

function keyBytes(base64url) {
  const text = atob(base64url.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - base64url.length % 4) % 4));
  return Uint8Array.from(text, (c) => c.charCodeAt(0));
}

export function supported() {
  return 'serviceWorker' in navigator && 'PushManager' in window && 'Notification' in window;
}

/** The "Enable notifications" control, or an empty node when the browser or the controller has no push. */
export function notificationsControl() {
  const box = h('div', { class: 'notifications-control', hidden: true });
  if (!supported()) return box;
  call('GET', '/key').then(async ({ key }) => {
    const registration = await navigator.serviceWorker.ready;
    let subscription = await registration.pushManager.getSubscription();
    const button = h('button', { class: 'btn', type: 'button' });
    const render = () => { button.textContent = subscription ? 'Turn off notifications' : 'Enable notifications'; };
    button.addEventListener('click', async () => {
      button.disabled = true;
      try {
        if (subscription) {
          await subscription.unsubscribe();
          subscription = null;
          toast('Notifications are off on this device.');
        } else {
          if ((await Notification.requestPermission()) !== 'granted') { toast('Notifications were not allowed.'); return; }
          subscription = await registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: keyBytes(key) });
          await call('POST', '/subscribe', subscription.toJSON());
          toast('Notifications are on: this device hears when a run needs you.');
        }
      } catch {
        toast('Notifications could not be changed.');
      } finally {
        button.disabled = false;
        render();
      }
    });
    render();
    box.replaceChildren(h('p', { class: 'muted', text: 'Get a notification on this device when a run needs you.' }), button);
    box.hidden = false;
  }).catch(() => { box.hidden = true; });
  return box;
}
