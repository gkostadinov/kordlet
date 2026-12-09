import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { ApiClient } from "../src/lib/api.ts";
import { observeBrainstormLifecycle, observeTask, requestBrainstormLifecycle, requestTaskLifecycle } from "../src/lib/taskLifecycle.ts";
import { draftLabel } from "../src/lib/brainstorm.ts";

test("unknown lifecycle writes retain identity across navigation and authoritative reads retire prior-cycle keys", async () => {
  const scope={},id="card-one",seen=[];let keys=0,attempt=0;const uuid=()=>`key-${++keys}`;
  const remove=async key=>{seen.push(key);if(attempt++===0)throw Error("503 unknown");return {id,deleted_at:"timestamp",deletion:{status:"cancellation_requested",active_job_ids:["job"]}};};
  await assert.rejects(requestTaskLifecycle(scope,id,"delete",uuid,remove));
  // An unrelated refresh still sees the non-deleted card; it cannot acknowledge delete.
  observeTask(scope,{id,deleted_at:null});
  await requestTaskLifecycle(scope,id,"delete",uuid,remove);
  assert.deepEqual(seen,["key-1","key-1"]);
  await assert.rejects(requestTaskLifecycle(scope,id,"restore",uuid,async key=>{seen.push(key);throw Error("503 accepted restore, lost reply");}));
  observeTask(scope,{id,deleted_at:null}); // GET proves restore; next delete is a new cycle.
  await requestTaskLifecycle(scope,id,"delete",uuid,remove);
  assert.equal(seen.at(-1),"key-3");assert.equal(keys,3);
});
test("a lost delete reply followed by Trash read cannot replay its key in a later deletion cycle", async () => {
  const scope={},id="card",keys=[];let n=0;const uuid=()=>`cycle-${++n}`;
  await assert.rejects(requestTaskLifecycle(scope,id,"delete",uuid,async key=>{keys.push(key);throw Error("503 accepted delete");}));
  observeTask(scope,{id,deleted_at:"already-deleted"});
  await requestTaskLifecycle(scope,id,"restore",uuid,async key=>{keys.push(key);return {id,deleted_at:null};});
  await requestTaskLifecycle(scope,id,"delete",uuid,async key=>{keys.push(key);return {id,deleted_at:"new-cycle"};});
  assert.deepEqual(keys,["cycle-1","cycle-2","cycle-3"]);
});
test("lifecycle admission requires exact card and confirmed state, no automatic retry or source deletion requests", async () => {
  const scope={};let calls=0;
  await assert.rejects(requestTaskLifecycle(scope,"card","delete",()=>"stable",async()=>{calls++;return {id:"different",deleted_at:"timestamp"};}),/not confirmed/);
  assert.equal(calls,1);
  const bodies=[];const client=new ApiClient({url:"https://fixture.example",token:"disposable-fixture-token-12345"},async(url,options)=>{bodies.push({path:new URL(url).pathname,query:new URL(url).search,body:options.body?JSON.parse(options.body):null});return new Response(JSON.stringify({id:"card",deleted_at:null}));});
  await client.deleteCard("card/one","delete-key");await client.restoreCard("card/one","restore-key");await client.trash("project & one");
  await client.configureCardCI("card/one",false);await client.configureBrainstormCI("draft",true,4,"ci-key");
  assert.deepEqual(bodies[0],{path:"/api/v1/cards/card%2Fone/delete",query:"",body:{idempotency_key:"delete-key"}});
  assert.deepEqual(bodies[1].body,{idempotency_key:"restore-key"});assert.equal(new URLSearchParams(bodies[2].query).get("project"),"project & one");
  assert.deepEqual(bodies[3].body,{ci_autofix:false});assert.deepEqual(bodies[4].body,{ci_autofix:true,revision:4,idempotency_key:"ci-key"});
  assert.doesNotMatch(JSON.stringify(bodies),/purge|worktree|filesystem|provider_history|token/);
});
test("native lifecycle screens retain stop uncertainty, explicit Restart and initial CI switch", () => {
  const read=file=>fs.readFileSync(new URL(file,import.meta.url),"utf8");
  const card=read("../src/app/card/[id].tsx"),trash=read("../src/app/trash.tsx");
  assert.match(card,/has not yet acknowledged stopping/);assert.match(card,/Restart with a new Plan/);assert.match(card,/Hide session/);assert.match(trash,/Restore brings a task back paused/);
  assert.match(read("../src/app/(tabs)/index.tsx"),/useState\(true\)/);assert.match(read("../src/components/CardForm.tsx"),/seed\?\.ci_autofix \?\? true/);
});
test("brainstorm delete and restore post their idempotency key, and Trash lists a project's deleted drafts", async () => {
  const seen=[];const client=new ApiClient({url:"https://fixture.example",token:"disposable-fixture-token-12345"},async(url,options)=>{const u=new URL(url);seen.push({path:u.pathname,query:u.search,method:options.method,body:options.body?JSON.parse(options.body):null});return new Response(JSON.stringify({draft:{id:"brainstorm/1",deleted_at:"t"},drafts:[]}));});
  await client.deleteBrainstorm("brainstorm/1","delete-key");await client.restoreBrainstorm("brainstorm/1","restore-key");
  await client.brainstorms("project & one",true);await client.brainstorms("project & one");
  assert.deepEqual(seen[0],{path:"/api/v1/brainstorms/brainstorm%2F1/delete",query:"",method:"POST",body:{idempotency_key:"delete-key"}});
  assert.deepEqual(seen[1],{path:"/api/v1/brainstorms/brainstorm%2F1/restore",query:"",method:"POST",body:{idempotency_key:"restore-key"}});
  const trash=new URLSearchParams(seen[2].query);assert.equal(seen[2].path,"/api/v1/brainstorms");assert.equal(seen[2].method,"GET");
  assert.equal(trash.get("project"),"project & one");assert.equal(trash.get("deleted"),"1");
  assert.equal(new URLSearchParams(seen[3].query).has("deleted"),false);
});
test("a restored brainstorm has no deleted_at, which confirms it; a lost reply keeps the key and a card stays strict", async () => {
  const scope={},id="brainstorm-1",keys=[];let n=0;const uuid=()=>`b-${++n}`;
  await assert.rejects(requestBrainstormLifecycle(scope,id,"delete",uuid,async key=>{keys.push(key);throw Error("503 accepted delete, lost reply");}));
  observeBrainstormLifecycle(scope,{id}); // a read that still shows it live leaves the delete uncertain
  await requestBrainstormLifecycle(scope,id,"delete",uuid,async key=>{keys.push(key);return {id,deleted_at:"t"};});
  await requestBrainstormLifecycle(scope,id,"restore",uuid,async key=>{keys.push(key);return {id};});
  await assert.rejects(requestBrainstormLifecycle(scope,id,"restore",uuid,async key=>{keys.push(key);return {id,deleted_at:"still"};}),/not confirmed this brainstorm action/);
  await assert.rejects(requestBrainstormLifecycle(scope,id,"restore",uuid,async key=>{keys.push(key);return {id:"brainstorm-2"};}),/not confirmed/);
  assert.deepEqual(keys,["b-1","b-1","b-2","b-3","b-3"]);
  await assert.rejects(requestTaskLifecycle({}, "card","restore",uuid,async()=>({id:"card"})),/not confirmed this task action/);
  assert.equal(draftLabel({status:"blocked",deleted_at:"t"}),"In Trash");assert.equal(draftLabel({status:"blocked"}),"Needs your attention");
});
test("the brainstorm screen asks before moving a draft to Trash, and Trash restores deleted brainstorms", () => {
  const read=file=>fs.readFileSync(new URL(file,import.meta.url),"utf8");
  const screen=read("../src/app/brainstorm/[id].tsx"),trash=read("../src/app/trash.tsx");
  assert.match(screen,/Delete brainstorm/);assert.match(screen,/Move brainstorm to Trash/);assert.match(screen,/you can restore it from Trash/);assert.match(screen,/Keep brainstorm/);assert.match(screen,/Restore brainstorm/);
  assert.match(trash,/Deleted brainstorms/);assert.match(trash,/restoreBrainstorm/);assert.match(trash,/brainstorms\(project, true\)/);
});
