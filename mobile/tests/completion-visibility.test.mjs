import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import { hasPublishedTarget } from '../src/lib/followups.ts';
import { visibleRecovery } from '../src/lib/recovery.ts';
const source=fs.readFileSync(new URL('../../swarmhub/static/app.js',import.meta.url),'utf8');
const names=['hasPublishedTarget','visibleRecovery'];
const web=vm.runInNewContext(names.map(name=>source.slice(source.indexOf('function '+name+'('),source.indexOf('\nfunction ',source.indexOf('function '+name+'(')+1))).join('\n')+'\n({'+names.join(',')+'})');
const head='a'.repeat(40),integrated='b'.repeat(40);
test('own merged receipts suppress only the same exact source and current actionable target',()=>{
  for(const action of ['merge','deploy']) {
    const run={completion:{action,head,target_branch:'stable'},target_branch:'stable',verified_commit:head,followup_actions:{merge:{available:true,source_head:head,target_branch:'stable'}}};
    for(const check of [hasPublishedTarget,web.hasPublishedTarget]) {
      assert.equal(check(run,run.followup_actions.merge.target_branch),true);
      const otherTarget={...run,followup_actions:{merge:{...run.followup_actions.merge,target_branch:'next'}}};
      assert.equal(check(otherTarget,otherTarget.followup_actions.merge.target_branch),false);
      assert.equal(check({...run,followup_actions:{merge:{available:true,source_head:integrated}}},'stable'),false);
      assert.equal(check({...run,completion:{action:'verify',head,target_branch:'stable'}},'stable'),false);
      assert.equal(check({...run,completion:undefined},'stable'),false);
      assert.equal(check({...run,followup_actions:undefined,verified_commit:undefined},'stable'),false);
    }
  }
});
test('delegated publication remains evidence while a different destination remains actionable',()=>{
  const run={completion:{action:'verify',head},publication:{status:'merged',source_head:head,integrated_head:integrated,target_branch:'stable',run_id:'child'},followup_actions:{merge:{available:true,source_head:head}}};
  for(const check of [hasPublishedTarget,web.hasPublishedTarget]) {
    assert.equal(check(run,'stable'),true);
    assert.equal(check(run,'another'),false);
    assert.equal(check({...run,publication:{...run.publication,status:'queued'}},'stable'),false);
    assert.equal(check({...run,followup_actions:{merge:{source_head:integrated}}},'stable'),true);
  }
});
test('successful terminal recovery banners disappear without hiding active or owner-needed recovery',()=>{
  for(const status of ['completed','running','failed','blocked']) for(const recoveryStatus of ['recovered','waiting','needs_owner']) {
    const recovery={status:recoveryStatus,summary:'Recorded recovery',attempt:1,limit:3,requires_owner:recoveryStatus==='needs_owner'};
    const value={status,recovery};
    assert.deepEqual(visibleRecovery(value)??null,web.visibleRecovery(value)??null);
    assert.equal(!!visibleRecovery(value),!(status==='completed'&&recoveryStatus==='recovered'));
  }
  assert.equal(visibleRecovery(undefined),undefined);
});
test('permanently terminal imported-history metadata does not hide its question recovery',()=>{
  const recovery={status:'recovered',summary:'Question answered',attempt:1,limit:3,requires_owner:false};
  for(const value of [{status:'completed',kind:'session_history',recovery},{status:'completed',origin:{source:'session_history'},recovery}]) { assert.equal(visibleRecovery(value),recovery); assert.equal(web.visibleRecovery(value),recovery); }
});
