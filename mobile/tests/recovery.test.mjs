import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import { recoveryActive, recoveryAction, recoveryAttempts, recoveryLabel, RecoveryRequests } from '../src/lib/recovery.ts';
import { activityLabel, completionLabel } from '../src/lib/board.ts';
import { ApiClient } from '../src/lib/api.ts';
const recovery={status:'needs_owner',reason_code:'code_finding',summary:'A focused check failed.',next_action:'repair',job_id:'job-test',attempt:1,limit:3,stage:'test',requires_owner:true,updated_at:'2026-10-24T12:00:00Z'};
const source=fs.readFileSync(new URL('../../swarmhub/static/app.js',import.meta.url),'utf8');
const names=['recoveryLabel','recoveryActive','recoveryAttempts','recoveryAction'];
const web=vm.runInNewContext(names.map(name=>source.slice(source.indexOf('function '+name+'('),source.indexOf('\nfunction ',source.indexOf('function '+name+'(')+1))).join('\n')+'\n({'+names.join(',')+'})');
test('optional recovery does not change existing activity or completion labels',()=>{
 assert.equal(recoveryLabel(),null);assert.equal(recoveryAction(),null);assert.equal(recoveryActive(),false);
 assert.equal(activityLabel({status:'reviewing'}),'Waiting for worker');
 assert.equal(completionLabel({lane:'done',completion:{action:'verify'},recovery}), 'Verified only · not merged');
 assert.equal(activityLabel({status:'imported_history',recovery}), 'Imported history · unverified');
 assert.equal(recoveryLabel({...recovery,status:'new_unknown_state'}),null);
});
test('web and native agree on recorded state, exact attempts, and owner actions',()=>{
 for(const status of ['queued','running','waiting','recovered','needs_owner','unknown','toString','constructor','__proto__'])for(const next_action of ['retry','repair','settings',null])for(const stage of ['test','answer','merge','deploy','health']){
  const value={...recovery,status,next_action,stage};
  for(const [name,fn]of Object.entries({recoveryActive,recoveryAction,recoveryAttempts,recoveryLabel}))assert.equal(web[name](value),fn(value),name+':'+status+':'+next_action+':'+stage);
 }
 assert.equal(recoveryAttempts({...recovery,attempt:0}), 'Attempts: 0 of 3');
 assert.equal(recoveryAttempts({...recovery,attempt:3}), 'Attempts: 3 of 3');
 assert.equal(recoveryAttempts({...recovery,attempt:undefined}),null);
 assert.equal(recoveryAction({...recovery,next_action:null}),null);
 assert.equal(recoveryAction({...recovery,job_id:null}),null);
 assert.equal(recoveryAction({...recovery,requires_owner:false}),null);
 for(const status of ['queued','running','waiting']){
  assert.equal(recoveryAction({...recovery,status}),null);
  assert.ok(!activityLabel({status:'failed',recovery:{...recovery,status}}).includes('Processing'));
 }
});
test('an uncertain repair retains one identity across views and coalesces concurrent requests',async()=>{
 const requests=new RecoveryRequests(),scope={},bodies=[];let created=0,release;
 const create=()=>`key-${++created}`;
 const send=key=>{bodies.push({job_id:'job-test',idempotency_key:key});return new Promise((resolve,reject)=>{release={resolve,reject};});};
 const first=requests.request(scope,'repair','run-one','job-test',create,send);
 const concurrent=requests.request(scope,'repair','run-one','job-test',create,send);
 assert.equal(first,concurrent);await Promise.resolve();release.reject(new Error('response lost'));await assert.rejects(first);
 const second=requests.request(scope,'repair','run-one','job-test',create,send);await Promise.resolve();release.resolve({ok:true});await second;
 assert.equal(created,1);assert.deepEqual(bodies[0],bodies[1]);
 await requests.request(scope,'repair','run-one','job-test',create,async()=>({ok:true}));assert.equal(created,2);
});
test('unconfirmed results keep identity while other jobs, actions, and connections are isolated',async()=>{
 const requests=new RecoveryRequests(),scope={},seen=[];let created=0;const key=()=>`key-${++created}`;
 const unconfirmed=k=>{seen.push(k);return Promise.resolve({ok:false});};
 await assert.rejects(requests.request(scope,'retry','run','job',key,unconfirmed),/did not confirm/);
 await requests.request(scope,'retry','run','job',key,async k=>{seen.push(k);return {ok:true};});
 assert.deepEqual(seen,['key-1','key-1']);
 const failure=async()=>{throw new Error('offline');};
 for(const [s,action,job]of [[scope,'retry','other-job'],[scope,'repair','job'],[{},'retry','job']]) await assert.rejects(requests.request(s,action,'run',job,key,failure));
 assert.equal(created,4);
});
test('repair sends only job identity and stable key, with no auto resubmission',async()=>{
 const calls=[];const api=new ApiClient({url:'https://fixture.example',token:'disposable-fixture-token-12345'},async(url,options)=>{calls.push({url,options});return new Response(JSON.stringify({error:'Repair is no longer permitted'}),{status:409});});
 await assert.rejects(api.repair('run/one','job-one','stable-key'),/Repair is no longer permitted/);
 assert.equal(calls.length,1);assert.equal(calls[0].url,'https://fixture.example/api/v1/runs/run%2Fone/repair');
 assert.deepEqual(JSON.parse(calls[0].options.body),{job_id:'job-one',idempotency_key:'stable-key'});
 assert.equal(calls[0].options.headers.Authorization,'Bearer disposable-fixture-token-12345');
});
