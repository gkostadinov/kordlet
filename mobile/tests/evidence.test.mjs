import test from "node:test";
import assert from "node:assert/strict";
import { firstAgentEvidence, quickDraft, repositoryDefault, sessionResume } from "../src/lib/evidence.ts";
test("resume text requires explicit saved-session evidence and preserves the server's shell quoting", () => {
  const session = { stage:"implement", persistent:true, resumable:true, copy_command:"Set-Location -LiteralPath 'C:\\work dir'; if ($?) { & 'codex' 'resume' 'session-id' }" };
  assert.equal(sessionResume(session).command, session.copy_command);
  assert.equal(sessionResume({ ...session, copy_command:null }).command, null);
  assert.equal(sessionResume({ ...session, resumable:false }).command, null);
  assert.equal(sessionResume({ ...session, persistent:undefined }).command, null);
});
test("context-only and ephemeral sessions never expose a resume command", () => {
  const session = { stage:"evidence_answer", persistent:true, resumable:true, copy_command:"must not appear" };
  assert.deepEqual(sessionResume(session), {command:null,label:"Context only · not saved"});
  assert.deepEqual(sessionResume({...session,stage:"plan",persistent:false}), {command:null,label:"Ephemeral · not saved"});
});
test("repository default is used only when discovery confirms that exact branch", () => {
  assert.equal(repositoryDefault({ available:true, default_branch:"trunk", branches:[{name:"trunk",protected:true}] }), "trunk");
  assert.equal(repositoryDefault({ available:false, default_branch:"main", branches:[] }), undefined);
  assert.equal(repositoryDefault({ available:true, default_branch:"main", branches:[{name:"preview",protected:false}] }), undefined);
});
test("one prompt starts autopilot without pinning all swarm tasks to a default harness", () => {
  const draft = quickDraft(
    " Build the release checklist\nInclude exact acceptance checks. ",
    "preview",
  );
  assert.equal(draft.title, "Build the release checklist");
  assert.equal(draft.autopilot, true);
  assert.ok(!("assignee" in draft));
  assert.equal(draft.target_branch, "preview");
});
test("unset defaults stay absent so the controller can resolve project policy", () => {
  assert.ok(!("target_branch" in quickDraft("Build it")));
  assert.equal(quickDraft("Build it", null).target_branch, null);
  assert.throws(() => quickDraft("  "));
});
test("first-agent timing requires a real action receipt and never uses lease assignment", () => {
  const created = "2026-10-24T01:00:00Z";
  assert.equal(firstAgentEvidence(created, undefined), null);
  assert.equal(firstAgentEvidence(created, null), null);
  const actual = firstAgentEvidence(created, "2026-10-24T01:00:03.250Z");
  assert.equal(actual.elapsed_seconds, 3.25);
  assert.equal(firstAgentEvidence("invalid", created).elapsed_seconds, null);
});
