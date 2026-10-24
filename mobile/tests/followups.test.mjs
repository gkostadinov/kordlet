import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";
import { ApiClient } from "../src/lib/api.ts";
import { followupState } from "../src/lib/conversation.ts";
import { acceptFollowup, actionAvailable, actionBlocked, actionTitle, beginFollowup, completionText, editFollowup, failFollowup, followupDraft, subscribeFollowup } from "../src/lib/followups.ts";

test("an uncertain native task retains the same request after navigation, polling and 503", async () => {
  const calls = []; let attempt = 0, keys = 0;
  const client = new ApiClient({ url:"https://fixture.example", token:"disposable-fixture-token-12345" }, async (_url, options) => {
    calls.push(JSON.parse(options.body));
    if (!attempt++) return new Response(JSON.stringify({error:"Please retry this same request."}), { status:503 });
    return new Response(JSON.stringify({message:{id:"message-action",role:"user",text:"Add keyboard support",action:{kind:"task",status:"queued",card_id:"card-new",run_id:"run-new",source_run_id:"run-parent",source_head:"abc"}}}));
  });
  editFollowup(client, "run-parent", "Add keyboard support");
  const request = beginFollowup(client,"run-parent",followupDraft(client,"run-parent").text,"task",()=>`uuid-${++keys}`);
  assert.equal(beginFollowup(client,"run-parent","Duplicate click","task",()=>"must-not-run"),null);
  await assert.rejects(client.message("run-parent","Add keyboard support",request.key,"task"),/retry/);
  failFollowup(client,"run-parent","Please retry this same request.");
  // A new screen subscribes to the same client/run; refreshes never submit.
  let notifications = 0;
  const unsubscribe = subscribeFollowup(client,"run-parent",()=>notifications++);
  assert.equal(followupDraft(client,"run-parent").text,"Add keyboard support");
  assert.match(followupDraft(client,"run-parent").error,/retry/);
  const retry = beginFollowup(client,"run-parent","Add keyboard support","task",()=>`uuid-${++keys}`);
  const result = await client.message("run-parent","Add keyboard support",retry.key,"task");
  acceptFollowup(client,"run-parent",retry.signature,result.message,undefined,"Add keyboard support");
  unsubscribe();
  assert.deepEqual(calls[0],calls[1]); assert.equal(calls.length,2); assert.equal(keys,1);
  assert.equal(followupDraft(client,"run-parent").text,"");
  assert.equal(followupDraft(client,"run-parent").receipt.action.card_id,"card-new");
  assert.equal(notifications,2);
});
test("request identities include mode, run and authenticated client and preserve edited drafts", () => {
  const scope = {}; let n = 0; const uuid=()=>`key-${++n}`;
  const first = beginFollowup(scope,"run-one","Do the work","auto",uuid);
  failFollowup(scope,"run-one","Response unavailable");
  const task = beginFollowup(scope,"run-one","Do the work","task",uuid);
  failFollowup(scope,"run-one","Response unavailable");
  const retry = beginFollowup(scope,"run-one","Do the work","auto",uuid);
  assert.equal(first.key,retry.key); assert.notEqual(task.key,retry.key);
  editFollowup(scope,"run-one","A newer draft");
  acceptFollowup(scope,"run-one",retry.signature,{role:"user",text:"Do the work"},undefined,"Do the work");
  assert.equal(followupDraft(scope,"run-one").text,"A newer draft");
  assert.notEqual(beginFollowup(scope,"run-two","Do the work","auto",uuid).key,first.key);
  assert.notEqual(beginFollowup({},"run-one","Do the work","auto",uuid).key,first.key);
  assert.notEqual(beginFollowup(scope,"run-one","Do the work","auto",uuid).key,first.key);
});
test("visiting more than 32 runs never evicts an uncertain action identity", () => {
  const scope={};let n=0;const uuid=()=>`stable-${++n}`;
  const first=beginFollowup(scope,"original-run","Merge verified result","merge",uuid);
  failFollowup(scope,"original-run","Response interrupted");
  for(let i=0;i<40;i++) {
    const request=beginFollowup(scope,`other-${i}`,"A different request","task",uuid);
    if(i%2) failFollowup(scope,`other-${i}`,"Response interrupted");
    else acceptFollowup(scope,`other-${i}`,request.signature,{role:"user",text:"A different request"});
  }
  const retry=beginFollowup(scope,"original-run","Merge verified result","merge",uuid);
  assert.equal(retry.key,first.key);
});
test("merge authority is explicit and durable action receipts retain blocked reasons and links", () => {
  for (const value of [undefined,{}, {available:false}, {available:1}, {status:"completed",completion:{action:"verify"}}]) assert.equal(actionAvailable(value),false);
  assert.equal(actionAvailable({available:true,source_head:"exact-head",target_branch:"trunk"}),true);
  const action={kind:"merge",status:"blocked",reason:"The target branch changed; verification is required.",source_head:"exact-head",target_branch:"trunk",card_id:"card-child",run_id:"run-child"};
  const scope={},request=beginFollowup(scope,"run","Merge verified result","merge",()=>"merge-once");
  acceptFollowup(scope,"run",request.signature,{role:"user",text:"Merge verified result",action});
  assert.deepEqual(followupDraft(scope,"run").receipt.action,action);
  assert.equal(actionTitle(action),"Merge request · blocked");assert.equal(actionBlocked(action),true);
});
test("question/task/merge bodies are explicit and mutating requests never auto retry", async () => {
  const bodies=[];
  const client=new ApiClient({url:"https://fixture.example",token:"disposable-fixture-token-12345"},async(_url,options)=>{
    bodies.push(JSON.parse(options.body));return new Response(JSON.stringify({error:"Temporarily unavailable"}),{status:503});
  });
  for(const kind of ["auto","question","task","merge"]) await assert.rejects(client.message("source-run","Request",`id-${kind}`,kind));
  assert.deepEqual(bodies.map(body=>body.kind),["auto","question","task","merge"]);
  for(const body of bodies) assert.deepEqual(Object.keys(body).sort(),["idempotency_key","kind","text"]);
});
test("native and web completion and automatic answer recovery agree without inferred merging", () => {
  const source=fs.readFileSync(new URL("../../swarmhub/static/app.js",import.meta.url),"utf8");
  const names=["completionText","waitingAnswer"];
  const web=vm.runInNewContext(names.map(name=>source.slice(source.indexOf("function "+name+"("),source.indexOf("\nfunction ",source.indexOf("function "+name+"(")+1))).join("\n")+"\n({"+names.join(",")+"})");
  for(const receipt of [{action:"verify"},{action:"merge"},{action:"merge",target_branch:"trunk"},{action:"deploy"}]) assert.equal(completionText(receipt),web.completionText({completion:receipt,target_branch:"not-a-receipt"}));
  for(const publication of [{status:"merged",target_branch:"trunk",run_id:"merge-child",source_head:"original",integrated_head:"actual-merged"},{status:"queued",target_branch:"not-yet-merged"},{status:"failed",target_branch:"not-merged"}]) {
    assert.equal(completionText({action:"verify"},publication),web.completionText({completion:{action:"verify"},publication}));
    assert.equal(completionText({action:"verify"},publication),publication.status === "merged" ? "Merged into trunk" : "Verified only · not merged");
  }
  assert.doesNotMatch(completionText(),/Merged/);
  for(const status of ["queued","running","failed","blocked","lost"]){
    const job={stage:"answer",status,dispatch:{reason:"automatic_recovery_waiting",message:"Waiting for an authorized worker to recover the answer."}};
    assert.equal(web.waitingAnswer(job),true);assert.equal(followupState(job).error,false);assert.equal(followupState(job).detail,job.dispatch.message);
  }
  assert.equal(followupState({stage:"answer",status:"succeeded",dispatch:{reason:"automatic_recovery_waiting"}}),null);
});
