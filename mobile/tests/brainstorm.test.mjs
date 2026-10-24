import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { ApiClient } from "../src/lib/api.ts";
import { answeredQuestions, draftEditable, draftEdits, draftLabel, DraftRequests, readablePlan, rebaseDraftEdits, retainDraftMutation, validateEditablePlan } from "../src/lib/brainstorm.ts";
import { activityLabel, mergeBoardPage } from "../src/lib/board.ts";

const plan = {summary:"Improve search",tasks:[{id:"index",title:"Index",prompt:"Create the local index",depends_on:[],acceptance_criteria:["Works offline"]},{id:"ui",title:"Search UI",prompt:"Use the index",depends_on:["index"]}]};
test("human-readable plans retain descriptions, prerequisites and acceptance without accepting malformed data", () => {
  assert.deepEqual(readablePlan(plan),plan);
  assert.deepEqual(readablePlan({summary:"Legacy plan",tasks:[{id:"a",title:"A",prompt:"Work"}]}).tasks[0].depends_on,[]);
  for (const value of [null,"raw JSON",{summary:"Bad",tasks:[{id:"a",title:"A",prompt:"Work",depends_on:"b"}]},{...plan,tasks:[{...plan.tasks[0],acceptance_criteria:42}]}]) assert.equal(readablePlan(value),null);
  assert.deepEqual(validateEditablePlan(plan).tasks[1].depends_on,["index"]);
  assert.throws(()=>validateEditablePlan({...plan,tasks:[{...plan.tasks[0],depends_on:["ui"]},plan.tasks[1]]}),/cycle/);
  assert.throws(()=>validateEditablePlan({...plan,tasks:[{...plan.tasks[0],depends_on:["unknown"]}]}),/prerequisites/);
  assert.throws(()=>validateEditablePlan({...plan,tasks:[plan.tasks[0],plan.tasks[0]]}),/distinct/);
  assert.throws(()=>validateEditablePlan({...plan,tasks:[]}),/1–12/);
  const clean=validateEditablePlan({...plan,tasks:[{...plan.tasks[0],title:" Index ",depends_on:[],harness:"claude"}]});
  assert.equal(clean.tasks[0].title,"Index");assert.equal(clean.tasks[0].harness,undefined);
});
test("answer-only conversation messages retain human question and selected option labels", () => {
  const questions=[{id:"target",prompt:"Which platform?",type:"multi_choice",required:true,options:[{id:"ios",label:"iPhone"},{id:"android",label:"Android"}]}];
  assert.deepEqual(answeredQuestions(questions,{target:["ios","android"],notes:"Keep offline"}),[{question:"Which platform?",answer:"iPhone, Android"},{question:"notes",answer:"Keep offline"}]);
  assert.equal(draftEditable({status:"thinking"}),false);assert.equal(draftEditable({status:"committed"}),false);assert.equal(draftEditable({status:"needs_answers"}),true);
  assert.equal(draftLabel({status:"ready"}),"Ready for To do");
});
test("uncertain create and commit identities survive navigation and incomplete receipts without automatic retries", async () => {
  const registry=new DraftRequests(),scope={};let keys=0,calls=0;const seen=[],uuid=()=>`key-${++keys}`;
  const send=async key=>{seen.push(key);calls++;if(calls===1)throw Error("503 unavailable");if(calls===2)return {};return {draft:{id:"draft-one",revision:4},created_cards:[{id:"card-one"}]};};
  for(const reason of [/503/,/incomplete draft receipt/])await assert.rejects(registry.request(scope,"commit","draft-one",{revision:3},uuid,send),reason);
  assert.equal(calls,2); // Refreshing or navigating does not call request.
  const result=await registry.request(scope,"commit","draft-one",{revision:3},uuid,send);
  assert.equal(result.created_cards[0].id,"card-one");assert.deepEqual(seen,["key-1","key-1","key-1"]);
  await registry.request(scope,"commit","draft-one",{revision:4},uuid,async key=>{seen.push(key);return {id:"draft-one",revision:5};});
  assert.equal(seen[3],"key-2");
  await registry.request({},"commit","draft-one",{revision:3},uuid,async key=>{seen.push(key);return {id:"draft-one",revision:5};});assert.equal(seen[4],"key-3");
});
test("simultaneous same-draft presses coalesce while separate modes have independent identities", async () => {
  const registry=new DraftRequests(),scope={};let release,calls=0;
  const send=async()=>{calls++;await new Promise(resolve=>{release=resolve;});return {id:"draft",revision:1};};
  const first=registry.request(scope,"message","draft",{revision:0,text:"Question"},()=>"same",send);
  const second=registry.request(scope,"message","draft",{revision:0,text:"Question"},()=>"duplicate",send);
  assert.equal(first,second);await Promise.resolve();assert.equal(calls,1);release();await first;
});
test("polling newer revisions and navigating cannot replace uncertain action bodies or dirty local edits", async () => {
  const scope={},registry=new DraftRequests(),id="draft";let keys=0;const bodies=[];
  const local=draftEdits(scope,id);local.message={revision:2,text:"Keep my typed answer",answers:{platform:"ios"}};
  local.plan={revision:2,plan:structuredClone(plan)};
  const first=retainDraftMutation(scope,id,{action:"message",revision:2,value:{text:local.message.text,answers:local.message.answers}});
  const send=async key=>{bodies.push({key,...structuredClone(first)});if(bodies.length===1)throw Error("503 accepted but response lost");return {id,revision:5};};
  await assert.rejects(registry.request(scope,first.action,id,{revision:first.revision,value:first.value},()=>`key-${++keys}`,send));
  // New route instance sees the same edits even after a server poll reaches revision 5.
  assert.equal(draftEdits(scope,id).message.text,"Keep my typed answer");
  const retried=retainDraftMutation(scope,id,{action:"message",revision:5,value:{text:"A newer value",answers:{}}});
  assert.deepEqual(retried,first);assert.equal(retried.revision,2);
  await registry.request(scope,retried.action,id,{revision:retried.revision,value:retried.value},()=>`key-${++keys}`,send);
  assert.deepEqual(bodies[0],bodies[1]);assert.equal(keys,1);
  // A revision conflict is resolved only by the owner's explicit rebase control.
  local.error="Revision conflict";local.conflict=true;rebaseDraftEdits(scope,id,5);
  assert.equal(local.plan.plan.tasks[1].depends_on[0],"index");assert.equal(local.plan.revision,5);assert.equal(local.message.revision,5);assert.equal(local.message.text,"Keep my typed answer");assert.equal(local.request,undefined);
  assert.equal(draftEdits({},id).message,undefined);
});
test("API stages are explicit, revision-bound and never launch implementation on draft save or manual commit", async () => {
  const calls=[];const client=new ApiClient({url:"https://fixture.example",token:"disposable-fixture-token-12345"},async(url,options)=>{
    calls.push({url,body:options.body?JSON.parse(options.body):null,method:options.method});
    return new Response(JSON.stringify({id:"draft",revision:1}));
  });
  await client.createBrainstorm("project-one","Explore search","claude","create-key");
  await client.answerBrainstorm("draft/one",{answers:{target:["ios"]},revision:2},"answer-key");
  await client.saveBrainstorm("draft/one",plan,3,"save-key");
  await client.configureBrainstorm("draft/one",false,4,"mode-key");
  await client.commitBrainstorm("draft/one",5,"commit-key");
  assert.deepEqual(calls.map(row=>new URL(row.url).pathname),["/api/v1/brainstorms","/api/v1/brainstorms/draft%2Fone/messages","/api/v1/brainstorms/draft%2Fone","/api/v1/brainstorms/draft%2Fone","/api/v1/brainstorms/draft%2Fone/commit"]);
  assert.deepEqual(calls[0].body,{project:"project-one",idea:"Explore search",brain_harness:"claude",idempotency_key:"create-key"});
  assert.deepEqual(calls[3].body,{autopilot:false,revision:4,idempotency_key:"mode-key"});
  assert.deepEqual(calls[4].body,{revision:5,idempotency_key:"commit-key"});
  assert.ok(calls.every(row=>!row.url.includes("token")&&row.method==="POST"));
});
test("brainstorm board projection survives paging separately from six execution lanes", () => {
  const incoming={cards:[{id:"a",status:"waiting_dependencies"}],brainstorms:[{id:"draft",status:"needs_answers"}],lanes:["backlog","plan","implement","test","review","done"]};
  const merged=mergeBoardPage({cards:[],brainstorms:[{id:"stale"}]},incoming,true);
  assert.deepEqual(merged.brainstorms,incoming.brainstorms);assert.equal(merged.lanes.length,6);
  assert.equal(activityLabel(merged.cards[0]),"Waiting for prerequisite");
});
test("native routes expose plans without developer JSON and keep Add to To do explicit", () => {
  const read=path=>fs.readFileSync(new URL(path,import.meta.url),"utf8");
  assert.match(read("../src/app/run/[id].tsx"),/<PlanView/);assert.match(read("../src/app/card/[id].tsx"),/<PlanView/);
  const screen=read("../src/app/brainstorm/[id].tsx");
  assert.match(screen,/disabled=\{!draft.can_commit/);assert.match(screen,/answeredQuestions\(draft.questions, message.answers\)/);
  assert.match(screen,/Creates manual To do/);assert.match(screen,/draft.autopilot \?/);assert.doesNotMatch(screen,/JSON.stringify|Linking|fetch\(/);
  assert.match(read("../src/components/BrainstormForms.tsx"),/accessibilityRole="checkbox"/);
  assert.doesNotMatch(read("../src/components/PlanView.tsx"),/JSON.stringify|monospaced/);
});
