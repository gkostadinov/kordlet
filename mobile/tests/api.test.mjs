import test from "node:test";
import assert from "node:assert/strict";
import { ApiClient } from "../src/lib/api.ts";
import { quickDraft } from "../src/lib/evidence.ts";

const connection = {
  url: "https://controller.example.com",
  token: "disposable-test-credential-12345",
};
const imageArtifact = { id: "artifact-"+"a".repeat(32), name: "capture.png", kind: "image", mime: "image/png", size: 8, sha256: "b".repeat(64), run_id: "run-current", job_id: "job-image" };
test("image loading authenticates headers, rejects redirects, and never hands a credential URL to an image renderer", async () => {
  const client = new ApiClient(connection, async (url, options) => {
    assert.equal(url, `https://controller.example.com/api/v1/artifacts/${imageArtifact.id}/file`);
    assert.ok(!url.includes(connection.token));
    assert.equal(options.headers.Authorization, `Bearer ${connection.token}`);
    assert.equal(options.redirect, "error"); assert.equal(options.cache, "no-store");
    return new Response(new Uint8Array(8), { headers: { "Content-Type":"image/png", "Content-Length":"8", "Cache-Control":"no-store" } });
  });
  assert.equal((await client.artifactImage("run-current",imageArtifact)).length,8);
});
test("invalid or oversized image metadata is refused before network access", async () => {
  let fetched = false;
  const client = new ApiClient(connection, async () => { fetched=true; throw new Error("must not fetch"); });
  await assert.rejects(client.artifactImage("run-other",imageArtifact));
  await assert.rejects(client.artifactImage("run-current",{ ...imageArtifact,size:20000000 }));
  assert.equal(fetched,false);
});
test("image reads reject mismatched lengths, MIME types and cacheable responses", async () => {
  for (const headers of [
    { "Content-Type":"image/png", "Content-Length":"10000000", "Cache-Control":"no-store" },
    { "Content-Type":"text/html", "Content-Length":"8", "Cache-Control":"no-store" },
    { "Content-Type":"image/png", "Content-Length":"8", "Cache-Control":"public" },
  ]) {
    const client=new ApiClient(connection,async()=>new Response(new Uint8Array(8),{headers}));
    await assert.rejects(client.artifactImage("run-current",imageArtifact));
  }
});
test("quick cards preserve swarm routing while explicit advanced assignments are sent", async () => {
  const bodies = [];
  const client = new ApiClient(connection, async (_url, options) => {
    bodies.push(JSON.parse(options.body));
    return new Response(JSON.stringify({ id: "card-example" }));
  });
  const draft = quickDraft("Implement and test the idea");
  await client.createCard("demo", draft, "backlog");
  await client.createCard("demo", { ...draft, assignee: { harness: "claude", worker_id: "chosen-worker" } }, "backlog");
  assert.ok(!("assignee" in bodies[0]));
  assert.deepEqual(bodies[1].assignee, { harness: "claude", worker_id: "chosen-worker" });
});
test("submission sends scoped credentials in headers and preserves idempotency", async () => {
  const calls = [];
  const client = new ApiClient(connection, async (url, options) => {
    calls.push({ url, options });
    return new Response(JSON.stringify({ id: "run-test" }), { status: 200 });
  });
  await client.submit("demo", "Build the idea", "claude", "one-request-id");
  assert.equal(calls.length, 1);
  assert.equal(calls[0].url, "https://controller.example.com/api/v1/runs");
  assert.equal(
    calls[0].options.headers.Authorization,
    `Bearer ${connection.token}`,
  );
  assert.equal(calls[0].options.redirect, "error");
  assert.equal(
    JSON.parse(calls[0].options.body).idempotency_key,
    "one-request-id",
  );
  assert.ok(!calls[0].url.includes(connection.token));
});
test("failed mutations are not retried automatically", async () => {
  let calls = 0;
  const client = new ApiClient(connection, async () => {
    calls++;
    throw new Error("network unavailable");
  });
  await assert.rejects(
    client.message("run-test", "What changed?"),
    /unreachable/,
  );
  assert.equal(calls, 1);
});
test("follow-up retries keep the caller's durable question identity", async () => {
  const requests = [];
  const client = new ApiClient(connection, async (_url, options) => {
    requests.push(JSON.parse(options.body));
    return new Response(JSON.stringify({ message: { text: "Recorded evidence" }, job: { id: "answer-1", status: "blocked" } }));
  });
  await client.message("run-test", "Which machine ran the test?", "same-question");
  await client.message("run-test", "Which machine ran the test?", "same-question");
  assert.deepEqual(requests[0], requests[1]);
  assert.equal(requests[0].idempotency_key, "same-question");
});
test("project onboarding uses the managed API without publication or credential fields", async () => {
  const requests = [];
  const client = new ApiClient(connection, async (url, options) => {
    requests.push({ path: new URL(url).pathname, body: options.body && JSON.parse(options.body) });
    return new Response(JSON.stringify({ project: { id:"project-one", completion_action:"verify" }, created:true }));
  });
  await client.previewProject("https://github.com/owner/repo");
  await client.createProject({ github_repo:"owner/repo", test_command:"npm test", worker_ids:["worker-a"] }, "project-create-once");
  await client.updateProject("project-one", { name:"Renamed", test_command:"npm run test:ci" }, "project-update-once");
  assert.equal(requests[0].path, "/api/v1/projects/preview");
  assert.equal(requests[1].body.idempotency_key, "project-create-once");
  assert.equal(requests[2].path, "/api/v1/projects/project-one");
  assert.equal(requests[2].body.idempotency_key, "project-update-once");
  assert.ok(!Object.hasOwn(requests[2].body, "github_repo"));
  for (const request of requests) for (const key of ["completion_action", "auto_merge", "auto_deploy", "token", "token_file"]) assert.ok(!Object.hasOwn(request.body, key));
});
test("authentication failures do not show a proxy body", async () => {
  const client = new ApiClient(
    connection,
    async () => new Response("private upstream body", { status: 403 }),
  );
  await assert.rejects(client.snapshot(), /Access was refused/);
});
test("client rejects query-bearing request paths", async () => {
  const client = new ApiClient(connection, async () => {
    throw new Error("should not run");
  });
  await assert.rejects(
    client.request("/api/v1/runs?token=private"),
    /Unsupported/,
  );
});

test("Auto starts immediately while a Manual To do card stays a draft", async () => {
  const bodies = [];
  const client = new ApiClient(connection, async (url, options) => {
    bodies.push(JSON.parse(options.body));
    return new Response(JSON.stringify({ id: "card-example" }));
  });
  const draft = {
    title: "A task",
    description: "The outcome",
    assignee: { harness: "codex" },
    autopilot: true,
  };
  await client.createCard("demo", draft, "backlog");
  await client.createCard("demo", { ...draft, autopilot: false }, "backlog");
  await client.createCard("demo", { ...draft, autopilot: false }, "plan");
  assert.deepEqual(
    bodies.map((body) => [body.autopilot, body.start_immediately]),
    [
      [true, true],
      [false, false],
      [false, true],
    ],
  );
});
test("board project filtering uses an encoded project parameter, never the credential", async () => {
  let endpoint;
  const client = new ApiClient(connection, async (url) => {
    endpoint = url;
    return new Response(JSON.stringify({ cards: [], lanes: [] }));
  });
  await client.board("a project");
  assert.equal(new URL(endpoint).searchParams.get("project"), "a project");
  assert.ok(!endpoint.includes(connection.token));
});
test("native fetch receives the global receiver rather than the API client", async () => {
  const client = new ApiClient(connection, async function () {
    assert.equal(this, globalThis);
    return new Response(JSON.stringify({}));
  });
  await client.snapshot();
});

test("logical card retries preserve the supplied durable idempotency key", async () => {
  const bodies = [];
  const client = new ApiClient(connection, async (url, options) => {
    bodies.push(JSON.parse(options.body));
    return new Response(JSON.stringify({ id: "card-one" }));
  });
  const draft = {
    title: "One task",
    description: "One task",
    assignee: { harness: "claude" },
    autopilot: true,
  };
  await client.createCard("demo", draft, "backlog", "same-logical-draft");
  await client.createCard("demo", draft, "backlog", "same-logical-draft");
  assert.equal(bodies[0].idempotency_key, "same-logical-draft");
  assert.deepEqual(bodies[0], bodies[1]);
});

test("board paging encodes only the selected project and explicit history cursor", async () => {
  const calls=[];
  const client=new ApiClient(connection,async(url)=>{calls.push(url);return new Response(JSON.stringify({cards:[],lanes:[]}));});
  await client.board("one project");
  await client.board("one project","100");
  const first=new URL(calls[0]),next=new URL(calls[1]);
  assert.equal(first.searchParams.get("project"),"one project");
  assert.equal(first.searchParams.has("cursor"),false);
  assert.equal(first.searchParams.get("limit"),"10");
  assert.equal(first.searchParams.get("history"),"0");
  assert.equal(next.searchParams.get("cursor"),"100");
  assert.equal(calls.length,2);
});


test("metadata search enables history explicitly and never uses full transcript search", async () => {
  const calls=[];
  const client=new ApiClient(connection,async(url)=>{calls.push(new URL(url));return new Response(JSON.stringify({cards:[],lanes:[]}));});
  await client.board("demo",undefined,{q:"  earlier session  "});
  await client.board("demo","10",{history:true});
  assert.equal(calls[0].searchParams.get("q"),"earlier session");
  assert.equal(calls[0].searchParams.get("history"),"1");
  assert.equal(calls[1].searchParams.get("history"),"1");
  assert.equal(calls[1].searchParams.has("q"),false);
  assert.equal(calls[1].searchParams.get("cursor"),"10");
});

test("permission-mode retries retain identity and never alter active-job controls", async () => {
  const calls=[];
  const client=new ApiClient(connection,async(url,options)=>{calls.push({url,body:JSON.parse(options.body)});if(calls.length===1)throw new Error("interrupted");return new Response(JSON.stringify({node:{id:"worker-one",active_jobs:2,permission_mode_status:"pending"}}));});
  const modes={codex:"workspace_write",claude:"accept_edits"};
  await assert.rejects(client.setPermissions("worker-one",modes,"same-request"));
  await client.setPermissions("worker-one",modes,"same-request");
  assert.deepEqual(calls[0],calls[1]);
  assert.equal(new URL(calls[1].url).pathname,"/api/v1/nodes/worker-one/permissions");
  assert.deepEqual(Object.keys(calls[1].body).sort(),["idempotency_key","modes"]);
});

test("workspace defaults and explicit worker inheritance keep distinct payloads", async () => {
  const calls=[];
  const client=new ApiClient(connection,async(url,options)=>{calls.push({url,body:options.body&&JSON.parse(options.body)});return new Response(JSON.stringify({ok:true}));});
  const defaults={codex:{permission_mode:'full_access',model:'reported-model',reasoning_effort:'high'},claude:{permission_mode:'bypass_permissions',model:null,reasoning_effort:null}};
  await client.setExecutionDefaults(defaults,'global-request');
  await client.setPermissions('worker-one',{codex:null,claude:null},'inherit-request',{codex:{model:null},claude:null});
  assert.equal(new URL(calls[0].url).pathname,'/api/v1/execution/defaults');
  assert.deepEqual(calls[0].body.defaults,defaults);
  assert.deepEqual(calls[1].body.profiles,{codex:{model:null},claude:null});
  assert.equal('reasoning_effort' in calls[1].body.profiles.codex,false);
  assert.deepEqual(calls[1].body.modes,{codex:null,claude:null});
});
test("stage and question retry preserve the job and durable request rather than creating messages", async () => {
  const calls=[];
  const client=new ApiClient(connection,async(url,options)=>{calls.push({url,body:JSON.parse(options.body)});if(calls.length===1)throw new Error('uncertain');return new Response(JSON.stringify({ok:true}));});
  await assert.rejects(client.retry('run-one','answer-one','retry-identity'));
  await client.retry('run-one','answer-one','retry-identity');
  assert.deepEqual(calls[0],calls[1]);
  assert.equal(new URL(calls[1].url).pathname,'/api/v1/runs/run-one/retry');
  assert.deepEqual(calls[1].body,{job_id:'answer-one',idempotency_key:'retry-identity'});
});
