// Sign-in: passkeys (WebAuthn) with an HttpOnly session cookie, plus one-time operator-key
// setup that enrolls the first passkey (or, where passkeys are not configured, keeps the key
// for this tab only in sessionStorage). Also the Sign-in & devices management panel.

import { h, icon, toast, confirmDialog, fmtDateTime, spinner } from './ui.js';
import { auth, authStatus, rawApi, ApiError } from './api.js';

const passkeysSupported = () => window.isSecureContext && typeof window.PublicKeyCredential !== 'undefined' && !!navigator.credentials;

function suggestedName() {
  const platform = navigator.platform || navigator.userAgent;
  if (/iPhone|iPad/.test(platform)) return 'My phone';
  if (/Mac/.test(platform)) return 'My Mac';
  if (/Win/.test(platform)) return 'My Windows device';
  return 'My device';
}

// ---------------------------------------------------------------- WebAuthn encoding
function decode(value) {
  const base64 = value.replace(/-/g, '+').replace(/_/g, '/');
  return Uint8Array.from(atob(base64 + '='.repeat((4 - base64.length % 4) % 4)), (c) => c.charCodeAt(0)).buffer;
}
function encode(value) {
  let binary = '';
  for (const byte of new Uint8Array(value)) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}
function credentialOptions(options, registration) {
  const parser = registration ? PublicKeyCredential.parseCreationOptionsFromJSON : PublicKeyCredential.parseRequestOptionsFromJSON;
  if (typeof parser === 'function') return parser.call(PublicKeyCredential, options);
  const result = { ...options, challenge: decode(options.challenge) };
  if (registration) result.user = { ...options.user, id: decode(options.user.id) };
  for (const field of ['allowCredentials', 'excludeCredentials']) {
    if (options[field]) result[field] = options[field].map((credential) => ({ ...credential, id: decode(credential.id) }));
  }
  return result;
}
function credentialJSON(credential) {
  if (typeof credential.toJSON === 'function') return credential.toJSON();
  const result = { id: credential.id, rawId: encode(credential.rawId), type: credential.type, authenticatorAttachment: credential.authenticatorAttachment,
    clientExtensionResults: credential.getClientExtensionResults(), response: {} };
  for (const key of ['clientDataJSON', 'attestationObject', 'authenticatorData', 'signature', 'userHandle']) {
    const value = credential.response[key];
    if (value) result.response[key] = encode(value);
    else if (key === 'userHandle' && 'userHandle' in credential.response) result.response[key] = null;
  }
  if (typeof credential.response.getTransports === 'function') result.response.transports = credential.response.getTransports();
  return result;
}
function passkeyError(error) {
  if (error.name === 'AbortError') return 'The passkey request was cancelled.';
  if (error.name === 'NotAllowedError') return 'The passkey request was cancelled or could not be verified. You can try again.';
  if (error.name === 'InvalidStateError') return 'This passkey is already registered. Use another authenticator, or sign in with it.';
  if (error.name === 'SecurityError') return 'Passkeys cannot be used at this address. Open the controller’s configured HTTPS address or localhost.';
  return error.message || 'The passkey request could not be completed.';
}

/** Register a passkey; the current credential (session cookie or explicit operator key) authorizes it. */
export async function registerPasskey(name, operatorKey = null) {
  const previous = auth.token;
  if (operatorKey) auth.token = operatorKey;   // memory only during the ceremony
  try {
    const begin = await rawApi('/auth/register/begin', { method: 'POST', body: { name }, isPublic: true });
    const credential = await navigator.credentials.create({ publicKey: credentialOptions(begin.publicKey, true) });
    if (!credential) throw new Error('No passkey was created.');
    await rawApi('/auth/register/complete', { method: 'POST', body: { challenge_id: begin.challenge_id, credential: credentialJSON(credential) }, isPublic: true });
  } finally {
    auth.token = previous;
  }
  // Only drop setup access after the browser accepted the HttpOnly session cookie.
  const status = await authStatus();
  if (!status.authenticated) throw new Error('The browser did not accept the sign-in session. Check cookie settings and the controller address.');
  auth.clearToken();
}

async function loginWithPasskey() {
  const begin = await rawApi('/auth/login/begin', { method: 'POST', body: {}, isPublic: true });
  const credential = await navigator.credentials.get({ publicKey: credentialOptions(begin.publicKey, false) });
  if (!credential) throw new Error('No passkey was provided.');
  await rawApi('/auth/login/complete', { method: 'POST', body: { challenge_id: begin.challenge_id, credential: credentialJSON(credential) }, isPublic: true });
  const status = await authStatus();
  if (!status.authenticated) throw new Error('The browser did not accept the sign-in session. Check cookie settings and the controller address.');
  auth.clearToken();
}

/** Resolves once the browser has a working credential (cookie session or operator key). */
export async function ensureSignedIn() {
  let status = null;
  try { status = await authStatus(); } catch { status = null; }
  if (status?.authenticated) { if (auth.token) auth.clearToken(); return; }
  if (auth.token) {
    try { await rawApi('/snapshot'); return; } catch (error) { if (error instanceof ApiError && error.unauthenticated) auth.clearToken(); else return; }
  }
  await showSignIn('', status);
}

/** Full-screen sign-in. Resolves when signed in. */
export function showSignIn(reason = '', knownStatus = null) {
  return new Promise((resolve) => {
    document.querySelector('.auth')?.remove();
    document.querySelector('.boot')?.remove();
    const error = h('p', { class: 'auth-error', role: 'alert', text: reason });
    const passkeyStatus = h('p', { class: 'muted small' });
    const passkey = h('button', { class: 'btn primary lg auth-passkey', type: 'button' }, icon('user'), h('span', { text: 'Sign in with a passkey' }));
    const key = h('input', { type: 'password', class: 'input', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Operator key', placeholder: 'Operator key from the controller' });
    const name = h('input', { type: 'text', class: 'input', value: suggestedName(), maxlength: 80, 'aria-label': 'Passkey name' });
    const nameField = h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Name for this passkey' }), name);
    const setup = h('button', { class: 'btn', type: 'submit', text: 'Continue' });
    const setupNote = h('p', { class: 'muted small' });
    const form = h('form', { class: 'auth-setup' },
      h('label', { class: 'field' }, h('span', { class: 'field-label', text: 'Operator key' }), key), nameField, setupNote, setup);
    const details = h('details', { class: 'auth-details' }, h('summary', { text: 'First-time setup or operator access' }), form);
    const card = h('div', { class: 'auth-card' },
      h('div', { class: 'auth-brand' }, h('img', { src: '/icon.svg', alt: '', width: 40, height: 40 }), h('h1', { text: 'Kordlet' })),
      h('p', { class: 'muted', text: 'Your projects, agents and evidence in one private workspace.' }),
      passkey, passkeyStatus, error, details);
    const screen = h('div', { class: 'auth' }, card);
    document.body.append(screen);

    let status = knownStatus;
    const finish = () => { screen.remove(); resolve(); };
    const render = () => {
      const enabled = !!status?.passkeys_enabled, registered = !!status?.passkeys_registered, supported = passkeysSupported();
      passkey.disabled = !enabled || !registered || !supported;
      passkeyStatus.textContent = !status ? 'Checking sign-in options…' : !supported ? 'Passkeys need a supported browser on HTTPS or localhost.'
        : !enabled ? 'Passkey sign-in is not configured for this controller address.' : !registered ? 'No passkeys yet — use first-time setup below.' : 'Touch ID, Face ID, Windows Hello or a security key.';
      const enroll = enabled && supported;
      nameField.hidden = !enroll;
      setup.textContent = enroll ? 'Set up a passkey' : 'Use operator key for this tab';
      setupNote.textContent = enroll ? 'The operator key authorizes enrolling your first passkey once; future sign-ins use the passkey.'
        : 'Temporary access: the key is kept for this browser tab only. Configure passkeys before using Kordlet remotely.';
      if (!registered || !enabled) details.open = true;
    };
    render();
    if (!status) authStatus().then((value) => { status = value; render(); }).catch(() => { status = { passkeys_enabled: false, passkeys_registered: 0 }; render(); });

    passkey.addEventListener('click', async () => {
      passkey.disabled = true; error.textContent = '';
      passkey.lastElementChild.textContent = 'Waiting for your passkey…';
      try { await loginWithPasskey(); finish(); }
      catch (failure) { error.textContent = passkeyError(failure); }
      finally { passkey.lastElementChild.textContent = 'Sign in with a passkey'; render(); }
    });
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const value = key.value.trim();
      if (!value) { key.focus(); return; }
      setup.disabled = true; error.textContent = '';
      try {
        if (status?.passkeys_enabled && passkeysSupported()) {
          await registerPasskey(name.value.trim() || suggestedName(), value);
          toast('Passkey added. This browser now uses a secure session.', 'success');
        } else {
          auth.setToken(value);
          await rawApi('/snapshot');
        }
        key.value = '';
        finish();
      } catch (failure) {
        if (!(status?.passkeys_enabled && passkeysSupported())) auth.clearToken();
        error.textContent = failure instanceof ApiError && failure.unauthenticated ? 'That operator key was not accepted.' : passkeyError(failure);
      } finally { setup.disabled = false; }
    });
    (passkey.disabled ? key : passkey).focus();
  });
}

export async function signOut() {
  try {
    const status = await authStatus().catch(() => null);
    if (status?.authenticated) await rawApi('/auth/logout', { method: 'POST', body: {}, isPublic: true });
  } catch (error) { toast(error.message + ' The server session could not be ended; try again when connected.', 'error'); return; }
  auth.clearToken();
  window.dispatchEvent(new CustomEvent('kordlet:signed-out'));
}

// ---------------------------------------------------------------- Sign-in & devices panel
export function devicesPanel() {
  const root = h('div', { class: 'stack' });
  const load = async () => {
    root.replaceChildren(h('div', { class: 'empty loading' }, spinner(), h('p', { class: 'muted', text: 'Loading sign-in methods…' })));
    let devices, status;
    try { [devices, status] = await Promise.all([rawApi('/auth/devices'), authStatus()]); }
    catch (error) {
      root.replaceChildren(h('div', { class: 'empty error' }, h('p', { class: 'empty-title', text: error.notFound ? 'Device management is not available on this controller.' : 'Could not load devices' }),
        h('p', { class: 'muted', text: error.message })));
      return;
    }
    const keys = devices.passkeys || [], sessions = devices.sessions || [];
    const canAdd = status.passkeys_enabled && passkeysSupported();
    const add = h('button', { class: 'btn primary sm', type: 'button', disabled: !canAdd }, icon('plus'), h('span', { text: 'Add a passkey' }));
    add.addEventListener('click', async () => {
      add.disabled = true;
      try { await registerPasskey(suggestedName()); toast('Passkey added.', 'success'); load(); }
      catch (error) { toast(passkeyError(error), 'error'); add.disabled = false; }
    });
    const revoke = async (kind, item, current) => {
      const ok = await confirmDialog({ title: kind === 'passkeys' ? 'Remove this passkey?' : current ? 'Sign out this browser?' : 'Revoke this session?',
        body: kind === 'passkeys' ? 'Sessions created with it are revoked too.' : 'That browser will need to sign in again.', confirm: kind === 'passkeys' ? 'Remove' : 'Revoke', tone: 'danger' });
      if (!ok) return;
      try {
        await rawApi('/auth/' + kind + '/' + encodeURIComponent(item.id), { method: 'DELETE' });
        if (current) { auth.clearToken(); window.dispatchEvent(new CustomEvent('kordlet:signed-out')); return; }
        toast(kind === 'passkeys' ? 'Passkey removed.' : 'Session revoked.', 'success'); load();
      } catch (error) { toast(error.message, 'error'); }
    };
    root.replaceChildren(
      h('section', { class: 'panel' },
        h('div', { class: 'panel-head' }, h('h2', { text: 'Passkeys' }), add),
        !canAdd ? h('p', { class: 'muted small', text: status.passkeys_enabled ? 'This browser or address cannot create passkeys.' : 'Passkeys are not configured for this controller address (set auth.rp_id and auth.origin).' }) : null,
        keys.length ? h('ul', { class: 'rows' }, keys.map((key) => h('li', { class: 'row' },
          h('div', { class: 'row-main' }, h('strong', { text: key.name || 'Passkey' }),
            h('span', { class: 'muted small', text: 'Added ' + fmtDateTime(key.created_at) + ' · ' + (key.last_used_at ? 'last used ' + fmtDateTime(key.last_used_at) : 'not used yet') })),
          h('button', { class: 'btn ghost sm danger', type: 'button', disabled: keys.length <= 1, title: keys.length <= 1 ? 'Add another passkey before removing your last one.' : null, text: 'Remove', on: { click: () => revoke('passkeys', key, false) } }))))
          : h('p', { class: 'muted', text: 'No passkeys registered yet.' })),
      h('section', { class: 'panel' },
        h('div', { class: 'panel-head' }, h('h2', { text: 'Browser sessions' }), h('button', { class: 'btn sm', type: 'button', on: { click: () => signOut() } }, icon('logout'), h('span', { text: 'Sign out' }))),
        sessions.length ? h('ul', { class: 'rows' }, sessions.map((item) => h('li', { class: 'row' },
          h('div', { class: 'row-main' }, h('strong', { text: item.name || (item.current ? 'This browser' : 'Browser session') }), item.current ? h('span', { class: 'chip success', text: 'Current' }) : null,
            h('span', { class: 'muted small', text: 'Signed in ' + fmtDateTime(item.created_at) + (item.last_seen ? ' · last active ' + fmtDateTime(item.last_seen) : '') })),
          h('button', { class: 'btn ghost sm danger', type: 'button', text: item.current ? 'Sign out' : 'Revoke', on: { click: () => revoke('sessions', item, !!item.current) } }))))
          : h('p', { class: 'muted', text: auth.token ? 'You are using operator-key access in this tab; it does not create a session.' : 'No browser sessions are recorded.' })));
  };
  load();
  return root;
}
