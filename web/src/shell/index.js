// The shell of mission control: the frame every area mounts into, the navigation, the stream banner, the cached
// last state, and passkey sign-in (BUILD_PLAN P10-02).
//
// Offline and caching policy: the shell and the last board render from the browser's cache at once; when the stream
// is down a banner says so and since when; an action is sent at once or fails visibly, and nothing is queued
// silently to be sent later.

const CACHE_KEY = "kordlet.cards.v1";

/** Reads `key` from local storage; `null` when storage is unavailable. @param {string} key */
export function load(key) {
  try {
    return globalThis.localStorage?.getItem(key) ?? null;
  } catch {
    return null;
  }
}

/** @param {string} key @param {string} value */
export function save(key, value) {
  try {
    globalThis.localStorage?.setItem(key, value);
  } catch {
    // Storage full or blocked: the cache is a convenience, never a requirement.
  }
}

/** The board as it was last seen, for an instant first render. @returns {import("../../core/types").CardView[]} */
export function cachedCards() {
  const text = load(CACHE_KEY);
  if (!text) return [];
  try {
    const cards = JSON.parse(text);
    return Array.isArray(cards) ? cards : [];
  } catch {
    return [];
  }
}

/**
 * Creates an element. @param {string} tag @param {Record<string, string>} [attrs] @param {(Node | string)[]} [kids]
 * @returns {HTMLElement}
 */
export function el(tag, attrs = {}, kids = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "text") node.textContent = v;
    else node.setAttribute(k, v);
  }
  for (const kid of kids) node.append(kid);
  return node;
}

/** The region of an area. @param {import("../../app.js").App} app @param {string} name */
export function region(app, name) {
  return /** @type {HTMLElement | null} */ (app.root?.querySelector(`[data-region="${name}"]`) ?? null);
}

/** Shows a short message at the bottom of the page. @param {import("../../app.js").App} app @param {string} text */
export function toast(app, text, tone = "info") {
  const host = app.root?.querySelector(".toasts");
  if (!host) return;
  const t = el("div", { class: `toast toast-${tone}`, role: "status", text });
  host.append(t);
  setTimeout(() => t.remove(), 6000);
}

// ---------------------------------------------------------------------------------------------- passkey sign-in

/** @param {string} value */
function b64decode(value) {
  const base64 = value.replace(/-/g, "+").replace(/_/g, "/");
  return Uint8Array.from(atob(base64 + "=".repeat((4 - (base64.length % 4)) % 4)), (c) => c.charCodeAt(0)).buffer;
}

/** @param {ArrayBuffer} value */
function b64encode(value) {
  let binary = "";
  for (const byte of new Uint8Array(value)) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** WebAuthn request options from their JSON form. @param {any} options */
export function requestOptions(options) {
  const P = /** @type {any} */ (globalThis.PublicKeyCredential);
  if (P && typeof P.parseRequestOptionsFromJSON === "function") return P.parseRequestOptionsFromJSON(options);
  const out = { ...options, challenge: b64decode(options.challenge) };
  if (options.allowCredentials) {
    out.allowCredentials = options.allowCredentials.map((/** @type {any} */ c) => ({ ...c, id: b64decode(c.id) }));
  }
  return out;
}

/** An assertion in its JSON form. @param {any} credential */
export function credentialJSON(credential) {
  if (typeof credential.toJSON === "function") return credential.toJSON();
  /** @type {any} */
  const out = { id: credential.id, rawId: b64encode(credential.rawId), type: credential.type, response: {},
    clientExtensionResults: credential.getClientExtensionResults() };
  for (const key of ["clientDataJSON", "authenticatorData", "signature", "userHandle"]) {
    const value = credential.response[key];
    if (value) out.response[key] = b64encode(value);
  }
  return out;
}

/** Signs in with a passkey through v1's ceremony; throws with a sentence on failure. */
export async function signIn() {
  /** @param {string} path @param {unknown} body */
  const post = async (path, body) => {
    const r = await fetch(`/api/v1/auth/${path}`, {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    const data = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(typeof data.error === "string" ? data.error : "Sign-in failed");
    return data;
  };
  const begin = await post("login/begin", {});
  const credential = await navigator.credentials.get({ publicKey: requestOptions(begin.publicKey) });
  if (!credential) throw new Error("No passkey was provided.");
  await post("login/complete", { challenge_id: begin.challenge_id, credential: credentialJSON(credential) });
}

// ---------------------------------------------------------------------------------------------------- the frame

export const AREAS = [
  ["chat", "Chat"],
  ["brainstorm", "Brainstorms"],
  ["inbox", "Needs you"],
  ["board", "Board"],
  ["approvals", "Approvals"],
  ["landing", "Landing"],
  ["quota", "Quota"],
  ["memory", "Memory"],
  ["learning", "Learning"],
  ["campaigns", "Campaigns"],
  ["machines", "Machines"],
  ["settings", "Settings"],
];

/** @param {import("../../app.js").App} app */
export function register(app) {
  const root = app.root;
  if (!root) return;
  const nav = el("nav", { class: "nav", "aria-label": "Areas" });
  for (const [name, label] of AREAS) {
    const button = el("button", { type: "button", "data-go": name }, [label]);
    if (name === "inbox") button.append(el("span", { class: "badge", "data-badge": "inbox", text: "" }));
    button.addEventListener("click", () => show(name));
    nav.append(button);
  }
  const banner = el("div", { class: "banner", role: "status", hidden: "" });
  const signin = el("section", { class: "signin", hidden: "" }, [
    el("h1", { text: "Kordlet" }),
    el("p", { text: "Sign in with your passkey to open mission control." }),
  ]);
  const signinButton = el("button", { type: "button", class: "primary", text: "Sign in with a passkey" });
  const signinError = el("p", { class: "error", role: "alert", text: "" });
  signin.append(signinButton, signinError);
  signinButton.addEventListener("click", async () => {
    signinError.textContent = "";
    try {
      await signIn();
      signin.hidden = true;
      app.store.emit("signed-in", "*");
    } catch (e) {
      signinError.textContent = e instanceof Error ? e.message : String(e);
    }
  });
  const main = el("main", { class: "regions" });
  for (const [name] of AREAS) main.append(el("section", { class: `region region-${name}`, "data-region": name }));
  root.append(
    el("header", { class: "top" }, [el("span", { class: "brand", text: "Kordlet" }), nav]),
    banner,
    signin,
    main,
    el("div", { class: "toasts", "aria-live": "polite" }),
  );

  /** @param {string} name */
  function show(name) {
    for (const r of root?.querySelectorAll("[data-region]") ?? []) {
      r.toggleAttribute("data-active", r.getAttribute("data-region") === name);
    }
    for (const b of nav.querySelectorAll("button")) {
      b.toggleAttribute("aria-current", b.getAttribute("data-go") === name);
    }
    save("kordlet.area", name);
    app.store.emit("area", name);
  }
  show(load("kordlet.area") ?? "chat");
  // Another area (the command palette) asks to show one.
  app.store.subscribe((what, name) => {
    if (what === "go" && AREAS.some(([n]) => n === name)) show(name);
  });

  /** @type {Date | null} */
  let downSince = null;
  let saving = false;
  app.store.subscribe((what) => {
    if (what === "stream" || what === "area" || what === "go" || what === "delta") return;
    if (what === "signed-out") {
      signin.hidden = false;
      return;
    }
    if (!saving) {
      saving = true;
      setTimeout(() => {
        saving = false;
        save(CACHE_KEY, JSON.stringify([...app.store.cards.values()]));
      }, 500);
    }
  });
  app.store.subscribe((what, state) => {
    if (what !== "stream") return;
    if (state === "open") {
      downSince = null;
      banner.hidden = true;
      root.removeAttribute("data-offline");
      return;
    }
    downSince ??= new Date();
    banner.hidden = false;
    root.setAttribute("data-offline", "");
    const at = downSince.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    banner.textContent = `The live stream is down since ${at}. This is the last state seen; actions are sent at once or fail, never queued.`;
  });
}
