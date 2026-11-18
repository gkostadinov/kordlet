// Kordlet's bridge to a local Paseo daemon (the `paseo-bridge` driver of kordlet-exec).
//
// The driver writes this file into a private directory of the session and runs it with the configured Node. The
// bridge loads the installed Paseo client from the configured package directory, connects to the local daemon with
// the daemon's local credential (as the Paseo CLI does), creates ONE agent, streams that agent's timeline as JSON
// lines on standard output and reads JSON-line commands on standard input.
//
// It never starts, stops or reconfigures the daemon, never writes into the Paseo home, never approves a permission
// request, and never deletes the agent: the agent stays in the Paseo app. Everything it prints is data for the
// driver, never instructions.
//
// Input lines: start{...} (first, exactly once), steer{id, text, interrupt}, note{id, text}, interrupt, stop.
// Standard input closing while the agent is idle ends the session. A stop (or standard input closing) before the
// prompt was sent ends the session without prompting the agent (`done` status `cancelled`). However the session ends,
// the agent is cancelled first, so nothing the bridge sent keeps running without it.
//
// Output lines: started, session, turn_start, assistant_delta, assistant, reasoning_delta, reasoning, tool, notice,
// permission_request, permission_denied, usage, turn_end, steer_result, idle, error, done.
//
// A read-only stage runs in the provider's planning mode, where Claude proposes its plan in an ExitPlanMode
// permission request. The bridge denies it and asks for the plan as plain text; the proposed plan is the session's
// answer unless the agent's later text is at least as long.
//
// Exit codes: 0 done; 1 failed; 2 bad start or missing package; 3 daemon unreachable; 4 daemon refused the
// credential; 5 deadline; 6 the daemon refused to create the agent.

import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { isAbsolute, join } from "node:path";
import { readFileSync, realpathSync, statSync } from "node:fs";
import { randomUUID } from "node:crypto";
import { createInterface } from "node:readline";

const EXIT = { ok: 0, failed: 1, config: 2, unreachable: 3, auth: 4, deadline: 5, create: 6 };
const TEXT_LIMIT = 100000;
const OUTPUT_LIMIT = 8000;
const NOTE_LIMIT = 2000;
const TITLE_LIMIT = 200;
const SETTLE_MS = 300;
const CONNECT_MS = 15000;
// How long placing the session's workspace in its project may take before the session starts without it.
const PLACE_MS = 10_000;
const CANCEL_MS = 3000;
const ARCHIVE_MS = 1500;
const CLOSE_MS = 1000;
const PERMISSION_MS = 30000;
const PERMISSION_POLL_MS = 250;
// How long a message the daemon accepted may take to start its turn before the daemon's "idle" is trusted.
const TURN_START_MS = 10000;
const DENY_MESSAGE =
  "This agent runs unattended for Kordlet, which grants no permission requests. Continue without this action, or explain in your answer why it is needed.";
const PLAN_DENY_MESSAGE =
  "Kordlet runs this stage read-only and unattended, so plan mode is not left and the plan is not approved here. Do not call ExitPlanMode again: answer with the complete plan as plain text.";

// ------------------------------------------------------------------------------------------------- output

let exiting = false;

function emit(line) {
  if (exiting) return;
  try {
    process.stdout.write(`${JSON.stringify(line)}\n`);
  } catch {
    // The driver is gone; nothing more to say.
  }
}

function clip(text, limit, tail = false) {
  const value = typeof text === "string" ? text : text == null ? "" : String(text);
  if (value.length <= limit) return value;
  return tail ? value.slice(value.length - limit) : value.slice(0, limit);
}

function json(value) {
  try {
    return JSON.stringify(value ?? null) ?? "null";
  } catch {
    return String(value);
  }
}

function message(error) {
  if (error && typeof error === "object" && "message" in error) return String(error.message);
  return String(error);
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function withTimeout(promise, ms) {
  return Promise.race([
    promise,
    new Promise((_, reject) => setTimeout(() => reject(new Error("timed out")), ms)),
  ]);
}

async function exit(code) {
  if (exiting) return;
  await new Promise((resolve) => {
    try {
      process.stdout.write("", resolve);
    } catch {
      resolve();
    }
  });
  exiting = true;
  process.exit(code);
}

// ------------------------------------------------------------------------------------------------- input

let startResolve;
const started = new Promise((resolve) => {
  startResolve = resolve;
});
const queue = [];
let wake = null;
let inputClosed = false;
let state = "starting"; // starting | running | idle | closing

// Never leaves "closing": once the session is closing, nothing may start or prompt the agent again.
function setState(next) {
  if (state !== "closing") state = next;
}

function closing() {
  return state === "closing";
}

function notify() {
  const w = wake;
  wake = null;
  if (w) w();
}

const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on("line", (line) => {
  let command;
  try {
    command = JSON.parse(line);
  } catch {
    emit({ type: "notice", level: "warning", message: "An input line that is not JSON was ignored." });
    return;
  }
  if (!command || typeof command !== "object") return;
  if (command.type === "start") {
    startResolve(command);
    return;
  }
  if (state === "idle") {
    queue.push(command);
    notify();
  } else if (state === "running") {
    void act(command);
  } else if (state === "starting") {
    queue.push(command);
  }
});
input.on("close", () => {
  inputClosed = true;
  startResolve(null);
  notify();
});

function nextCommand() {
  return new Promise((resolve) => {
    const take = () => {
      if (queue.length > 0) resolve(queue.shift());
      else if (inputClosed) resolve(null);
      else wake = take;
    };
    take();
  });
}

// ------------------------------------------------------------------------------------------------- session

let client = null;
let agentId = null;
let subscription = null;
let archiveOnClose = false;
let denyPermissions = true;
let connectionLost = false;
let turnActive = false;
let turnsStarted = 0;
// A turn ended (or was cancelled) since the last message the daemon accepted.
let turnEndedSinceSend = true;
// The last message the daemon accepted, until its turn starts: {behavior, until}.
let awaitedTurn = null;
let inflight = 0;
let lastAssistant = "";
let assistantSeq = 0;
// The plan a planning-mode agent proposed in a permission request the bridge denied (Claude's ExitPlanMode), and the
// number of assistant texts seen when it was proposed.
let planText = "";
let planSeq = 0;
const pending = new Set();
const answered = new Set();
let textKind = null;
let textId = null;
let textBuffer = "";

function flushText() {
  if (textKind && textBuffer.trim().length > 0) {
    emit({ type: textKind, text: clip(textBuffer, TEXT_LIMIT) });
    if (textKind === "assistant") {
      lastAssistant = textBuffer;
      assistantSeq += 1;
    }
  }
  textKind = null;
  textId = null;
  textBuffer = "";
}

// The session's answer: the last assistant text, or the plan the agent proposed when nothing after it says as much.
function finalText() {
  if (!planText.trim()) return lastAssistant;
  const after = assistantSeq > planSeq ? lastAssistant : "";
  return after.trim().length >= planText.trim().length ? after : planText;
}

function appendText(kind, text, id) {
  if (typeof text !== "string" || text.length === 0) return;
  if (textKind !== kind || (id && textId && id !== textId)) flushText();
  textKind = kind;
  textId = id ?? textId;
  textBuffer = clip(textBuffer + text, TEXT_LIMIT * 2, true);
  emit({ type: `${kind}_delta`, text: clip(text, TEXT_LIMIT) });
}

// ------------------------------------------------------------------------------------------------- usage
//
// Providers report usage differently, and Kordlet adds up every `usage` line it gets: Claude reports the turn's usage
// on `turn_completed`; Codex reports each model call's own usage (`last`) on `usage_updated`, so the turn's is their
// sum; oh-my-pi reports the session's running totals on `usage_updated`, so each line is the growth since the last.

const USAGE_KEYS = ["inputTokens", "cachedInputTokens", "outputTokens", "totalCostUsd"];
let usageMode = "turn"; // turn | per_call | cumulative
const usage = { sum: null, latest: null, reported: null, sawUpdate: false };

function number(value) {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function addUsage(left, right) {
  const out = { ...(left ?? {}) };
  for (const key of USAGE_KEYS) {
    const v = number(right?.[key]);
    if (v !== undefined) out[key] = (out[key] ?? 0) + v;
  }
  return out;
}

function growth(total) {
  if (!total || typeof total !== "object") return null;
  const out = {};
  for (const key of USAGE_KEYS) {
    const v = number(total[key]);
    if (v !== undefined) out[key] = Math.max(0, v - (number(usage.reported?.[key]) ?? 0));
  }
  usage.reported = { ...(usage.reported ?? {}), ...total };
  return out;
}

function onUsageUpdated(update) {
  if (!update || typeof update !== "object") return;
  usage.sawUpdate = true;
  if (usageMode === "per_call") usage.sum = addUsage(usage.sum, update);
  else usage.latest = update;
}

// The usage of the turn that just ended.
function takeTurnUsage(eventUsage) {
  if (usageMode === "per_call") {
    const taken = usage.sum ?? (usage.sawUpdate ? null : eventUsage);
    usage.sum = null;
    return taken;
  }
  if (usageMode === "cumulative") return growth(eventUsage ?? usage.latest);
  const taken = eventUsage ?? usage.latest;
  usage.latest = null;
  return taken;
}

// Usage reported after its turn ended (oh-my-pi publishes its final totals after `turn_completed`).
function takeLateUsage() {
  if (usageMode === "per_call") {
    const taken = usage.sum;
    usage.sum = null;
    return taken;
  }
  if (usageMode === "cumulative") return growth(usage.latest);
  return null;
}

function usageLine(value) {
  if (!value || typeof value !== "object") return null;
  const line = {
    type: "usage",
    input_tokens: number(value.inputTokens),
    cached_input_tokens: number(value.cachedInputTokens),
    output_tokens: number(value.outputTokens),
    total_cost_usd: number(value.totalCostUsd),
  };
  return Object.values(line).some((v) => typeof v === "number" && v > 0) ? line : null;
}

function emitUsage(value) {
  const line = usageLine(value);
  if (line) emit(line);
}

// ------------------------------------------------------------------------------------------------- timeline

function toolInput(detail) {
  const d = detail && typeof detail === "object" ? detail : {};
  const field = (value) => clip(value ?? "", OUTPUT_LIMIT);
  switch (d.type) {
    case "shell":
      return { command: field(d.command) };
    case "read":
    case "edit":
    case "write":
      return { file_path: field(d.filePath) };
    case "search":
      return { pattern: field(d.query) };
    case "fetch":
      return { url: field(d.url) };
    case "sub_agent":
      return { description: field(d.description ?? d.subAgentType) };
    case "plan":
      return { plan: field(d.text) };
    case "plain_text":
      return { text: field(d.text ?? d.label) };
    case "worktree_setup":
      return { path: field(d.worktreePath) };
    case "unknown": {
      // Whatever the tool took, bounded: an input too large to pass whole is passed as clipped JSON text.
      const text = json(d.input);
      const whole = d.input && typeof d.input === "object" && !Array.isArray(d.input) && text.length <= OUTPUT_LIMIT;
      return whole ? d.input : { input: clip(text, OUTPUT_LIMIT) };
    }
    default:
      return {};
  }
}

function toolOutput(item) {
  const d = item.detail && typeof item.detail === "object" ? item.detail : {};
  let out = "";
  switch (d.type) {
    case "shell":
      out = d.output ?? "";
      break;
    case "edit":
      out = d.unifiedDiff ?? "";
      break;
    case "search":
      out = d.content ?? (Array.isArray(d.filePaths) ? d.filePaths.join("\n") : "");
      break;
    case "fetch":
      out = d.result ?? "";
      break;
    case "sub_agent":
      out = d.log ?? "";
      break;
    case "plain_text":
      out = d.text ?? "";
      break;
    case "unknown":
      out = d.output == null ? "" : typeof d.output === "string" ? d.output : JSON.stringify(d.output);
      break;
    default:
      out = "";
  }
  if (item.status === "failed" && item.error != null) {
    const error = typeof item.error === "string" ? item.error : JSON.stringify(item.error);
    out = out ? `${out}\n${error}` : error;
  }
  return clip(out, OUTPUT_LIMIT, true);
}

function onItem(item, turnId) {
  if (!item || typeof item !== "object") return;
  switch (item.type) {
    case "assistant_message":
      appendText("assistant", item.text, item.messageId ?? turnId);
      return;
    case "reasoning":
      appendText("reasoning", item.text, turnId);
      return;
    default:
      break;
  }
  flushText();
  switch (item.type) {
    case "tool_call":
      emit({
        type: "tool",
        call_id: clip(item.callId ?? "", 200),
        name: clip(item.name ?? "tool", 200),
        kind: item.detail?.type ?? "unknown",
        status: item.status ?? "running",
        input: toolInput(item.detail),
        output: toolOutput(item),
      });
      return;
    case "todo":
      emit({
        type: "tool",
        call_id: "paseo-todo",
        name: "TodoWrite",
        kind: "todo",
        status: "completed",
        input: {
          todos: (Array.isArray(item.items) ? item.items : []).slice(0, 100).map((t) => ({
            content: clip(t?.text ?? "", 500),
            status: t?.completed ? "completed" : t?.status ?? "pending",
          })),
        },
        output: "",
      });
      return;
    case "error":
      emit({ type: "notice", level: "error", message: clip(item.message, NOTE_LIMIT) });
      return;
    case "notification":
      emit({ type: "notice", level: item.level ?? "info", message: clip(item.message, NOTE_LIMIT) });
      return;
    default:
      return; // user messages echo what was sent; compaction and plugin items are the app's
  }
}

function requestIdOf(request) {
  const id = request?.id;
  if (typeof id === "string" && id.length > 0) return id;
  if (typeof id === "number" && Number.isFinite(id)) return String(id);
  return null;
}

function isPlanRequest(request) {
  return request.kind === "plan" || request.name === "ExitPlanMode";
}

// The plan a planning-mode request carries: Claude's ExitPlanMode puts it in `metadata.planText` and `input.plan`.
function capturePlan(request) {
  const found = [request.metadata?.planText, request.input?.plan, request.detail?.type === "plan" ? request.detail.text : null].find(
    (v) => typeof v === "string" && v.trim().length > 0,
  );
  if (!found) return;
  flushText(); // what the agent wrote before proposing the plan is not an answer to the denial
  planText = clip(found, TEXT_LIMIT);
  planSeq = assistantSeq;
}

async function onPermission(request) {
  if (!request || typeof request !== "object") return;
  const id = requestIdOf(request);
  if (id !== null && answered.has(id)) return;
  const plan = isPlanRequest(request);
  if (plan) capturePlan(request);
  if (id === null) {
    emit({ type: "notice", level: "warning", message: "A permission request without an id could not be answered." });
    return;
  }
  answered.add(id);
  pending.add(id);
  emit({
    type: "permission_request",
    request_id: clip(id, 200),
    name: clip(request.name ?? "", 200),
    kind: clip(request.kind ?? "other", 40),
    title: clip(request.title ?? "", 400),
    description: clip(request.description ?? "", NOTE_LIMIT),
    answered: denyPermissions ? "denied" : "left_to_owner",
  });
  if (!denyPermissions) return;
  const text = plan ? PLAN_DENY_MESSAGE : DENY_MESSAGE;
  try {
    await withTimeout(client.respondToPermission(agentId, id, { behavior: "deny", message: text, interrupt: false }), PERMISSION_MS);
    emit({ type: "permission_denied", request_id: clip(id, 200) });
  } catch (error) {
    await fail("permission_unanswered", `The permission request could not be denied: ${message(error)}`, EXIT.failed);
  }
}

function onEvent(event) {
  if (!event || typeof event !== "object") return;
  switch (event.type) {
    case "thread_started":
      if (typeof event.sessionId === "string") emit({ type: "session", session_id: event.sessionId });
      return;
    case "turn_started":
      flushText();
      turnActive = true;
      turnsStarted += 1;
      awaitedTurn = null;
      planText = "";
      emit({ type: "turn_start" });
      return;
    case "usage_updated":
      onUsageUpdated(event.usage);
      return;
    case "turn_completed":
    case "turn_failed":
    case "turn_canceled": {
      flushText();
      turnActive = false;
      turnEndedSinceSend = true;
      // A steer joins the running turn, so that turn's end answers it; an interrupting message's turn is still to come.
      if (event.type !== "turn_canceled" && awaitedTurn && awaitedTurn.behavior !== "interrupt") awaitedTurn = null;
      emitUsage(takeTurnUsage(event.usage));
      const status =
        event.type === "turn_completed" ? "completed" : event.type === "turn_failed" ? "failed" : "canceled";
      const line = { type: "turn_end", status };
      if (event.type === "turn_failed") {
        line.error = clip(event.error ?? "", 4000);
        if (typeof event.code === "string") line.code = event.code;
      }
      if (event.type === "turn_canceled") line.reason = clip(event.reason ?? "", NOTE_LIMIT);
      emit(line);
      return;
    }
    case "timeline":
      onItem(event.item, event.turnId);
      return;
    case "permission_requested":
      void onPermission(event.request);
      return;
    case "permission_resolved": {
      const id = requestIdOf({ id: event.requestId });
      if (id !== null) pending.delete(id);
      return;
    }
    default:
      return; // mode, model and thinking changes and attention notices are the app's
  }
}

function onTimeline(update) {
  if (!update || typeof update !== "object") return;
  switch (update.type) {
    case "agent_stream":
      onEvent(update.payload?.event);
      return;
    case "agent.timeline.replacement":
      emit({ type: "notice", level: "warning", message: "Paseo replaced the agent's timeline." });
      return;
    case "agent.timeline.subscription_restored":
      emit({ type: "notice", level: "warning", message: "The timeline stream was restored; events may be missing." });
      return;
    case "agent.timeline.error":
      emit({ type: "notice", level: "error", message: clip(update.payload?.error ?? "timeline error", NOTE_LIMIT) });
      return;
    default:
      return;
  }
}

// Sends one message to the agent. Until its turn starts (or, for a steer that joins the running turn, until that turn
// ends), the daemon's "idle" is not trusted: an interrupting message cancels the running turn before the daemon starts
// the one that replaces it.
async function deliver(text, behavior) {
  const mark = { behavior: behavior ?? null, until: Date.now() + TURN_START_MS };
  const endedBefore = turnEndedSinceSend;
  awaitedTurn = mark;
  turnEndedSinceSend = false;
  inflight += 1;
  try {
    await client.sendMessage(agentId, text, behavior ? { activeTurnBehavior: behavior } : {});
  } catch (error) {
    if (awaitedTurn === mark) awaitedTurn = null;
    turnEndedSinceSend = endedBefore;
    throw error;
  } finally {
    inflight -= 1;
  }
}

async function send(text, behavior, id) {
  if (closing()) return;
  try {
    await deliver(text, behavior);
    emit({ type: "steer_result", id: id ?? null, accepted: true });
  } catch (error) {
    emit({ type: "steer_result", id: id ?? null, accepted: false, error: clip(message(error), NOTE_LIMIT) });
  }
}

async function act(command) {
  switch (command.type) {
    case "steer":
      if (typeof command.text === "string" && command.text.trim())
        await send(command.text, command.interrupt ? "interrupt" : "steer", command.id);
      return;
    case "note":
      if (typeof command.text === "string" && command.text.trim()) await send(command.text, "interrupt", command.id);
      return;
    case "interrupt":
      try {
        await withTimeout(client.cancelAgent(agentId), CANCEL_MS);
      } catch (error) {
        emit({ type: "notice", level: "warning", message: clip(`The interrupt was not taken: ${message(error)}`, NOTE_LIMIT) });
      }
      return;
    case "stop":
      await close("stopped", EXIT.ok);
      return;
    default:
      emit({ type: "notice", level: "warning", message: "An unknown command was ignored." });
  }
}

async function cancelAgent() {
  try {
    await withTimeout(client.cancelAgent(agentId), CANCEL_MS);
  } catch {
    // An idle agent has nothing to cancel.
  }
}

async function until(condition, ms) {
  const end = Date.now() + ms;
  while (!condition() && Date.now() < end) await sleep(50);
}

// Ends the session. The agent is always cancelled (a no-op when it is idle), so nothing the bridge sent keeps running
// once the bridge is gone: a message still on its way is let through first and its turn cancelled once it starts.
async function close(status, code) {
  if (closing()) return;
  state = "closing";
  flushText();
  if (client && agentId && !connectionLost) {
    await until(() => inflight === 0, CANCEL_MS);
    await cancelAgent();
    if (awaitedTurn || inflight > 0) {
      await until(() => awaitedTurn === null && inflight === 0, CANCEL_MS);
      await cancelAgent();
    }
    if (archiveOnClose) {
      try {
        await withTimeout(client.archiveAgent(agentId), ARCHIVE_MS);
      } catch {
        // The archive request was sent; the daemon does not always confirm it.
      }
    }
  }
  emitUsage(takeLateUsage());
  emit({ type: "done", status, agent_id: agentId, final_text: clip(finalText(), TEXT_LIMIT) });
  try {
    if (subscription) subscription();
  } catch {
    // Already released.
  }
  try {
    if (client) await withTimeout(client.close(), CLOSE_MS);
  } catch {
    // The connection is going away either way.
  }
  await exit(code);
}

async function fail(code, text, exitCode) {
  if (closing()) return;
  emit({ type: "error", code, message: clip(text, 4000) });
  await close("failed", exitCode);
}

async function permissionsSettled() {
  const end = Date.now() + PERMISSION_MS;
  while (pending.size > 0 && !closing() && (Date.now() < end || !denyPermissions)) await sleep(PERMISSION_POLL_MS);
  if (pending.size > 0 && denyPermissions) {
    await fail("permission_unanswered", "A permission request stayed open after it was denied.", EXIT.failed);
  }
}

// The daemon says the agent is idle but the stream never ended its turn: end it as the daemon reports it, so a turn
// that finished is not read as one that did not.
function endTurnFromDaemon(result) {
  const status = result?.status === "idle" ? "completed" : result?.status === "error" ? "failed" : null;
  if (status === null) return;
  flushText();
  turnActive = false;
  turnEndedSinceSend = true;
  emitUsage(takeTurnUsage(null));
  const line = { type: "turn_end", status, from_daemon: true };
  if (status === "failed") line.error = clip(result.error ?? "", 4000);
  emit(line);
}

async function waitIdle() {
  let quiet = 0;
  for (;;) {
    if (closing()) return null;
    const startedBefore = turnsStarted;
    const result = await client.waitForFinish(agentId, 0);
    if (closing()) return null;
    if (result?.status === "permission") {
      // Answer what the daemon lists as waiting, also a request whose event the stream missed, and never ask again
      // at once: the daemon answers "permission" immediately for as long as a request is open.
      const listed = Array.isArray(result.final?.pendingPermissions) ? result.final.pendingPermissions : [];
      await Promise.all(listed.map((request) => onPermission(request)));
      await permissionsSettled();
      await sleep(PERMISSION_POLL_MS);
      continue;
    }
    await sleep(SETTLE_MS);
    if (closing()) return null;
    if (inflight > 0) continue;
    // A message was accepted and its turn has not started yet: the daemon's "idle" is from before it.
    if (awaitedTurn && Date.now() < awaitedTurn.until) continue;
    // A turn started since the daemon answered: its answer (and last message) is from before that turn.
    if (turnsStarted !== startedBefore) continue;
    awaitedTurn = null;
    if (turnActive && quiet < 3) {
      // The daemon says idle but the stream has not ended the turn yet: give it a moment, then trust the daemon.
      quiet += 1;
      continue;
    }
    if (turnActive || !turnEndedSinceSend) endTurnFromDaemon(result);
    turnActive = false;
    return result;
  }
}

// ------------------------------------------------------------------------------------------------- start

function requireFrom(packageDir) {
  return createRequire(pathToFileURL(join(packageDir, "kordlet-paseo-bridge.cjs")));
}

async function loadPaseo(packageDir) {
  const req = requireFrom(packageDir);
  const load = async (name) => import(pathToFileURL(req.resolve(name)).href);
  const node = await load("@getpaseo/client/node");
  const control = await load("@getpaseo/server/daemon-control");
  let version = "kordlet";
  try {
    version = JSON.parse(readFileSync(req.resolve("@getpaseo/cli/package.json"), "utf8")).version ?? version;
  } catch {
    // The CLI package is optional.
  }
  return {
    createHostClient: node.createHostClient,
    waitForDaemonReady: control.waitForDaemonReady,
    readLocalCredentialForTarget: control.readLocalCredentialForTarget,
    resolvePaseoHome: control.resolvePaseoHome,
    version,
  };
}

function text(value) {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : undefined;
}


/** A path's real form, or the path itself when it cannot be resolved. */
function real(path) {
  try {
    return realpathSync(path);
  } catch {
    return path;
  }
}

/** Whether `dir` is a repository's main checkout: its `.git` is a directory, not a linked worktree's `gitdir:` file. */
function mainCheckout(dir) {
  try {
    return statSync(join(dir, ".git")).isDirectory();
  } catch {
    return false;
  }
}

/**
 * The workspace a job's session runs in, so the Paseo app files it under the owner's project for the job's
 * repository instead of a new project per job folder: a project whose key is the repository's (`project.key`),
 * rooted at the job's source checkout (`project.root`) or else at another main checkout of the repository, never at a
 * linked worktree, which is what the old per-job projects are; with none, a project is added once for the source
 * checkout, and later jobs find it by its root. Anything that fails leaves the session where Paseo would put it on
 * its own.
 */
async function placeWorkspace(project, cwd, title) {
  const key = text(project?.key);
  const root = text(project?.root);
  if (!key || !root || !isAbsolute(root) || !client) return null;
  try {
    const listed = await withTimeout(client.listProjects(), PLACE_MS);
    const projects = (Array.isArray(listed?.projects) ? listed.projects : []).filter(
      (p) => p?.projectKey === key && typeof p.projectId === "string" && typeof p.projectRootPath === "string",
    );
    const source = real(root);
    let found =
      projects.find((p) => real(p.projectRootPath) === source) ?? projects.find((p) => mainCheckout(p.projectRootPath));
    if (!found) {
      if (closing()) return null;
      const added = await withTimeout(client.addProject(root), PLACE_MS);
      found = added?.error ? null : added?.project ?? null;
      if (!found || typeof found.projectId !== "string") return null;
    }
    if (closing()) return null;
    const made = await withTimeout(
      client.createWorkspace({ source: { kind: "directory", path: cwd, projectId: found.projectId }, title }),
      PLACE_MS,
    );
    return made?.error ? null : text(made?.workspace?.id) ?? null;
  } catch {
    return null;
  }
}

async function main() {
  process.on("SIGTERM", () => void fail("terminated", "The session process was asked to stop.", EXIT.failed));
  process.on("SIGINT", () => void fail("terminated", "The session process was interrupted.", EXIT.failed));
  process.on("unhandledRejection", (error) => void fail("bridge", message(error), EXIT.failed));

  const start = await started;
  if (!start) return exit(EXIT.config);
  const packageDir = text(start.package_dir);
  const cwd = text(start.cwd);
  const provider = text(start.provider);
  if (!packageDir || !isAbsolute(packageDir) || !cwd || !isAbsolute(cwd) || !provider || typeof start.prompt !== "string") {
    emit({ type: "error", code: "bad_start", message: "The start line needs package_dir, cwd, provider and prompt." });
    return exit(EXIT.config);
  }
  archiveOnClose = start.archive_on_close === true;
  denyPermissions = start.permissions !== "owner";
  const deadline = Number(start.deadline_ms);
  if (Number.isFinite(deadline) && deadline > 0) {
    setTimeout(() => void fail("deadline", "The session's time limit passed.", EXIT.deadline), deadline);
  }

  usageMode = provider === "codex" ? "per_call" : provider === "omp" ? "cumulative" : "turn";

  // From here on, a stop, the deadline or a signal may close the session during any wait: after each one the session
  // goes on only if it is not closing, and the prompt is never sent to an agent of a closed session.
  let paseo;
  try {
    paseo = await loadPaseo(packageDir);
  } catch (error) {
    emit({ type: "error", code: "package_missing", message: clip(`Paseo packages not found: ${message(error)}`, 4000) });
    return exit(EXIT.config);
  }
  if (closing()) return;
  const home = text(start.home) ? paseo.resolvePaseoHome({ PASEO_HOME: text(start.home) }) : paseo.resolvePaseoHome(process.env);

  let listen;
  try {
    listen = (await paseo.waitForDaemonReady(home, { timeoutMs: CONNECT_MS })).listen;
  } catch (error) {
    if (closing()) return;
    const code = error?.code === "DAEMON_NOT_RUNNING" ? "daemon_not_running" : "daemon_unreachable";
    emit({ type: "error", code, message: clip(message(error), 4000) });
    return exit(EXIT.unreachable);
  }
  if (closing()) return;
  const password = text(process.env.PASEO_PASSWORD);
  client = paseo.createHostClient(listen, {
    clientId: `cid_kordlet_${randomUUID().replace(/-/g, "")}`,
    clientType: "cli",
    appVersion: paseo.version,
    ...(password
      ? { password }
      : { localCredential: () => paseo.readLocalCredentialForTarget(home, listen) ?? undefined }),
    connectTimeoutMs: CONNECT_MS,
    reconnect: { enabled: false },
  });
  try {
    await client.connect();
  } catch (error) {
    if (closing()) return;
    const reason = message(error);
    const auth = error?.name === "DaemonAuthenticationError" || /password/i.test(reason);
    emit({ type: "error", code: auth ? "auth" : "daemon_unreachable", message: clip(reason, 4000) });
    try {
      await withTimeout(client.close(), CLOSE_MS);
    } catch {
      // Not connected.
    }
    return exit(auth ? EXIT.auth : EXIT.unreachable);
  }
  if (closing()) return;
  client.subscribeConnectionStatus((status) => {
    if (!closing() && (status?.status === "disconnected" || status?.status === "disposed")) {
      connectionLost = true; // the agent cannot be reached to cancel or archive it
      void fail("daemon_unreachable", "The connection to the Paseo daemon was lost.", EXIT.unreachable);
    }
  });

  const labels = {};
  for (const [key, value] of Object.entries(start.labels ?? {})) {
    if (typeof value === "string" && value) labels[key] = clip(value, 200);
  }
  const request = { provider, cwd, title: clip(text(start.title) ?? "Kordlet session", TITLE_LIMIT), labels };
  if (text(start.model)) request.model = text(start.model);
  if (text(start.mode)) request.modeId = text(start.mode);
  if (text(start.thinking)) request.thinkingOptionId = text(start.thinking);
  const workspaceId = await placeWorkspace(start.project, cwd, request.title);
  if (closing()) return;
  if (workspaceId) request.workspaceId = workspaceId;
  let agent;
  try {
    agent = await client.createAgent(request);
  } catch (error) {
    if (closing()) return;
    emit({ type: "error", code: "create_failed", message: clip(message(error), 4000) });
    state = "closing";
    try {
      await withTimeout(client.close(), CLOSE_MS);
    } catch {
      // Going away.
    }
    return exit(EXIT.create);
  }
  // Closed while the agent was being created: it stays idle, never prompted.
  if (closing()) return;
  agentId = agent.id;
  emit({
    type: "started",
    agent_id: agent.id,
    provider: agent.provider ?? provider,
    model: agent.model ?? request.model ?? null,
    mode: agent.currentModeId ?? request.modeId ?? null,
  });
  subscription = client.subscribeAgentTimeline(agentId, onTimeline);
  await subscription.ready;
  if (closing()) return;

  // A stop that came while the agent was being made (or the driver going away) ends the session before the prompt.
  if (inputClosed || queue.some((command) => command?.type === "stop")) {
    queue.length = 0;
    return close("cancelled", EXIT.ok);
  }
  setState("running");
  try {
    await deliver(start.prompt);
  } catch (error) {
    return fail("send_failed", message(error), EXIT.failed);
  }
  if (closing()) return;
  for (const command of queue.splice(0)) void act(command);

  for (;;) {
    const result = await waitIdle();
    if (result === null || closing()) return;
    flushText();
    if (typeof result.lastMessage === "string" && result.lastMessage.trim()) lastAssistant = result.lastMessage;
    emitUsage(takeLateUsage());
    setState("idle");
    emit({
      type: "idle",
      status: result.status,
      error: result.error ? clip(result.error, 4000) : null,
      last_message: clip(finalText(), TEXT_LIMIT),
    });
    const command = await nextCommand();
    if (closing()) return;
    if (command === null) return close("idle", EXIT.ok);
    if (command.type === "stop") return close("stopped", EXIT.ok);
    setState("running");
    await act(command);
    if (closing()) return;
    for (const more of queue.splice(0)) void act(more);
  }
}

main().catch((error) => void fail("bridge", message(error), EXIT.failed));
