// The page's entry: builds the app on #app, renders the last cached board at once, then signs in if needed and
// starts. Nothing here runs inline in the page, so the CSP keeps `script-src 'self'`.

import { createApp } from "./app.js";
import { ApiError } from "./core/protocol.js";
import { cachedCards } from "./src/shell/index.js";

const root = document.getElementById("app");
const app = createApp({ root });
const cached = cachedCards();
if (cached.length) app.store.load(cached, null);

async function start() {
  try {
    await app.start();
    root?.setAttribute("data-state", "ready");
  } catch (e) {
    if (e instanceof ApiError && (e.status === 401 || e.status === 403)) {
      root?.setAttribute("data-state", "signed-out");
      app.store.emit("signed-out", "*");
    } else {
      root?.setAttribute("data-state", "offline");
      app.store.emit("stream", "retrying");
    }
  }
}

app.store.subscribe((what) => {
  if (what === "signed-in") void start();
});
void start();
