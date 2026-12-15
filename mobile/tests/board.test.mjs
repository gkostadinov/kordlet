import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { activityLabel, completionLabel, externalProvider, matchesCardMetadata } from "../src/lib/board.ts";

test("current stage receipts distinguish dispatch from real execution", () => {
  const card = { status: "reviewing", first_action_at: "2026-10-24T01:00:00Z" };
  assert.equal(activityLabel(card), "Waiting for worker");
  assert.equal(activityLabel({ ...card, current_stage_dispatched_at: "2026-10-24T01:02:00Z" }), "Starting agent");
  assert.equal(activityLabel({ ...card, current_stage_started_at: "2026-10-24T01:02:01Z" }), "Processing");
  assert.equal(activityLabel({ status: "deploying" }), "Waiting for worker");
  assert.equal(activityLabel({ status: "planned" }), undefined);
});

test("Done describes the server's recorded completion action", () => {
  for (const [action, label] of [["verify", "Verified only · not merged"], ["merge", "Merged"], ["deploy", "Deployed"]]) {
    assert.equal(completionLabel({ lane: "done", completion: { action } }), label);
    assert.equal(completionLabel({ lane: "review", completion: { action } }), undefined);
  }
  assert.equal(completionLabel({ lane: "done" }), "Complete");
  assert.equal(completionLabel({ lane: "done", target_branch: "wrong-current-target", completion: { action: "merge", target_branch: "verified-target" } }), "Merged into verified-target");
  assert.equal(completionLabel({ lane: "done", target_branch: "not-merged", completion: { action: "verify" } }), "Verified only · not merged");
  assert.equal(completionLabel({ lane: "done", completion: { action: "verify" }, publication: { status: "merged", target_branch: "trunk" } }), "Merged into trunk");
  assert.equal(completionLabel({ lane: "done", completion: { action: "verify" }, publication: { status: "queued", target_branch: "trunk" } }), "Verified only · not merged");
});
test("external reports never borrow Kordlet verification or worker-start claims", () => {
  assert.equal(completionLabel({ lane:"done", managed_externally:true, completion:{action:"externally_reported",verified:false} }), "Reported complete · unverified");
  assert.equal(completionLabel({ lane:"done", managed_externally:true }), "Reported complete · unverified");
  assert.equal(activityLabel({ managed_externally:true, external_status:"active", status:"implementing" }), "Reported active");
  assert.equal(activityLabel({ managed_externally:true, external_status:"queued", status:"idle" }), "Reported queued");
});
test("unknown external tools do not silently become Codex", () => {
  assert.equal(externalProvider({ assignee:{}, origin:{tool:"external-tool"} }), "external-tool");
  assert.equal(externalProvider({ assignee:{} }), "Agent not reported");
  assert.equal(externalProvider({ assignee:{harness:"codex"}, origin:{tool:"codex-subagent"} }), "Codex");
});
test("metadata-only history remains unverified even without a completion receipt", () => {
  const card = {lane:"done",status:"imported_history",managed_externally:true,origin:{source:"session_history"}};
  assert.equal(completionLabel(card), "Imported history · unverified");
  assert.equal(activityLabel(card), "Imported history · unverified");
  assert.equal(completionLabel({...card,completion:{action:"verify"}}), "Imported history · unverified");
});
test("board search matches approved card metadata without consulting private context", () => {
  const history = {title:"Design notes",description:"Imported history",assignee:{},origin:{provider:"claude",machine:"Laptop North",thread_id:"session-42",session_key:"private-index-key"},transcript:"Never search transcript bodies"};
  for (const term of ["design", " HISTORY ", "CLAUDE", "laptop north", "session-42"]) assert.equal(matchesCardMetadata(history, term), true);
  for (const term of ["private-index-key", "transcript bodies", "no match"]) assert.equal(matchesCardMetadata(history, term), false);
  assert.equal(matchesCardMetadata({title:"Fix export",assignee:{harness:"codex",worker_id:"worker-one"}}, "build desktop", [{id:"worker-one",machine:"Build Desktop"}]), true);
  assert.equal(matchesCardMetadata({title:"Fix export",assignee:{}}, ""), true);
});

test("history pages deduplicate and survive refresh while ordinary cards stay authoritative", async () => {
  const { mergeBoardPage } = await import("../src/lib/board.ts");
  const history = (id, title = id) => ({id,title,status:"imported_history",origin:{source:"session_history"}});
  const first = {cards:[{id:"active",status:"planning"},history("new")],lanes:["plan","done"],total:4,history_total:3,next_cursor:"1"};
  const older = {cards:[{id:"active",status:"implementing"},history("new","Updated title"),history("old")],lanes:first.lanes,total:4,history_total:3,next_cursor:"2"};
  const loaded = mergeBoardPage(first,older,true);
  assert.equal(loaded.cards.length,3);
  assert.equal(loaded.cards.find(c=>c.id==="active").status,"implementing");
  assert.equal(loaded.cards.find(c=>c.id==="new").title,"Updated title");
  const refreshed = mergeBoardPage(loaded,{...first,cards:[history("new","Fresh title")],next_cursor:"1"},false,true);
  assert.deepEqual(refreshed.cards.map(c=>c.id),["new","old"]);
  assert.equal(refreshed.cards[0].title,"Fresh title");
  assert.equal(refreshed.next_cursor,"2");
  const exhausted = mergeBoardPage(refreshed,{...first,cards:[history("last")],next_cursor:null},true);
  assert.equal(mergeBoardPage(exhausted,first,false,true).next_cursor,null);
  const switched = mergeBoardPage(null,{...first,cards:[history("another-project")],next_cursor:"1"});
  assert.deepEqual(switched.cards.map(c=>c.id),["another-project"]);
});

test("the card screen shows the controller's Done reason only for a verified card", () => {
  // The controller now explains every lane a card cannot take, so most cards carry a Done reason.
  const screen = fs.readFileSync(new URL("../src/app/card/[id].tsx", import.meta.url), "utf8");
  assert.match(screen, /card\.status === "verified" && card\.transition_blocked\?\.done && \(/);
  assert.doesNotMatch(screen, /\{card\.transition_blocked\?\.done && \(/);
});
