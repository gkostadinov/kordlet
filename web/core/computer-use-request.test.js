import { test } from "node:test";
import assert from "node:assert/strict";
import { createClient } from "./protocol.js";
import {
  allowList,
  appApprovalFacts,
  appDecisionChoices,
  appDecisionRequest,
  approvalNote,
  approvalWorker,
  cardComputerUse,
  cardComputerUseRequest,
  createKeyedSender,
  draftBody,
  draftOf,
  draftWith,
  fieldsOf,
  machineAppsChange,
  normalizeSite,
  parseRequest,
  requestApprovalFacts,
  requestSummary,
  sameAsInForce,
  settleLines,
  validApp,
} from "./computer-use-request.js";
import { APPROVALS, CU, MACHINE, NOW_MS, card } from "../tests/fixtures/computer-use.js";

const ok = (/** @type {any} */ v) => {
  const r = parseRequest(v);
  assert.ok(r.ok, JSON.stringify(r));
  return /** @type {any} */ (r).request;
};
const err = (/** @type {any} */ v) => {
  const r = parseRequest(v);
  assert.ok(!r.ok, `expected a refusal of ${JSON.stringify(v)}`);
  return /** @type {any} */ (r);
};

test("a request is validated and normalized as the controller does", () => {
  assert.deepEqual(
    ok({ level: "desktop", apps: [" Safari ", "safari.app", "com.apple.Notes"], sites: ["HTTPS://Example.com/", "*.github.com", "localhost:3000"] }),
    { level: "desktop", apps: ["Safari", "com.apple.Notes"], sites: ["https://example.com", "*.github.com", "localhost:3000"] },
  );
  assert.deepEqual(ok({ level: "browser", sites: ["example.com", "EXAMPLE.com."] }), { level: "browser", apps: [], sites: ["example.com"] });
  assert.deepEqual(ok({}), { level: "none", apps: [], sites: [] });
  assert.deepEqual(ok({ level: null }), { level: "none", apps: [], sites: [] });
});

test("apps: at most 12, 1 to 128 characters, no *, / or control characters, only with desktop", () => {
  const twelve = Array.from({ length: 12 }, (_, i) => `App ${i}`);
  assert.equal(ok({ level: "desktop", apps: twelve }).apps.length, 12);
  assert.deepEqual(err({ level: "desktop", apps: [...twelve, "One more"] }), { ok: false, error: "A request lists at most 12 apps", field: "apps" });
  const bad = "An app is a macOS app name or bundle id of 1 to 128 characters, without * or control characters";
  for (const app of ["", "  ", "Sa*fari", "/Applications/Safari.app", "a\\b", "Tab\there", "x".repeat(129), "\u0085"]) {
    assert.equal(err({ level: "desktop", apps: [app] }).error, bad, JSON.stringify(app));
    assert.equal(validApp(app), false);
  }
  assert.equal(validApp("é".repeat(128)), true, "characters, not bytes");
  assert.deepEqual(err({ level: "browser", apps: ["Safari"] }), { ok: false, error: "Apps are only for a desktop request", field: "apps" });
  assert.equal(err({ level: "none", apps: ["Safari"] }).error, "Apps are only for a desktop request");
});

test("sites: origins or host patterns, http and https only, no path, query or user info, one whole wildcard label", () => {
  const not = (/** @type {string} */ s) => `${s} is not an origin or host pattern`;
  for (const s of ["https://example.com/path", "example.com?q=1", "user@example.com", "ftp://example.com", "exa mple.com", "-a.com", "example.com:0", "example.com:99999", "example.com:x"]) {
    assert.deepEqual(normalizeSite(s), { ok: false, error: not(s) }, s);
  }
  assert.deepEqual(normalizeSite("foo*.example.com"), { ok: false, error: "A wildcard covers at most one host label, as its whole first label: foo*.example.com" });
  for (const s of ["*.com", "*"]) {
    assert.deepEqual(normalizeSite(s), { ok: false, error: `A wildcard covers at most one host label, with at least two labels after it: ${s}` });
  }
  assert.deepEqual(normalizeSite("http://LOCALHOST:080/"), { ok: true, site: "http://localhost:80" });
  assert.deepEqual(normalizeSite("*.example.co.uk"), { ok: true, site: "*.example.co.uk" });
  const thirteen = Array.from({ length: 13 }, (_, i) => `s${i}.example.com`);
  assert.deepEqual(err({ level: "browser", sites: thirteen }), { ok: false, error: "A request lists at most 12 sites", field: "sites" });
  assert.deepEqual(err({ level: "none", sites: ["example.com"] }), { ok: false, error: "A request with level none lists no sites", field: "sites" });
  assert.equal(err({ level: "browser", sites: ["https://example.com/a"] }).field, "sites");
});

test("the shape is checked too: level, lists of text, no other field", () => {
  assert.equal(err({ level: "full" }).error, "The computer-use level is none, browser or desktop");
  assert.equal(err({ level: "desktop", apps: "Safari" }).error, "apps is a list");
  assert.equal(err({ level: "desktop", sites: [3] }).error, "Each of sites is text");
  assert.equal(err({ level: "desktop", extra: 1 }).error, "A computer-use request has no field extra");
  assert.equal(err(null).error, "A computer-use request is an object with level, apps and sites");
});

test("the editor sends only the lists its level takes, validated, and says which field is wrong", () => {
  assert.deepEqual(fieldsOf("none"), { apps: false, sites: false });
  assert.deepEqual(fieldsOf("browser"), { apps: false, sites: true });
  assert.deepEqual(fieldsOf("desktop"), { apps: true, sites: true });
  assert.deepEqual(draftBody({ level: "desktop", apps: "Safari\n\n com.apple.Notes ", sites: "example.com\n" }), {
    ok: true,
    body: { level: "desktop", apps: ["Safari", "com.apple.Notes"], sites: ["example.com"] },
  });
  assert.deepEqual(draftBody({ level: "browser", apps: "Safari", sites: "example.com" }), { ok: true, body: { level: "browser", apps: [], sites: ["example.com"] } }, "apps typed for Desktop are not sent with Browser");
  assert.deepEqual(draftBody({ level: "none", apps: "Safari", sites: "example.com" }), { ok: true, body: { level: "none", apps: [], sites: [] } });
  assert.deepEqual(draftBody({ level: "browser", apps: "", sites: "https://example.com/login" }), {
    ok: false,
    error: "https://example.com/login is not an origin or host pattern",
    field: "sites",
  });
  assert.equal(draftBody({ level: "desktop", apps: "Sa*fari", sites: "" }).ok, false);
});

test("the editor starts from the request in force and knows when nothing changed", () => {
  const desktop = cardComputerUse(card(CU.desktop), NOW_MS);
  assert.deepEqual(draftOf(desktop), { level: "desktop", apps: "Safari\ncom.apple.Notes", sites: "example.com" });
  assert.deepEqual(draftOf(cardComputerUse(card(CU.none), NOW_MS)), { level: "none", apps: "", sites: "" });
  const body = /** @type {any} */ (draftBody(draftOf(desktop))).body;
  assert.equal(sameAsInForce(body, desktop), true);
  assert.equal(sameAsInForce({ ...body, sites: [] }, desktop), false);
  assert.equal(sameAsInForce({ level: "none", apps: [], sites: [] }, cardComputerUse(card(CU.none), NOW_MS)), true);
});

test("Save is one POST to the card's computer-use route with the body and an Idempotency-Key a retry keeps", async () => {
  assert.deepEqual(cardComputerUseRequest("card 1", { level: "browser", apps: [], sites: ["example.com"] }), {
    method: "POST",
    path: "/api/v2/cards/card%201/computer-use",
    body: { level: "browser", apps: [], sites: ["example.com"] },
  });
  /** @type {{url: string, init: any}[]} */ const seen = [];
  let fail = true;
  const api = createClient({
    fetch: /** @type {any} */ (async (/** @type {string} */ url, /** @type {any} */ init) => {
      seen.push({ url, init });
      if (fail) throw new TypeError("network down");
      return new Response(JSON.stringify(card(CU.browser)), { status: 200 });
    }),
  });
  let n = 0;
  const sender = createKeyedSender((m, p, o) => api.call(m, p, o), () => `key-${++n}-0000`);
  const r = cardComputerUseRequest("card-cu", { level: "browser", apps: [], sites: ["example.com"] });
  await assert.rejects(sender.send(r), /network down/);
  assert.equal(sender.unconfirmed, 1, "a lost answer keeps the key");
  fail = false;
  const answer = await sender.send(r);
  assert.equal(answer.computer_use.state, "in_force");
  assert.equal(sender.unconfirmed, 0);
  for (const { url, init } of seen) {
    assert.equal(url, "/api/v2/cards/card-cu/computer-use");
    assert.equal(init.method, "POST");
    assert.deepEqual(JSON.parse(init.body), { level: "browser", apps: [], sites: ["example.com"] });
  }
  assert.equal(seen[0].init.headers["idempotency-key"], "key-1-0000");
  assert.equal(seen[1].init.headers["idempotency-key"], "key-1-0000");
  await sender.send(r);
  assert.equal(seen[2].init.headers["idempotency-key"], "key-2-0000", "a confirmed request spends its key");
});

test("a refusal for good spends the key; two taps in flight are one request", async () => {
  let calls = 0;
  /** @type {(v: any) => void} */
  let release = () => {};
  const sender = createKeyedSender(
    async () => {
      calls++;
      if (calls === 1) throw Object.assign(new Error("Apps are only for a desktop request"), { status: 400 });
      return new Promise((resolve) => (release = resolve));
    },
    () => "k-00000000",
  );
  const r = cardComputerUseRequest("c", { level: "none", apps: [], sites: [] });
  await assert.rejects(sender.send(r));
  assert.equal(sender.unconfirmed, 0);
  const a = sender.send(r);
  const b = sender.send(r);
  await Promise.resolve();
  await Promise.resolve();
  release({ ok: true });
  assert.deepEqual(await a, await b);
  assert.equal(calls, 2);
});

test("none: no request, nothing waits", () => {
  const v = cardComputerUse(card(CU.none), NOW_MS);
  assert.deepEqual([v.state, v.stateLabel, v.request, v.pending, v.waiting, v.notes.length], ["none", "None", null, null, null, 0]);
  assert.deepEqual(cardComputerUse({}, NOW_MS).state, "none", "a card without computer_use reads as none");
  assert.deepEqual(cardComputerUse({ computer_use: "x" }, NOW_MS).state, "none");
});

test("browser and desktop: the request in force with its apps, sites and who set it", () => {
  const b = cardComputerUse(card(CU.browser), NOW_MS);
  assert.equal(b.state, "in_force");
  assert.equal(b.request?.summary, "Browser · sites https://example.com, *.github.com");
  assert.equal(b.request?.byText, "Set by you, 30 min ago");
  const d = cardComputerUse(card(CU.desktop), NOW_MS);
  assert.deepEqual([d.request?.label, d.request?.apps, d.request?.sites], ["Desktop", ["Safari", "com.apple.Notes"], ["example.com"]]);
  assert.equal(d.request?.summary, "Desktop · apps Safari, com.apple.Notes · sites example.com");
  assert.equal(requestSummary({ level: "desktop", apps: [], sites: [] }), "Desktop");
});

test("a pending request by someone else says who asked, what, and links its approval", () => {
  const v = cardComputerUse(card(CU.pendingRequest), NOW_MS);
  assert.equal(v.state, "pending");
  assert.equal(v.stateLabel, "Waiting");
  assert.equal(v.request?.summary, "Browser · sites example.com", "the request in force stays shown");
  assert.equal(v.pending?.requestedBy, "brain:planner");
  assert.equal(v.pending?.href, "/app/approve.html?id=ap-req-1");
  assert.equal(
    v.pending?.text,
    "brain:planner asked for Desktop · apps Safari, Notes · sites example.com, 3 min ago. It waits for your approval and grants nothing until then.",
  );
});

test("no coverage: the controller's message and which machine lacks what", () => {
  const w = cardComputerUse(card(CU.noCoverage), NOW_MS).waiting;
  assert.equal(w?.reason, "no_coverage");
  assert.equal(w?.message, "No machine has a checked Desktop level for Codex; run Check again on Machines");
  assert.deepEqual(w?.missing.map((m) => m.text), [
    "studio: Codex is Browser only: Screen Recording is not granted to kordlet-worker",
    "air: Codex was not checked yet",
  ]);
  assert.deepEqual([w?.stage, w?.agent, w?.level], ["implement", "Codex", "Desktop"]);
  assert.match(String(w?.hint), /Check again on Machines/);
});

test("waiting for an app approval lists the apps with their state and the approval's link", () => {
  const v = cardComputerUse(card(CU.appsPending), NOW_MS);
  assert.equal(v.waiting?.message, "Waiting for your approval to use Notes on studio");
  assert.deepEqual(
    v.appApprovals.map((a) => [a.app, a.machine, a.stateText, a.href]),
    [
      ["Safari", "studio", "Approved", null],
      ["Notes", "studio", "Waiting for you", "/app/approve.html?id=ap-app-1"],
    ],
  );
  assert.deepEqual(v.declined, []);
});

test("a declined app is named, and a wait with no message says it in plain words", () => {
  const v = cardComputerUse(card(CU.appDeclined), NOW_MS);
  assert.equal(v.waiting?.message, "You declined Notes on studio, so this step runs on another machine");
  assert.deepEqual(v.declined.map((a) => `${a.app} on ${a.machine}`), ["Notes on studio"]);
  const bare = cardComputerUse(card({ ...CU.appDeclined, waiting: { ...CU.appDeclined.waiting, message: "" } }), NOW_MS);
  assert.equal(bare.waiting?.message, "You declined Notes on studio, so this step runs on another machine");
  const pend = cardComputerUse(card({ ...CU.appsPending, waiting: { reason: "apps_pending", names: ["Notes"] } }), NOW_MS);
  assert.equal(pend.waiting?.message, "Waiting for your approval to use Notes on studio");
});

test("an in-session decline reads as a note, newest first, with what the owner can add", () => {
  const v = cardComputerUse(card(CU.note), NOW_MS);
  assert.deepEqual(v.notes.map((n) => [n.text, n.where, n.canAddToCard]), [
    ["Declined site example.org in the implement step", "on studio, 4 min ago", true],
    ["Declined app Preview in the implement step", "on studio, 20 min ago", true],
  ]);
  const draft = draftOf(v);
  assert.deepEqual(draftWith(draft, { kind: "site", name: "example.org" }), { ...draft, sites: "example.com\nexample.org" });
  assert.deepEqual(draftWith(draft, { kind: "app", name: "Preview" }), { ...draft, apps: "Safari\nPreview" });
  assert.deepEqual(draftWith(draft, { kind: "app", name: "safari" }), draft, "already listed");
  const browser = { level: /** @type {const} */ ("browser"), apps: "", sites: "" };
  assert.deepEqual(draftWith(browser, { kind: "app", name: "Preview" }), browser, "the level is never raised");
  const onBrowser = cardComputerUse(card({ ...CU.note, request: { ...CU.note.request, level: "browser", apps: [] } }), NOW_MS);
  assert.deepEqual(onBrowser.notes.map((n) => n.canAddToCard), [true, false]);
  const bad = cardComputerUse(card({ ...CU.none, notes: [{ kind: "file", name: "x" }, { kind: "app" }, null] }), NOW_MS);
  assert.equal(bad.notes.length, 0, "malformed notes are left out");
});

test("an app approval names the card, the machine and the app; its three decisions go to the machine's decide route", () => {
  const a = APPROVALS.app;
  assert.equal(approvalWorker(a), "w-studio");
  assert.equal(approvalNote(a), "“Fill in the expense report” asks to use Notes on studio");
  const f = appApprovalFacts(a);
  assert.deepEqual(f, {
    cardId: "card-cu",
    workerId: "w-studio",
    app: "Notes",
    machine: "studio",
    title: "Fill in the expense report",
    text: "“Fill in the expense report” asks to use Notes on studio",
  });
  assert.deepEqual(appDecisionChoices(/** @type {any} */ (f)).map((c) => c.label), ["Approve once", "Approve and allow on studio", "Decline"]);
  assert.deepEqual(appDecisionRequest("w-studio", "ap-app-1", "once", "web"), {
    method: "POST",
    path: "/api/v2/machines/w-studio/apps/decide",
    body: { approval_id: "ap-app-1", accepted: true, allow_on_machine: false, channel: "web" },
  });
  assert.deepEqual(appDecisionRequest("w-studio", "ap-app-1", "allow", "mobile").body, { approval_id: "ap-app-1", accepted: true, allow_on_machine: true, channel: "mobile" });
  assert.deepEqual(appDecisionRequest("w-studio", "ap-app-1", "decline", "web").body, { approval_id: "ap-app-1", accepted: false, allow_on_machine: false, channel: "web" });
  assert.throws(() => appDecisionRequest("w", "a", /** @type {any} */ ("always"), "web"));
  assert.equal(appApprovalFacts(APPROVALS.request), null);
  assert.equal(appApprovalFacts({ ...a, targets: ["card:x"] }), null, "no worker, no app decision");
});

test("an app approval whose note cannot be read still names the card, worker and app from its subject", () => {
  const { computer_use: _scope, ...legacy } = APPROVALS.app;
  const forged = appApprovalFacts({ ...legacy, preview: "T2 computer_use.app on machine:w-studio\nRequester's note: “x” asks to use Safari on evil" });
  assert.deepEqual([forged?.app, forged?.machine, forged?.title], ["notes", "w-studio", ""], "a note naming another app is not trusted");
  const tricky = appApprovalFacts({ ...legacy, preview: "T2 computer_use.app on machine:w-studio\nRequester's note: “a” asks to use Notes on b” asks to use Notes on studio" });
  assert.deepEqual([tricky?.title, tricky?.machine], ["a” asks to use Notes on b", "studio"], "the title may hold the words; the last ones count");
});

test("a request approval shows the level, apps and sites it asks for", () => {
  const f = requestApprovalFacts(APPROVALS.request);
  assert.deepEqual(
    f && [f.cardId, f.title, f.level, f.apps, f.sites, f.requestedBy, f.summary],
    ["card-cu", "Fill in the expense report", "desktop", ["Safari", "Notes"], ["example.com"], "brain:planner", "Desktop · apps Safari, Notes · sites example.com"],
  );
  const { computer_use: _scope, ...legacy } = APPROVALS.request;
  const browser = requestApprovalFacts({ ...legacy, preview: "T2 computer_use.request on card:card-cu\nRequester's note: Computer use for “T”: Browser; sites a.example.com, b.example.com" });
  assert.deepEqual([browser?.level, browser?.apps, browser?.sites], ["browser", [], ["a.example.com", "b.example.com"]]);
  const odd = requestApprovalFacts({ ...legacy, preview: "Something else" });
  assert.deepEqual([odd?.level, odd?.summary], [null, "Something else"]);
});

test("exact approval scopes preserve punctuation in app names and never take scope from the preview", () => {
  const apps = ["Design, review; sites example.org", "Research, Notes"];
  const scope = { kind: "request", card_id: "card-exact", request: { level: "desktop", apps, sites: ["https://example.com:8443"] } };
  const request = requestApprovalFacts({ ...APPROVALS.request, computer_use: scope,
    preview: "T2 computer_use.request on card:card-cu\nRequester's note: Computer use for “Title”: None" });
  assert.deepEqual(request && [request.cardId, request.level, request.apps, request.sites],
    ["card-exact", "desktop", apps, ["https://example.com:8443"]]);
  const app = appApprovalFacts({ ...APPROVALS.app, computer_use: { kind: "app", card_id: "card-exact", worker_id: "w-studio",
    machine: "Exact machine", app: apps[0], job_id: "job-1" },
    preview: "T2 computer_use.app on machine:w-studio\nRequester's note: “Title” asks to use Safari on evil" });
  assert.deepEqual(app && [app.cardId, app.workerId, app.machine, app.app], ["card-exact", "w-studio", "Exact machine", apps[0]]);
  for (const computer_use of [null, {}, { kind: "request", card_id: "card-cu", request: { level: "warp" } }]) {
    assert.equal(requestApprovalFacts({ ...APPROVALS.request, computer_use }), null, "a present bad scope never uses the preview");
    assert.equal(appApprovalFacts({ ...APPROVALS.app, computer_use }), null);
  }
});

test("a machine's allow-list and the agents that settle ahead of time", () => {
  assert.deepEqual(allowList(MACHINE), ["Safari", "com.apple.Notes", "Preview"]);
  assert.deepEqual(allowList({ apps: ["ok", 3, "", null] }), ["ok"]);
  assert.deepEqual(allowList({}), []);
  assert.deepEqual(settleLines(MACHINE).map((l) => l.text), [
    "Claude Code approves listed sites ahead of time",
    "Codex approves listed apps and sites ahead of time",
  ]);
  assert.deepEqual(settleLines({ computer_use_settle: { omp: { apps: false, sites: false } } }).map((l) => l.text), ["oh-my-pi agent cannot approve apps or sites ahead of time"]);
});

test("the allow-list editor checks each change and sends it to the machine's apps route", () => {
  const cur = allowList(MACHINE);
  assert.deepEqual(machineAppsChange("w-studio", "studio", cur, "add", [" Mail "]), {
    ok: true,
    request: { method: "POST", path: "/api/v2/machines/w-studio/apps", body: { action: "add", apps: ["Mail"] } },
  });
  assert.deepEqual(machineAppsChange("w-studio", "studio", cur, "remove", ["Preview"]), {
    ok: true,
    request: { method: "POST", path: "/api/v2/machines/w-studio/apps", body: { action: "remove", apps: ["Preview"] } },
  });
  assert.deepEqual(machineAppsChange("w 1", "studio", cur, "set", []).ok && /** @type {any} */ (machineAppsChange("w 1", "studio", cur, "set", [])).request.path, "/api/v2/machines/w%201/apps");
  assert.deepEqual(machineAppsChange("w", "studio", cur, "add", ["safari.app"]), { ok: false, error: "safari.app is already allowed on studio." });
  assert.deepEqual(machineAppsChange("w", "studio", cur, "add", [""]), { ok: false, error: "Type an app name or bundle id first." });
  assert.equal(/** @type {any} */ (machineAppsChange("w", "studio", cur, "add", ["/Applications/Mail.app"])).error.startsWith("An app is a macOS app name"), true);
  assert.deepEqual(machineAppsChange("w", "studio", cur, "remove", ["Mail"]), { ok: false, error: "Mail is not allowed on studio." });
  const full = Array.from({ length: 64 }, (_, i) => `App ${i}`);
  assert.deepEqual(machineAppsChange("w", "studio", full, "add", ["Mail"]), { ok: false, error: "A machine allows at most 64 apps." });
});

test("an allow-list change through the client carries an Idempotency-Key that a retry keeps", async () => {
  /** @type {any[]} */ const seen = [];
  let fail = true;
  const api = createClient({
    fetch: /** @type {any} */ (async (/** @type {string} */ url, /** @type {any} */ init) => {
      seen.push({ url, init });
      return fail
        ? new Response("{}", { status: 503 })
        : new Response(JSON.stringify({ ok: true, worker_id: "w-studio", apps: [...allowList(MACHINE), "Mail"] }), { status: 200 });
    }),
  });
  const sender = createKeyedSender((m, p, o) => api.call(m, p, o), () => `k-${seen.length}-aaaaaaaa`);
  const change = /** @type {any} */ (machineAppsChange("w-studio", "studio", allowList(MACHINE), "add", ["Mail"])).request;
  await assert.rejects(sender.send(change));
  fail = false;
  const answer = await sender.send(change);
  assert.deepEqual(answer.apps.at(-1), "Mail");
  assert.equal(seen[0].init.headers["idempotency-key"], seen[1].init.headers["idempotency-key"]);
  assert.deepEqual(JSON.parse(seen[1].init.body), { action: "add", apps: ["Mail"] });
});
