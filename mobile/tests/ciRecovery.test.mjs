import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";
import { ciRecoveryAttempts, ciRecoveryLabel } from "../src/lib/ciRecovery.ts";
import { activityLabel } from "../src/lib/board.ts";

test("native and web describe the exact bounded CI repair state without guessing generic job recovery", () => {
  const source=fs.readFileSync(new URL("../../swarmhub/static/app.js",import.meta.url),"utf8");
  const start=source.indexOf("function ciRecoveryLabel("),end=source.indexOf("\nfunction ",start+1);
  const web=vm.runInNewContext(source.slice(start,end)+"\nciRecoveryLabel");
  for(const status of ["queued","running","waiting","recovered","needs_owner","unexpected"])assert.equal(ciRecoveryLabel({status}),web({status}));
  assert.equal(ciRecoveryLabel(),null);assert.equal(ciRecoveryAttempts({attempt:1,limit:2}),"CI repair attempt 1 of 2");assert.equal(ciRecoveryAttempts({attempt:"1",limit:2}),null);
  assert.equal(activityLabel({status:"merging",ci_recovery:{status:"running"}}),"Repairing CI");
  assert.equal(activityLabel({status:"deleted",ci_recovery:{status:"running"}}),"In Trash");
  assert.equal(activityLabel({status:"restored_paused",ci_recovery:{status:"running"}}),"Restored · paused");
});
test("CI status uses recorded summary/attempt/child links and is hidden for deleted or paused tasks", () => {
  const read=file=>fs.readFileSync(new URL(file,import.meta.url),"utf8");
  const component=read("../src/components/CIRecoveryStatus.tsx");
  assert.match(component,/recovery.summary/);assert.match(component,/recovery.run_id !== runId/);assert.match(component,/View recorded CI activity/);
  assert.doesNotMatch(component,/fetch\(|Linking|retry\(|repair\(/);
  assert.match(read("../src/app/card/[id].tsx"),/!card.deleted_at && !card.restore_paused && <CIRecoveryStatus/);
  assert.match(read("../src/app/run/[id].tsx"),/!data.task_deleted && !data.restore_paused && <CIRecoveryStatus/);
});
