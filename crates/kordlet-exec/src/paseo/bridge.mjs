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
// Standard input closing while the agent is idle ends the session.
//
// Output lines: started, session, turn_start, assistant_delta, assistant, reasoning_delta, reasoning, tool, notice,
// permission_request, permission_denied, usage, turn_end, steer_result, idle, error, done.
//
// Exit codes: 0 done; 1 failed; 2 bad start or missing package; 3 daemon unreachable; 4 daemon refused the
// credential; 5 deadline; 6 the daemon refused to create the agent.

import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { isAbsolute, join } from "node:path";
import { readFileSync } from "node:fs";
import { randomUUID } from "node:crypto";
import { createInterface } from "node:readline";

const EXIT = { ok: 0, failed: 1, config: 2, unreachable: 3, auth: 4, deadline: 5, create: 6 };
const TEXT_LIMIT = 100000;
const OUTPUT_LIMIT = 8000;
const NOTE_LIMIT = 2000;
const TITLE_LIMIT = 200;
const SETTLE_MS = 300;
const CONNECT_MS = 15000;
const CANCEL_MS = 3000;
const ARCHIVE_MS = 1500;
const CLOSE_MS = 1000;
const PERMISSION_MS = 30000;
const DENY_MESSAGE =
  "This agent runs unattended for Kordlet, which grants no permission requests. Continue without this action, or explain in your answer why it is needed.";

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
let inflight = 0;
let lastUsage = null;
let lastAssistant = "";
const pending = new Set();
let textKind = null;
let textId = null;
let textBuffer = "";

function flushText() {
  if (textKind && textBuffer.trim().length > 0) {
    emit({ type: textKind, text: clip(textBuffer, TEXT_LIMIT) });
    if (textKind === "assistant") lastAssistant = textBuffer;
  }
  textKind = null;
  textId = null;
  textBuffer = "";
}

function appendText(kind, text, id) {
  if (typeof text !== "string" || text.length === 0) return;
  if (textKind !== kind || (id && textId && id !== textId)) flushText();
  textKind = kind;
  textId = id ?? textId;
  textBuffer = clip(textBuffer + text, TEXT_LIMIT * 2, true);
  emit({ type: `${kind}_delta`, text });
}

function usageLine(usage) {
  if (!usage || typeof usage !== "object") return null;
  const pick = (key) => (typeof usage[key] === "number" && Number.isFinite(usage[key]) ? usage[key] : undefined);
  const line = {
    type: "usage",
    input_tokens: pick("inputTokens"),
    cached_input_tokens: pick("cachedInputTokens"),
    output_tokens: pick("outputTokens"),
    total_cost_usd: pick("totalCostUsd"),
  };
  return Object.values(line).filter((v) => v !== undefined).length > 1 ? line : null;
}

function toolInput(detail) {
  const d = detail && typeof detail === "object" ? detail : {};
  switch (d.type) {
    case "shell":
      return { command: d.command ?? "" };
    case "read":
    case "edit":
    case "write":
      return { file_path: d.filePath ?? "" };
    case "search":
      return { pattern: d.query ?? "" };
    case "fetch":
      return { url: d.url ?? "" };
    case "sub_agent":
      return { description: d.description ?? d.subAgentType ?? "" };
    case "plan":
      return { plan: clip(d.text, OUTPUT_LIMIT) };
    case "plain_text":
      return { text: clip(d.text ?? d.label ?? "", OUTPUT_LIMIT) };
    case "worktree_setup":
      return { path: d.worktreePath ?? "" };
    case "unknown":
      return d.input && typeof d.input === "object" ? d.input : { input: clip(JSON.stringify(d.input ?? null), OUTPUT_LIMIT) };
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
        call_id: String(item.callId ?? ""),
        name: String(item.name ?? "tool"),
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

async function onPermission(request) {
  if (!request || typeof request !== "object" || typeof request.id !== "string") return;
  pending.add(request.id);
  emit({
    type: "permission_request",
    request_id: request.id,
    name: clip(request.name ?? "", 200),
    kind: request.kind ?? "other",
    title: clip(request.title ?? "", 400),
    description: clip(request.description ?? "", NOTE_LIMIT),
    answered: denyPermissions ? "denied" : "left_to_owner",
  });
  if (!denyPermissions) return;
  try {
    await withTimeout(
      client.respondToPermission(agentId, request.id, { behavior: "deny", message: DENY_MESSAGE, interrupt: false }),
      PERMISSION_MS,
    );
    emit({ type: "permission_denied", request_id: request.id });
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
      lastUsage = null;
      emit({ type: "turn_start" });
      return;
    case "usage_updated":
      lastUsage = event.usage ?? lastUsage;
      return;
    case "turn_completed":
    case "turn_failed":
    case "turn_canceled": {
      flushText();
      turnActive = false;
      const usage = usageLine(event.usage ?? lastUsage);
      lastUsage = null;
      if (usage) emit(usage);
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
    case "permission_resolved":
      pending.delete(event.requestId);
      return;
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

async function send(text, behavior, id) {
  inflight += 1;
  try {
    await client.sendMessage(agentId, text, behavior ? { activeTurnBehavior: behavior } : {});
    emit({ type: "steer_result", id: id ?? null, accepted: true });
  } catch (error) {
    emit({ type: "steer_result", id: id ?? null, accepted: false, error: clip(message(error), NOTE_LIMIT) });
  } finally {
    inflight -= 1;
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
      await close("stopped", EXIT.ok, true);
      return;
    default:
      emit({ type: "notice", level: "warning", message: "An unknown command was ignored." });
  }
}

async function close(status, code, cancel) {
  if (state === "closing") return;
  state = "closing";
  flushText();
  if (client && agentId && !connectionLost) {
    if (cancel) {
      try {
        await withTimeout(client.cancelAgent(agentId), CANCEL_MS);
      } catch {
        // An idle agent has nothing to cancel.
      }
    }
    if (archiveOnClose) {
      try {
        await withTimeout(client.archiveAgent(agentId), ARCHIVE_MS);
      } catch {
        // The archive request was sent; the daemon does not always confirm it.
      }
    }
  }
  emit({ type: "done", status, agent_id: agentId, final_text: clip(lastAssistant, TEXT_LIMIT) });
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
  if (state === "closing") return;
  emit({ type: "error", code, message: clip(text, 4000) });
  await close("failed", exitCode, Boolean(agentId));
}

async function permissionsSettled() {
  const until = Date.now() + PERMISSION_MS;
  while (pending.size > 0 && (Date.now() < until || !denyPermissions)) await sleep(250);
  if (pending.size > 0 && denyPermissions) {
    await fail("permission_unanswered", "A permission request stayed open after it was denied.", EXIT.failed);
  }
}

async function waitIdle() {
  let quiet = 0;
  for (;;) {
    if (state === "closing") return null;
    const result = await client.waitForFinish(agentId, 0);
    if (result.status === "permission") {
      await permissionsSettled();
      continue;
    }
    await sleep(SETTLE_MS);
    if (inflight > 0) continue;
    if (turnActive && quiet < 3) {
      // The daemon says idle but the stream has not ended the turn yet: give it a moment, then trust the daemon.
      quiet += 1;
      continue;
    }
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

  let paseo;
  try {
    paseo = await loadPaseo(packageDir);
  } catch (error) {
    emit({ type: "error", code: "package_missing", message: clip(`Paseo packages not found: ${message(error)}`, 4000) });
    return exit(EXIT.config);
  }
  const home = text(start.home) ? paseo.resolvePaseoHome({ PASEO_HOME: text(start.home) }) : paseo.resolvePaseoHome(process.env);

  let listen;
  try {
    listen = (await paseo.waitForDaemonReady(home, { timeoutMs: CONNECT_MS })).listen;
  } catch (error) {
    const code = error?.code === "DAEMON_NOT_RUNNING" ? "daemon_not_running" : "daemon_unreachable";
    emit({ type: "error", code, message: clip(message(error), 4000) });
    return exit(EXIT.unreachable);
  }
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
  client.subscribeConnectionStatus((status) => {
    if (state !== "closing" && (status?.status === "disconnected" || status?.status === "disposed")) {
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
  let agent;
  try {
    agent = await client.createAgent(request);
  } catch (error) {
    emit({ type: "error", code: "create_failed", message: clip(message(error), 4000) });
    state = "closing";
    try {
      await withTimeout(client.close(), CLOSE_MS);
    } catch {
      // Going away.
    }
    return exit(EXIT.create);
  }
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

  state = "running";
  for (const command of queue.splice(0)) void act(command);
  inflight += 1;
  try {
    await client.sendMessage(agentId, start.prompt);
  } catch (error) {
    inflight -= 1;
    return fail("send_failed", message(error), EXIT.failed);
  }
  inflight -= 1;

  for (;;) {
    const result = await waitIdle();
    if (result === null) return;
    if (state === "closing") return;
    flushText();
    if (typeof result.lastMessage === "string" && result.lastMessage.trim()) lastAssistant = result.lastMessage;
    state = "idle";
    emit({
      type: "idle",
      status: result.status,
      error: result.error ? clip(result.error, 4000) : null,
      last_message: clip(lastAssistant, TEXT_LIMIT),
    });
    const command = await nextCommand();
    if (command === null) return close("idle", EXIT.ok, false);
    state = "running";
    if (command.type === "stop") return close("stopped", EXIT.ok, false);
    await act(command);
    for (const more of queue.splice(0)) void act(more);
  }
}

main().catch((error) => void fail("bridge", message(error), EXIT.failed));
