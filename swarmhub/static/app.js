'use strict';

const $ = (id) => document.getElementById(id);
const session = {
  get(key) { try { return sessionStorage.getItem(key); } catch { return null; } },
  set(key, value) { try { sessionStorage.setItem(key, value); } catch { /* Private mode may disable storage. */ } },
  remove(key) { try { sessionStorage.removeItem(key); } catch { /* No stored session to clear. */ } }
};
const state = {
  token: session.get('swarmhub.token') || '', epoch: 0, snapshot: null, selected: null,
  detail: null, view: 'runs', online: false, refreshing: null, managementRefresh: null,
  submitting: false, sending: false, controlling: false, cancelling: false, retrying: false, repairing: false, retryKeys: new Map(),
  drafts: new Map(), messageKeys: new Map(), messageModes: new Map(), fingerprints: new Map(), nodes: [], nodePermissions: new Map(), executionSettings: null, executionDraft: null, tab: 'work', lastSync: null,
  authenticated: false, authStatus: null, signingIn: false, accessRefresh: null, passkeyAbort: null,
  projectEditing: null, projectSaving: false, projectPreviewEpoch: 0,
  brainstormId: null, brainstorms: new Map(), brainstormLoading: false,
  quickCI: new Map(), ciUpdating: new Set(), trash: [], trashProject: null, trashLoading: false, trashError: '', lifecycleVersion: 0, lifecycleKeys: new Map(), lifecycleBusy: new Set(), deleting: null,
  cards: [], boardTotal: 0, boardHistoryTotal: 0, boardHistoryOpen: false, boardAppliedQuery: '', boardSearchTimer: null, boardSearching: false, boardVersion: 0, boardCursor: null, boardExpanded: false, boardLoadingMore: false, boardLoading: false, boardPageError: '', boardLaneLimits: {}, boardQuery: '', boardQueryProject: '', boardProject: session.get('kordlet.project') || '', boardLane: 'backlog', boardRefresh: null, card: null, cardId: null, editCard: null, branches: new Map(), moving: new Set(), dragCard: null, quickSubmitting: false, artifactURLs: new Map(), artifactRun: null
};
// One memory-only scroll policy for task and draft conversations.
let feedController = null, feedKey = null;
function destroyFeed() { feedController?.destroy(); feedController=null; feedKey=null; }
function ensureFeed(kind, id) {
  const key=kind+':'+id;
  if(feedKey!==key) {
    destroyFeed(); feedKey=key;
    const draft=kind==='brainstorm', scroller=$(draft?'brainstorm-feed':'conversation-feed');
    const latest=$(draft?'brainstorm-latest':'new-messages'); latest.hidden=true;
    feedController=window.KordletConversation.create({scroller,content:$(draft?'brainstorm-feed-content':'conversation-feed-content'),key,onState:({following,unread})=>{latest.hidden=following;latest.textContent=unread?'New updates · Back to latest ↓':'Back to latest ↓';}});
  }
  return feedController;
}
function finishFeed(kind,id,signature) {
  const updated=changed('feed-updates:'+kind+':'+id,signature);
  feedController?.afterUpdate({kind:updated?'activity':'resize'});
}
function feedAnchor(id) {
  const target=$(id), feed=target?.closest('.conversation-feed'); if(!target||!feed||target.hidden)return;
  feedController?.pauseFollowing();
  if(target.tagName==='DETAILS')target.open=true;
  feed.scrollTop+=target.getBoundingClientRect().top-feed.getBoundingClientRect().top-16;
  target.focus({preventScroll:true});
}
function syncConversationLayout() {
  document.body.classList.toggle('conversation-mode',(state.view==='brainstorm'&&!!state.brainstormId)||(state.view==='runs'&&!!(state.selected||state.cardId)));
  document.documentElement.style.setProperty('--conversation-height',(window.visualViewport?.height||window.innerHeight)+'px');
}
window.visualViewport?.addEventListener('resize',syncConversationLayout);
window.addEventListener('resize',syncConversationLayout);
const lanes = [['brainstorm','Brainstorming'],['backlog','To do'],['plan','Plan'],['implement','Implement'],['test','Test'],['review','Review'],['done','Done']];
const terminal = new Set(['completed', 'succeeded', 'failed', 'cancelled', 'blocked']);
const symbols = { queued: '○', running: '◉', planning: '◉', succeeded: '✓', completed: '✓', failed: '×', cancelled: '−', blocked: '!', skipped: '−', waiting: '○' };
const stages = [['plan', 'Plan'], ['implement', 'Implement'], ['test', 'Test'], ['review', 'Review'], ['deploy', 'Deploy'], ['health', 'Health']];
const harnessName = (name) => ({ codex: 'Codex', claude: 'Claude' }[name] || name || 'Not reported');

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = String(text);
  return node;
}
const iconPaths = {
  plus:'M10 4v12M4 10h12', send:'M10 16V4M5 9l5-5 5 5', board:'M3 4h14v12H3zM7.5 4v12M12.5 4v12', machines:'M3 3h14v10H3zM7 17h6M10 13v4',
  brainstorm:'M4 3h12v10h-6l-5 4v-4H4zM7 7h6M7 10h3',
  trash:'M4 6h12M7 6V3h6v3M5 6l1 12h8l1-12M8 9v6M12 9v6',
  pause:'M7 4v12M13 4v12', play:'m6 3 10 7-10 7z', branch:'M5 3v10a3 3 0 0 0 6 0V9a4 4 0 0 1 4-4M3 3h4M13 3h4v4',
  backlog:'M3 5h14v12H3zM3 10h4l1 2h4l1-2h4', plan:'M5 2h7l4 4v12H5zM12 2v5h4M8 11h5M8 14h3',
  implement:'m7 5-5 5 5 5M13 5l5 5-5 5M11 3 9 17', test:'M7 2h6M8 2v6L3 16v2h14v-2l-5-8V2M6 12h8',
  review:'M2 10s3-6 8-6 8 6 8 6-3 6-8 6-8-6-8-6M13 10a3 3 0 1 1-6 0 3 3 0 0 1 6 0',
  done:'m4 10 4 4 8-9', waiting:'M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0', running:'M10 3a7 7 0 1 1-7 7M10 7v4l3 2',
  failed:'M5 5l10 10M15 5 5 15', blocked:'M10 5v6M10 15v.1M10 2l8 15H2z', skipped:'M4 10h12'
};
function icon(name) {
  const node = document.createElementNS('http://www.w3.org/2000/svg', 'svg'); node.setAttribute('viewBox','0 0 20 20'); node.setAttribute('class','ui-icon'); node.setAttribute('aria-hidden','true');
  const path = document.createElementNS('http://www.w3.org/2000/svg','path'); path.setAttribute('d',iconPaths[name] || iconPaths.waiting); node.append(path); return node;
}
function statusIcon(status) { return icon(({queued:'waiting',planning:'running',succeeded:'done',completed:'done',cancelled:'skipped'})[status] || status); }
function isHistory(value) { return value?.kind === 'session_history' || value?.origin?.source === 'session_history' || value?.status === 'imported_history'; }
function isBrainstorm(value) { return value?.type === 'brainstorm' || value?.kind === 'brainstorm' || value?.lane === 'brainstorm'; }
function needsProjectSetup(project) { return !!project?.history_only || !!project?.catalog || (!!project?.managed && project.readiness?.status !== 'ready'); }
function ciDefault(project) { return project?.ci_autofix !== false; }
function completionText(value) {
  if (value?.publication?.status === 'merged') return value.publication.target_branch ? 'Merged into ' + value.publication.target_branch : 'Merged';
  const receipt = value?.completion;
  if (receipt?.action === 'verify') return 'Verified only · not merged';
  if (receipt?.action === 'merge') return receipt.target_branch ? 'Merged into ' + receipt.target_branch : 'Merged';
  if (receipt?.action === 'deploy') return 'Deployed';
  return 'Completed';
}
function hasPublishedTarget(run, target) {
  const source = run.followup_actions?.merge?.source_head || run.verified_commit;
  if (!target || !/^[a-f0-9]{40}$/.test(source || '')) return false;
  const receipt = run.completion, publication = run.publication;
  return !!(publication?.status === 'merged' && publication.target_branch === target && [publication.source_head, publication.integrated_head].includes(source)
    || ['merge','deploy'].includes(receipt?.action) && receipt.head === source && receipt.target_branch === target);
}
function followupKind(run = state.detail) {
  const kind = state.messageModes.get(run?.id);
  return kind === 'task' ? 'task' : isHistory(run) ? 'question' : 'auto';
}
function waitingAnswer(job) { return job.stage === 'answer' && job.status !== 'succeeded' && job.dispatch?.reason === 'automatic_recovery_waiting'; }
function cardState(card) {
  if (card.deleted_at) return ['cancelled',card.managed_externally?'Hidden':'Deleted'];
  if (card.restore_paused) return ['waiting','Restored · paused'];
  if (isBrainstorm(card)) return [card.status === 'ready' ? 'ready' : card.status === 'blocked' ? 'blocked' : card.status === 'failed' ? 'failed' : 'waiting', brainstormLabel(card.status)];
  if (card.status === 'waiting_dependencies') return ['waiting','Waiting for prerequisite'];
  if (isHistory(card)) return ['history', 'Imported history · unverified'];
  if (card.managed_externally) {
    if (card.status === 'externally_reported') return ['ready','Reported complete · unverified'];
    if (card.external_status === 'active') return ['processing', ({plan:'Planning',implement:'Implementing',test:'Testing',review:'Reviewing'})[card.external_stage] ? ({plan:'Planning',implement:'Implementing',test:'Testing',review:'Reviewing'})[card.external_stage] + ' in external session' : 'Reported active'];
    if (card.external_status === 'queued') return ['waiting','Queued in Agent Hub'];
    return [card.status === 'failed' ? 'failed' : card.status === 'blocked' ? 'blocked' : 'cancelled', human(card.external_status) + ' · external'];
  }
  if (card.recovery?.status !== 'recovered' && recoveryLabel(card.recovery)) return [card.recovery.requires_owner ? 'blocked' : 'waiting', recoveryLabel(card.recovery)];
  if (card.ci_recovery?.status !== 'recovered' && ciRecoveryLabel(card.ci_recovery)) return [card.ci_recovery.requires_owner?'blocked':'waiting',ciRecoveryLabel(card.ci_recovery)];
  if (['planning','implementing','testing','reviewing','merging','deploying'].includes(card.status)) return card.current_stage_started_at ? ['processing','Processing'] : card.current_stage_dispatched_at ? ['waiting','Starting agent'] : ['waiting','Waiting for a worker'];
  if (['planned','implemented','tested','verified'].includes(card.status)) return ['ready',card.autopilot ? 'Stage complete' : 'Ready for next stage'];
  if (card.status === 'queued' || card.queued_for_auto) return ['waiting','Waiting for a worker'];
  if (card.status === 'blocked') return ['blocked','Blocked'];
  if (card.status === 'failed') return ['failed','Failed'];
  if (card.status === 'completed') return ['completed',completionText(card)];
  if (card.status === 'cancelled') return ['cancelled','Stopped'];
  return ['idle','Not started'];
}
function human(value) { return String(value || 'unknown').replaceAll('_', ' ').replaceAll('.', ' · '); }
function date(value) { return new Date(typeof value === 'number' ? value * 1000 : value); }
function when(value, full = false) {
  if (!value) return '';
  const result = date(value);
  if (Number.isNaN(result.getTime())) return '';
  return full ? result.toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : result.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
}
function short(value, length = 90) {
  const text = String(value || '').replace(/\s+/g, ' ').trim();
  return text.length > length ? text.slice(0, length - 1) + '…' : text;
}
let noticeTimer;
function notice(text = '', kind = '') {
  clearTimeout(noticeTimer);
  $('notice').textContent = text;
  $('notice').className = 'notice' + (kind ? ' ' + kind : '');
  $('notice').hidden = !text;
  if (text && kind === 'success') noticeTimer = setTimeout(() => { if ($('notice').textContent === text) notice(); }, 6000);
}
function badge(status) { return el('span', 'badge ' + (Object.hasOwn(symbols, status) ? status : ''), human(status)); }
function details(data, label = 'Recorded evidence', key = '') {
  const node = el('details', 'evidence');
  if (key) node.dataset.key = key;
  node.append(el('summary', '', label), el('pre', '', JSON.stringify(data, null, 2)));
  return node;
}
function changed(key, value) {
  const fingerprint = JSON.stringify(value);
  if (state.fingerprints.get(key) === fingerprint) return false;
  state.fingerprints.set(key, fingerprint);
  return true;
}
function replacePreserving(container, content) {
  const opened = new Set([...container.querySelectorAll('details[open][data-key]')].map((item) => item.dataset.key));
  const scroll = container.scrollTop;
  const focus = document.activeElement;
  const focusKey = container.contains(focus) ? focus.closest('[data-key]')?.dataset.key : null;
  container.replaceChildren(...content);
  for (const item of container.querySelectorAll('details[data-key]')) {
    if (opened.has(item.dataset.key)) item.open = true;
    if (focusKey === item.dataset.key) item.querySelector('summary')?.focus({ preventScroll: true });
  }
  container.scrollTop = scroll;
}
function connection(ok, text) {
  state.online = ok;
  $('connection-dot').className = 'status-dot ' + (ok ? 'live' : 'error');
  $('connection-state').textContent = text;
  syncControls();
}
function syncControls() {
  $('run-send-activity').hidden=!(state.sending&&state.sendingRun===state.selected);
  $('pause').disabled = !state.online || state.controlling;
  $('submit-idea').disabled = !state.online || state.submitting || !$('project').value || !$('brain').value;
  $('submit-message').disabled = !state.online || state.sending || !state.detail || (followupKind() === 'task' && state.detail.followup_actions?.task?.available !== true);
  $('followup-mode-chat').disabled = !state.online || state.sending || !state.detail;
  $('followup-mode-task').disabled = !state.online || state.sending || state.detail?.followup_actions?.task?.available !== true;
  for (const button of document.querySelectorAll('[data-merge-followup]')) button.disabled = !state.online || state.sending || state.detail?.followup_actions?.merge?.available !== true;
  for (const button of document.querySelectorAll('[data-message]')) button.disabled = !state.online || state.sending || !state.detail;
  $('retry-run').hidden = true;
  for (const button of document.querySelectorAll('[data-retry-job], [data-recovery-action]')) { button.disabled = !state.online || state.retrying || state.repairing; }
  const finished = terminal.has(state.detail?.status) && !recoveryActive(state.detail?.recovery);
  $('cancel-run').hidden = !!state.detail && finished;
  $('cancel-run').disabled = !state.online || !state.detail || finished || state.cancelling;
  $('show-enroll').disabled = !state.online;
  $('refresh').disabled = !!state.refreshing;
  $('add-passkey').disabled = !state.online || !passkeysAvailable() || !state.authStatus?.passkeys_enabled;
  $('new-card').disabled = !state.online || !projectRows().length;
  $('new-brainstorm').disabled = !state.online || !state.boardProject;
  $('board-trash').disabled = !state.online || !state.boardProject;
  $('quick-ci-autofix').checked = state.quickCI.get(state.boardProject) ?? ciDefault(findProject(state.boardProject));
  $('quick-ci-autofix').disabled = !state.online || state.quickSubmitting;
  $('delete-run-task').hidden = !!state.card?.deleted_at || !!state.detail?.deleted_at || !(state.card?.id || state.detail?.card_id || state.detail?.source_card_id);
  $('delete-run-task').disabled = !state.online;
  if (state.view === 'brainstorm') syncBrainstormControls();
  $('quick-submit').disabled = !state.online || !state.boardProject || state.quickSubmitting;
  $('quick-todo').disabled = $('quick-submit').disabled;
  const currentProject = findProject(state.boardProject);
  const setup = needsProjectSetup(currentProject);
  if (!state.editCard && needsProjectSetup(selectedProject()) && $('card-autopilot').checked) $('submit-idea').disabled = true;
  if (setup) $('quick-submit').disabled = true;
  $('add-project').disabled = !state.online;
  $('manage-project').disabled = !state.online;
  $('manage-project').setAttribute('aria-label', currentProject?.managed ? 'Edit current project' : 'Project details');
  $('project-readiness').textContent = currentProject?.readiness?.message || '';
  $('project-readiness').classList.toggle('needs-setup', !!setup);
  $('selected-card-ci').disabled=!state.online||!state.card||!!state.card?.deleted_at||!!state.card?.restore_paused||!!state.card?.managed_externally||state.ciUpdating.has(state.card?.id);
  $('card-mode').disabled = !state.online || !state.card || !!state.card.deleted_at || !!state.card.restore_paused || !!state.card.managed_externally || state.card.lane === 'done';
}
function ciRecoveryLabel(recovery) {
  return recovery ? ({queued:'CI repair queued',running:'Repairing CI',waiting:'CI repair waiting',recovered:'CI repaired',needs_owner:'CI needs attention'})[recovery.status] || null : null;
}
function ciRecoveryStatus(recovery, currentRun, compact = false) {
  const box=el('div'),label=ciRecoveryLabel(recovery);if(!label)return box;
  box.className='recovery-status ci-recovery '+(recovery.status==='needs_owner'?'needs-owner':recovery.status==='recovered'?'recovered':'pending')+(compact?' compact':'');
  const attempts=recoveryAttempts(recovery);
  if(compact){box.append(el('p','recovery-line',[label,attempts?`${recovery.attempt}/${recovery.limit}`:''].filter(Boolean).join(' · ')));box.title=recovery.summary || label;return box;}
  box.setAttribute('role','status');box.append(el('p','recovery-heading',label));if(recovery.summary)box.append(el('p','recovery-summary',recovery.summary));if(attempts)box.append(el('p','recovery-attempts',attempts));
  if(recovery.run_id&&recovery.run_id!==currentRun){const link=el('a','text-button','View CI repair task');link.href='#run/'+encodeURIComponent(recovery.run_id);box.append(link);}
  if(state.detail?.id===currentRun){const activity=el('button','text-button','View recorded activity');activity.type='button';activity.addEventListener('click',()=>{setTab('activity');openEvidence();});box.append(activity);}
  return box;
}
function lifecycleLabel(card) { return card?.managed_externally || isHistory(card) ? 'Hide' : 'Delete'; }
function invalidateLifecycleReads() { state.lifecycleVersion+=1;state.boardVersion+=1;state.boardRefresh=null;state.refreshing=null; }
async function askDelete(cardOrId) {
  try {
    const card=typeof cardOrId==='string' ? await api('/cards/'+encodeURIComponent(cardOrId)) : cardOrId;
    const actual=card.card || card;if(!actual?.id || isBrainstorm(actual))return;
    state.deleting=actual;const hidden=lifecycleLabel(actual)==='Hide';
    $('delete-task-title').textContent=hidden?'Hide this task?':'Delete this task?';$('delete-task-name').textContent=actual.title;
    $('delete-task-description').textContent=hidden?'Hide this item from the board and recent runs. Its originating session and private archive stay unchanged. You can restore it from Trash.':'Move this task to Trash and cancel its queued work. Active workers receive a stop request; evidence and history are retained. Restoring it will leave automatic dispatch off.';
    $('delete-task-confirm').textContent=hidden?'Hide in Trash':'Move to Trash';$('delete-task-error').textContent='';$('delete-task-confirm').disabled=!state.online || state.lifecycleBusy.has(actual.id);$('delete-task-cancel').disabled=false;
    if(!$('delete-task-dialog').open)$('delete-task-dialog').showModal();$('delete-task-cancel').focus();
  }catch(error){notice(error.message,'error');}
}
async function taskLifecycle(card,action) {
  if(!card?.id || !state.online || state.lifecycleBusy.has(card.id))return;
  const identity=action+':'+card.id,epoch=state.epoch;if(!state.lifecycleKeys.has(identity))state.lifecycleKeys.set(identity,uuid());
  state.lifecycleBusy.add(card.id);invalidateLifecycleReads();if(action==='delete'){$('delete-task-confirm').disabled=true;$('delete-task-cancel').disabled=true;$('delete-task-error').textContent='';}renderTrash();
  try{
    const response=await api('/cards/'+encodeURIComponent(card.id)+'/'+action,{method:'POST',body:{idempotency_key:state.lifecycleKeys.get(identity)}});if(epoch!==state.epoch)return;
    const result=response.card || response;if(result.id!==card.id || action==='delete'&&!result.deleted_at || action==='restore'&&result.deleted_at)throw new Error('The controller did not confirm this change. Refresh, then retry the same request.');
    invalidateLifecycleReads();
    state.lifecycleKeys.delete(identity);
    if(action==='delete'){
      state.cards=state.cards.filter(item=>item.id!==card.id);if(state.snapshot)state.snapshot.runs=(state.snapshot.runs || []).filter(run=>run.id!==card.run_id&&run.id!==card.followup?.run_id&&run.card_id!==card.id&&run.source_card_id!==card.id);state.fingerprints.delete('board');state.fingerprints.delete('runs');renderRuns();
      $('delete-task-dialog').close();state.deleting=null;
      notice(result.deletion?.status==='cancellation_requested'?'Moved to Trash. Active workers have been asked to stop.':lifecycleLabel(card)==='Hide'?'Hidden from the board. The original session is unchanged.':'Moved to Trash. Evidence and history are retained.','success');
      if(state.cardId===card.id || state.detail?.card_id===card.id || state.detail?.source_card_id===card.id)location.hash='#board';else if(state.view==='board')renderBoard();
    }else{
      state.trash=state.trash.filter(item=>item.id!==card.id);renderTrash();notice(lifecycleLabel(card)==='Hide'?'Item restored to the board.':'Task restored paused. Choose Restart with a new Plan when ready.','success');
    }
    await refreshAfterMutation();
  }catch(error){if(epoch===state.epoch){const text=error.message+' The request identity is kept for a safe retry.';if(action==='delete')$('delete-task-error').textContent=text;else{state.trashError=text;renderTrash();}}}
  finally{state.lifecycleBusy.delete(card.id);if(epoch===state.epoch){$('delete-task-confirm').disabled=!state.online;$('delete-task-cancel').disabled=false;renderTrash();}}
}
function showTrash() {
  saveDraft();state.selected=null;state.detail=null;state.card=null;state.cardId=null;setView('trash');$('page-title').textContent='Trash';$('page-context').textContent='Deleted tasks';$('workspace-label').textContent=findProject(state.boardProject)?.name || 'Workspace';document.title='Kordlet · Trash';
  if(state.trashProject!==state.boardProject){state.trash=[];state.trashError='';state.trashProject=state.boardProject;}renderTrash();void refreshTrash();
}
function renderTrash() {
  if(state.view!=='trash')return;const box=$('trash-items'),content=[];
  if(state.trashError)content.push(el('p','error',state.trashError));
  for(const card of state.trash){const row=el('article','trash-item'),body=el('div','trash-item-body');body.append(el('h3','',card.title),el('p','',[(lifecycleLabel(card)==='Hide'?'Hidden ':'Deleted ')+when(card.deleted_at,true),card.deletion?.status==='cancellation_requested'?'Cancellation requested · waiting for active workers':lifecycleLabel(card)==='Hide'?'Original session unchanged':'Evidence retained'].join(' · ')));
    const actions=el('div','trash-item-actions'),record=el('a','text-button','View record');record.href='#card/'+encodeURIComponent(card.id);const restore=el('button','button quiet',state.lifecycleBusy.has(card.id)?'Restoring…':'Restore');restore.type='button';restore.disabled=!state.online || state.lifecycleBusy.has(card.id);restore.setAttribute('aria-label','Restore '+card.title);restore.addEventListener('click',()=>void taskLifecycle(card,'restore'));actions.append(record,restore);row.append(body,actions);content.push(row);}
  if(!state.trash.length)content.push(el('p',state.trashLoading?'loading':'empty',state.trashLoading?'Loading Trash…':'No deleted tasks in this project.'));
  box.replaceChildren(...content);
}
async function refreshTrash() {
  if(state.view!=='trash' || !state.boardProject || (!state.token&&!state.authenticated))return;
  const project=state.boardProject,epoch=state.epoch,version=state.lifecycleVersion;state.trashLoading=true;if(state.trashProject!==project){state.trashProject=project;state.trash=[];}$('workspace-label').textContent=findProject(project)?.name || project;renderTrash();
  try{const result=await api('/trash?project='+encodeURIComponent(project));if(epoch!==state.epoch||state.boardProject!==project||state.view!=='trash'||version!==state.lifecycleVersion)return;state.trash=result.cards || [];for(const card of state.trash)state.lifecycleKeys.delete('delete:'+card.id);state.trashError='';}
  catch(error){if(epoch===state.epoch&&state.boardProject===project&&version===state.lifecycleVersion)state.trashError=error.message;}
  finally{if(epoch===state.epoch&&state.boardProject===project&&version===state.lifecycleVersion){state.trashLoading=false;renderTrash();}}
}

function retryCandidate(run) {
  if (recoveryActive(run?.recovery)) return null;
  if (run?.retry) { const info = run.retry; const job = run.jobs?.find((item) => item.id === info.job_id); return info.available && info.job_id && ['plan','implement','test','review','answer'].includes(info.stage || job?.stage) ? { id: info.job_id, stage: info.stage || job.stage, attempt: job?.attempt || 0 } : null; }
  if (!run || isHistory(run) || !['failed','blocked'].includes(run.status)) return null;
  const jobs = run.jobs || [];
  if (jobs.some((job) => ['queued','running'].includes(job.status) || (['merge','deploy'].includes(job.stage) && job.attempt > 0))) return null;
  const candidates = jobs.filter((job) => ['plan','implement','test','review'].includes(job.stage) && ['failed','lost','blocked'].includes(job.status)
    && (job.cycle || 0) === (run.cycle || 0) && job.attempt >= 1 && job.attempt < 3
    && (job.depends_on || []).every((id) => jobs.find((prior) => prior.id === id)?.status === 'succeeded'));
  if (candidates.length !== 1) return null;
  const candidate = candidates[0];
  if (jobs.some((job) => job.id !== candidate.id && job.stage === 'implement' && (job.cycle || 0) === (run.cycle || 0) && ['failed','lost','blocked'].includes(job.status))) return null;
  return candidate;
}
function retryControl(runId, info, job = null, recovery = null) {
  const box = el('div', 'retry-control');
  if (recoveryActive(recovery) || recoveryAction(recovery)) return box;
  const stage = info?.stage || job?.stage;
  if (runId && info?.available && info.job_id && ['plan','implement','test','review','answer'].includes(stage)) {
    const button = el('button', 'button quiet retry-button', stage === 'answer' ? 'Retry question' : 'Retry failed stage'); button.type = 'button'; button.dataset.retryJob = info.job_id; button.disabled = !state.online || state.retrying;
    button.addEventListener('click', (event) => { event.stopPropagation(); void requestRetry(runId, { id: info.job_id, stage, attempt: job?.attempt || 0 }); }); box.append(button);
  } else if (info?.reason || info?.blocked_reason) box.append(el('p', 'retry-reason', info.reason || info.blocked_reason));
  return box;
}
async function requestRetry(runId, job) {
  if (!runId || !job || !state.online || state.retrying || state.repairing) return;
  const identity = runId + ':' + job.id, epoch = state.epoch;
  if (!state.retryKeys.has(identity)) state.retryKeys.set(identity, uuid());
  state.retrying = true; syncControls(); notice('Requesting retry…');
  try {
    const result = await api('/runs/' + encodeURIComponent(runId) + '/retry', { method:'POST', body:{job_id:job.id,idempotency_key:state.retryKeys.get(identity)} });
    if (state.epoch !== epoch) return;
    if (result.ok !== true) throw new Error('The controller did not confirm the retry.');
    state.retryKeys.delete(identity); notice('Retry accepted for ' + (job.stage === 'answer' ? 'the same question' : human(job.stage)) + '. Follow the live status for its progress.', 'success');
    state.fingerprints.delete('messages'); state.fingerprints.delete('board'); await refreshAfterMutation();
  } catch (error) { if (state.epoch === epoch) notice(error.message + ' The retry key is kept; retrying this request will not duplicate work.', 'error'); }
  finally { state.retrying = false; syncControls(); }
}
function recoveryLabel(recovery) {
  const labels = {queued:'Recovery queued',running:'Recovery in progress',waiting:'Recovery waiting',recovered:'Recovery completed',needs_owner:'Needs your attention'};
  return recovery && Object.hasOwn(labels, recovery.status) ? labels[recovery.status] : null;
}
function visibleRecovery(value, recovery = value?.recovery) {
  const history = value?.kind === 'session_history' || value?.origin?.source === 'session_history';
  return !history && value?.status === 'completed' && recovery?.status === 'recovered' ? null : recovery;
}
function recoveryActive(recovery) { return !!recovery && ['queued','running','waiting'].includes(recovery.status); }
function recoveryAttempts(recovery) {
  return recovery && Number.isInteger(recovery.attempt) && recovery.attempt >= 0 && Number.isInteger(recovery.limit) && recovery.limit > 0 ? `Attempts: ${recovery.attempt} of ${recovery.limit}` : null;
}
function recoveryAction(recovery) {
  if (!recoveryLabel(recovery) || !recovery.requires_owner || recoveryActive(recovery) || recovery.status === 'recovered') return null;
  if (recovery.next_action === 'settings') return 'settings';
  if (!recovery.job_id || ['merge','deploy','health'].includes(recovery.stage)) return null;
  if (recovery.next_action === 'repair' && recovery.stage !== 'answer') return 'repair';
  return recovery.next_action === 'retry' ? 'retry' : null;
}
function recoveryStatus(recovery, runId, compact = false, allowRepair = true) {
  const box = el('div');
  const label = recoveryLabel(recovery); if (!label) return box;
  const tone = recovery.status === 'needs_owner' ? 'needs-owner' : recovery.status === 'recovered' ? 'recovered' : 'pending';
  box.className = 'recovery-status ' + tone + (compact ? ' compact' : '');
  const attempts = recoveryAttempts(recovery);
  if (compact) {
    const text = [label, attempts ? `${recovery.attempt}/${recovery.limit}` : '', recovery.summary].filter(Boolean).join(' · ');
    box.append(el('p', 'recovery-line', text)); box.title = text; return box;
  }
  box.setAttribute('role', 'status');
  box.append(el('p', 'recovery-heading', label));
  if (recovery.summary) box.append(el('p', 'recovery-summary', recovery.summary));
  if (attempts) box.append(el('p', 'recovery-meta', attempts + (recovery.stage ? ' · ' + human(recovery.stage) : '')));
  if (typeof recovery.not_before === 'number' && Number.isFinite(recovery.not_before) && recovery.not_before > 0) box.append(el('p', 'recovery-meta', 'Scheduled for ' + date(recovery.not_before).toLocaleString()));
  const actions = el('div', 'recovery-actions');
  const action = recoveryAction(recovery);
  if (action && (action !== 'repair' || allowRepair) && (runId || action === 'settings')) {
    const button = el('button', 'button quiet', action === 'repair' ? 'Repair in Implement' : action === 'retry' ? recovery.stage === 'answer' ? 'Retry question' : 'Retry failed stage' : 'Machines & usage');
    button.type = 'button'; button.dataset.recoveryAction = action;
    button.disabled = !state.online || state.retrying || state.repairing;
    button.addEventListener('click', (event) => {
      event.stopPropagation();
      if (action === 'settings') $('machines-nav').click();
      else if (action === 'repair') void requestRepair(runId, recovery.job_id);
      else void requestRetry(runId, {id:recovery.job_id,stage:recovery.stage});
    }); actions.append(button);
  }
  if (runId) {
    const history = el('button', 'text-button', 'View recovery history'); history.type = 'button';
    history.addEventListener('click', () => { openEvidence(); setTab('activity', true); }); actions.append(history);
  }
  if (actions.childElementCount) box.append(actions);
  return box;
}
async function requestRepair(runId, jobId) {
  if (!runId || !jobId || !state.online || state.retrying || state.repairing) return;
  const identity = 'repair:' + runId + ':' + jobId, epoch = state.epoch;
  if (!state.retryKeys.has(identity)) state.retryKeys.set(identity, uuid());
  state.repairing = true; syncControls(); notice('Requesting repair in Implement…');
  try {
    const result = await api('/runs/' + encodeURIComponent(runId) + '/repair', {method:'POST',body:{job_id:jobId,idempotency_key:state.retryKeys.get(identity)}});
    if (state.epoch !== epoch) return;
    if (result.ok !== true) throw new Error('The controller did not confirm the repair.');
    state.retryKeys.delete(identity); notice('Repair accepted by the controller. Follow the recorded status for progress.', 'success');
    state.fingerprints.delete('messages'); state.fingerprints.delete('board'); await refreshAfterMutation();
  } catch (error) { if (state.epoch === epoch) notice(error.message + ' The request identity is kept; retrying will not duplicate work.', 'error'); }
  finally { state.repairing = false; syncControls(); }
}
function showLogin(reason = '') {
  $('login-error').textContent = reason;
  if (!$('login').open) $('login').showModal();
}
function expireSession() {
  state.token = '';
  state.authenticated = false;
  state.epoch += 1;
  session.remove('swarmhub.token');
  connection(false, 'Access required');
  showLogin('Your session has ended. Sign in again to continue.');
}
async function api(path, options = {}) {
  const { token = state.token, authPublic = false, ...request } = options;
  const epoch = state.epoch;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 18000);
  const headers = { Accept: 'application/json' };
  if (token) headers.Authorization = 'Bearer ' + token;
  if (request.body !== undefined) headers['Content-Type'] = 'application/json';
  try {
    const response = await fetch('/api/v1' + path, {
      ...request, body: request.body === undefined ? undefined : JSON.stringify(request.body),
      headers, cache: 'no-store', credentials: 'same-origin', referrerPolicy: 'no-referrer', signal: controller.signal
    });
    let data;
    try { data = await response.json(); } catch { data = {}; }
    if (!response.ok) {
      if (!authPublic && (response.status === 401 || response.status === 403) && token === state.token && epoch === state.epoch) expireSession();
      const error = new Error(data.error || data.message || `The controller returned HTTP ${response.status}.`);
      error.status = response.status;
      throw error;
    }
    return data;
  } catch (error) {
    if (error.name === 'AbortError') throw new Error('The controller did not respond in time.');
    if (error instanceof TypeError) throw new Error('Could not reach the controller.');
    throw error;
  } finally { clearTimeout(timer); }
}
function projectRows() {
  const projects = state.snapshot?.projects;
  if (Array.isArray(projects)) return projects.map((p) => typeof p === 'string' ? { id: p, name: p } : p);
  return Object.entries(projects || {}).map(([id, p]) => ({ id, ...(typeof p === 'object' ? p : { name: String(p) }) }));
}
function findProject(id) { return projectRows().find((p) => (p.id || p.project) === id); }
function selectedProject() { return findProject($('project').value); }
function syncProjectContext(project) {
  if (!findProject(project)) return;
  state.boardProject = project; $('board-project').value = project; session.set('kordlet.project', project);
}
function renderBrain(reset = false) {
  const p = selectedProject();
  const previous = reset ? '' : $('brain').value;
  const allowed = p?.allowed_harnesses || (p?.planner_harness ? [p.planner_harness] : []);
  $('brain').replaceChildren();
  if (!allowed.length) {
    const option = el('option', '', p ? 'Project default' : 'Choose a project first');
    option.value = p ? 'default' : '';
    $('brain').append(option);
  } else {
    for (const harness of allowed) {
      const option = el('option', '', harnessName(harness) + (harness === p.planner_harness ? ' · default' : ''));
      option.value = harness;
      $('brain').append(option);
    }
    $('brain').value = allowed.includes(previous) ? previous : allowed.includes(p.planner_harness) ? p.planner_harness : allowed[0];
  }
  $('brain').disabled = !p;
  projectNote();
  syncControls();
}
function renderProjects() {
  if (!changed('projects', projectRows())) return;
  const previous = $('project').value;
  const projects = [...projectRows()].sort((a, b) => Number(!!b.managed) - Number(!!a.managed));
  const placeholder = el('option', '', projects.length ? 'Choose a project' : 'No projects configured');
  placeholder.value = '';
  $('project').replaceChildren(placeholder);
  for (const p of projects) {
    const option = el('option', '', p.name || p.id || p.project);
    option.value = p.id || p.project;
    $('project').append(option);
  }
  if (findProject(previous)) $('project').value = previous;
  else if (projects.length === 1) $('project').value = projects[0].id || projects[0].project;
  $('project').disabled = !projects.length || !!state.editCard;
  const boardOptions = projects.map((p) => { const option = el('option', '', (p.name || p.id) + (p.kind === 'fixture' ? ' · system test' : '')); option.value = p.id || p.project; return option; });
  $('board-project').replaceChildren(...(boardOptions.length ? boardOptions : [el('option', '', 'No projects configured')]));
  if (findProject(state.boardProject)) $('board-project').value = state.boardProject;
  state.boardProject = projects.length ? $('board-project').value : '';
  session.set('kordlet.project', state.boardProject);
  $('board-project').disabled = !projects.length;
  const selected = new Set([...$('node-projects').querySelectorAll('input:checked')].map((input) => input.value));
  $('node-projects').replaceChildren();
  for (const p of projects) {
    const label = el('label', 'project-checkbox');
    const checkbox = document.createElement('input');
    checkbox.type = 'checkbox'; checkbox.name = 'projects'; checkbox.value = p.id || p.project;
    checkbox.checked = selected.has(checkbox.value) || projects.length === 1;
    label.append(checkbox, document.createTextNode(p.name || p.id));
    $('node-projects').append(label);
  }
  if (!projects.length) $('node-projects').append(el('p', 'empty', 'Enroll a project in the private controller configuration first.'));
  renderBrain();
}
function projectNote() {
  const p = selectedProject();
  $('project-note').textContent = !p ? 'Select an enrolled project.' : p.auto_deploy ? 'Trusted tests and independent review precede merge and deployment.' : p.publication?.mode === 'auto_merge' ? 'After trusted tests and independent review, merge into this task’s selected branch.' : p.completion_action === 'verify' ? 'Verification only. Stops after trusted tests and independent review; no merge is requested.' : 'Trusted tests and independent review precede this project’s configured completion action.';
  if (!state.selected) renderProjectFacts(p);
}
function renderProjectFacts(p) {
  const container = $('project-facts');
  if (!p) { container.replaceChildren(el('p', 'empty', 'Project settings define which agents can work and when deployment is allowed.')); return; }
  if (p.history_only || p.catalog) { container.replaceChildren(el('p', 'field-note', p.readiness?.message || 'History is ready. Connect a repository and verification checks before starting work.')); return; }
  const facts = [['Project', p.name || p.id], ['Agents', p.allowed_harnesses?.map(harnessName).join(' / ') || 'Project default'], ['Completion', p.publication?.mode === 'auto_merge' ? 'Auto-merge into task branch' : p.completion_action === 'verify' ? 'Verify only' : 'Project policy'], ['Deployment', p.auto_deploy ? 'Automatic after review' : 'Not configured']];
  if (typeof p.health_check_configured === 'boolean') facts.push(['Health check', p.health_check_configured ? 'Configured' : 'Not configured']);
  const list = el('dl');
  for (const [label, value] of facts) { const row = el('div', 'fact'); row.append(el('dt', '', label), el('dd', '', value)); list.append(row); }
  container.replaceChildren(list);
}
function renderRuns() {
  const runs = (state.snapshot?.runs || []).filter(run=>!run.deleted_at);
  const query = $('run-search').value.trim().toLowerCase();
  const filtered = runs.filter((run) => [run.idea, run.project, run.id, run.status].join(' ').toLowerCase().includes(query));
  $('run-count').textContent = runs.length;
  if (!changed('runs', [filtered, state.selected, state.view, state.brainstormId])) return;
  const scroll = $('runs').scrollTop;
  const focusedId = document.activeElement?.closest('.run-item')?.dataset.id;
  const content = [];
  for (const run of filtered) {
    const button = el('button', 'run-item ' + (Object.hasOwn(symbols, run.status) ? run.status : '') + ((state.selected === run.id && state.view === 'runs' || state.view==='brainstorm'&&run.brainstorm_id===state.brainstormId) ? ' selected' : ''));
    button.type = 'button'; button.dataset.id = run.id; button.title = run.idea || run.id;
    if ((state.selected === run.id && state.view === 'runs' || state.view==='brainstorm'&&run.brainstorm_id===state.brainstormId)) button.setAttribute('aria-current', 'page');
    const title = el('div', 'run-title');
    const symbol = el('span', 'run-marker', isHistory(run) ? '↗' : symbols[run.status] || '○'); symbol.setAttribute('aria-hidden', 'true');
    title.append(symbol, el('strong', '', short(run.idea || run.title || run.id)));
    const meta = el('small');
    const outcome = isBrainstorm(run) ? 'Brainstorming' : isHistory(run) ? 'Session history' : run.publication?.status === 'merged' ? 'Merged' : run.status === 'completed' ? ({verify:'Verified only',merge:'Merged',deploy:'Deployed'}[run.completion?.action] || 'Completed') : human(run.status);
    meta.append(el('span', '', findProject(run.project)?.name || run.project), el('span', '', outcome));
    button.append(title, meta);
    button.addEventListener('click', () => { if (isBrainstorm(run) && run.brainstorm_id) location.hash='#brainstorm/'+encodeURIComponent(run.brainstorm_id); else navigateRun(run.id); });
    content.push(button);
  }
  if (!content.length) content.push(el('p', 'empty', query ? 'No runs match this search.' : 'Your first run will appear here.'));
  $('runs').replaceChildren(...content); $('runs').scrollTop = scroll;
  if (focusedId) [...$('runs').children].find((item) => item.dataset.id === focusedId)?.focus({ preventScroll: true });
}
function renderWorkers() {
  const workers = state.snapshot?.workers || [];
  const project = state.detail?.project || $('project').value;
  const online = workers.filter((w) => w.online === true && w.enabled !== false && w.status !== 'disabled' && w.status !== 'revoked');
  $('worker-count').textContent = `${online.length} online`;
  if (!changed('workers', [workers, project])) return;
  const content = [];
  for (const worker of [...workers].sort((a, b) => Number(b.online === true) - Number(a.online === true))) {
    const active = worker.online === true;
    const enabled = worker.enabled !== false && !['disabled', 'revoked'].includes(worker.status);
    const busy = Number(worker.active_jobs || 0);
    const row = el('div', 'worker' + (!active || !enabled ? ' offline' : ''));
    const text = el('div', 'worker-text');
    const harnesses = Array.isArray(worker.harnesses) ? worker.harnesses : Object.keys(worker.harnesses || {});
    text.append(el('strong', '', worker.machine || worker.id), el('small', '', harnesses.length ? harnesses.map(harnessName).join(' + ') : 'Agents not reported'));
    if (project && Array.isArray(worker.projects) && !worker.projects.includes(project)) text.append(el('small', '', 'Not enrolled for this project'));
    const status = !enabled ? 'Paused' : !active ? 'Offline' : busy ? `${busy} active` : 'Ready';
    const iconText = /windows/i.test(worker.machine || worker.id) ? '⊞' : /ubuntu|linux/i.test(worker.machine || worker.id) ? '>_' : '⌘';
    const icon = el('span', 'worker-icon', iconText); icon.setAttribute('aria-hidden', 'true');
    const statusText = el('span', 'worker-state ' + (active && enabled ? busy ? 'busy' : 'active' : ''), status);
    statusText.title = worker.last_seen ? 'Last heartbeat ' + when(worker.last_seen, true) : 'No recent heartbeat reported';
    row.append(icon, text, statusText); content.push(row);
  }
  if (!content.length) {
    const empty = el('div', 'empty-state');
    empty.append(el('strong', '', 'No workers registered.'), el('p', '', 'Enroll a machine to accept queued work.'));
    content.push(empty);
  }
  $('workers').replaceChildren(...content);
  $('worker-note').textContent = workers.length ? 'Availability comes from recent worker heartbeats.' : 'Open Machines & usage to enroll your first worker.';
}
function messageText(item) { return typeof item === 'string' ? item : item?.text || item?.content || item?.summary || item?.message || ''; }
function markdownInline(parts) {
  return parts.map((part) => {
    if (part.type === 'text') return document.createTextNode(part.text);
    if (part.type === 'code') return el('code', '', part.text);
    const node = el(part.type === 'strong' ? 'strong' : part.type === 'em' ? 'em' : 'a');
    if (part.type === 'link') { const href = KordletMarkdown.safeHref(part.href); if (!href) return document.createTextNode(part.children.map((child) => child.text || '').join('')); node.href = href; node.target = '_blank'; node.rel = 'noopener noreferrer'; }
    node.append(...markdownInline(part.children)); return node;
  });
}
function markdownBlocks(blocks) {
  return blocks.map((block) => {
    if (block.type === 'paragraph' || block.type === 'heading') { const node = el(block.type === 'heading' ? 'h' + Math.min(6, block.level + 2) : 'p'); node.append(...markdownInline(block.children)); return node; }
    if (block.type === 'rule') return el('hr');
    if (block.type === 'quote') { const node = el('blockquote'); node.append(...markdownBlocks(block.blocks)); return node; }
    if (block.type === 'list') { const node = el(block.ordered ? 'ol' : 'ul'); if (block.ordered) node.start = block.start; for (const item of block.items) { const li = el('li'); li.append(...markdownBlocks(item)); node.append(li); } return node; }
    if (block.type === 'table') { const wrap = el('div', 'markdown-table'); wrap.tabIndex = 0; wrap.setAttribute('role', 'region'); wrap.setAttribute('aria-label', 'Response table'); const table = el('table'), head = el('thead'), row = el('tr'), body = el('tbody'); for (const cell of block.headers) { const th = el('th'); th.scope = 'col'; th.append(...markdownInline(cell)); row.append(th); } head.append(row); for (const cells of block.rows) { const tr = el('tr'); for (const cell of cells) { const td = el('td'); td.append(...markdownInline(cell)); tr.append(td); } body.append(tr); } table.append(head, body); wrap.append(table); return wrap; }
    const node = el('div', 'markdown-code'), bar = el('div', 'markdown-code-bar'), pre = el('pre'), code = el('code', '', block.text), copy = el('button', 'text-button', 'Copy'); copy.type = 'button'; copy.setAttribute('aria-label', 'Copy code');
    copy.addEventListener('click', async () => { try { await navigator.clipboard.writeText(block.text); copy.textContent = 'Copied'; } catch { copy.textContent = 'Select code to copy'; } });
    bar.append(el('span', '', block.language || 'Code'), copy); pre.append(code); pre.tabIndex = 0; node.append(bar, pre); return node;
  });
}
function formattedResponse(value, className = '') {
  const content = KordletMarkdown.summaryText(value), node = el('div', 'markdown ' + className);
  node.append(...markdownBlocks(KordletMarkdown.parseMarkdown(content.text)));
  if (content.raw) { const raw = el('details', 'evidence'); raw.append(el('summary', '', 'Structured response details'), el('pre', '', content.raw)); node.append(raw); }
  return node;
}
function message(role, body, at, evidence, key) {
  const item = el('article', 'message ' + role);
  const meta = el('div', 'message-meta');
  const avatar = el('span', 'message-avatar', role === 'user' ? 'Y' : role === 'system' ? '!' : 'K'); avatar.setAttribute('aria-hidden', 'true');
  meta.append(avatar, el('strong', '', role === 'user' ? 'You' : role === 'system' ? 'Run status' : 'Kordlet'));
  const time = el('time', '', when(at)); if (at && !Number.isNaN(date(at).getTime())) time.dateTime = date(at).toISOString();
  meta.append(time); item.append(meta, role === 'user' ? el('p', 'message-body', body) : formattedResponse(body, 'message-body'));
  if (evidence) item.append(details(evidence, 'Recorded evidence', key));
  return item;
}
function actionReceipt(action) {
  const box = el('div', 'followup-receipt');
  if (!action || !['task','merge'].includes(action.kind)) return box;
  const labels = {accepted:'Request accepted',queued:'Request queued',running:'Request in progress',blocked:'Request blocked',failed:'Request failed',completed:'Request completed'};
  const label = Object.hasOwn(labels, action.status) ? labels[action.status] : 'Request recorded';
  box.classList.toggle('blocked', ['blocked','failed'].includes(action.status));
  box.append(el('strong', '', (action.kind === 'merge' ? 'Merge' : 'Follow-up task') + ' · ' + label));
  if (action.reason) box.append(el('p', '', action.reason));
  const facts = [];
  if (/^[a-f0-9]{40}$/.test(action.source_head || '')) facts.push('Source ' + action.source_head.slice(0, 8));
  if (action.target_branch) facts.push('Target: ' + action.target_branch);
  if (facts.length) box.append(el('p', 'followup-facts', facts.join(' · ')));
  const id = action.card_id || action.run_id;
  if (typeof id === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/.test(id)) {
    const link = el('a', 'button quiet', 'Open ' + (action.kind === 'merge' ? 'merge task' : 'follow-up task'));
    link.href = '#' + (action.card_id ? 'card/' : 'run/') + encodeURIComponent(id); box.append(link);
  }
  return box;
}
function renderFollowupComposer(run) {
  const history = isHistory(run), kind = followupKind(run), task = run.followup_actions?.task;
  $('followup-mode-chat').textContent = history ? 'Ask' : 'Chat';
  $('followup-mode-chat').setAttribute('aria-pressed', String(kind !== 'task'));
  $('followup-mode-task').setAttribute('aria-pressed', String(kind === 'task'));
  $('followup-mode-task').hidden = !task;
  $('followup-mode-task').title = task?.available ? 'Start linked work using this run’s approved source and project settings' : task?.reason || 'Follow-up work is unavailable';
  const head = task?.source_head;
  $('followup-source').hidden = kind !== 'task' || !/^[a-f0-9]{40}$/.test(head || '');
  $('followup-source').textContent = head ? 'From ' + head.slice(0, 8) : '';
  $('message').placeholder = kind === 'task' ? 'Describe the next change…' : history ? 'Ask about this session…' : 'Ask a question or request a merge…';
  $('message').setAttribute('aria-label', kind === 'task' ? 'Describe a follow-up task' : history ? 'Ask about this session' : 'Chat about this work');
  $('submit-message').setAttribute('aria-label', kind === 'task' ? 'Start follow-up' : 'Send message');
  $('submit-message').title = kind === 'task' ? 'Start follow-up' : 'Send message';
  $('message-form').classList.toggle('task-mode', kind === 'task');
  if ($('submit-message').dataset.kind !== kind) {
    $('submit-message').replaceChildren(kind === 'task' ? document.createTextNode('Start follow-up') : icon('send'));
    $('submit-message').dataset.kind = kind;
  }
  $('conversation-note').textContent = kind === 'task' ? 'Starts a linked task with this project’s settings and recorded source. Tests and review run again.' : history ? 'Questions use privately retrieved context. They do not resume the original session or change code.' : 'Questions use recorded evidence. “Merge results” requests a merge under the project’s publication rules.';
  $('followup-availability').hidden = !task || !!task.available || !task.reason;
  $('followup-availability').textContent = task?.reason ? 'New task: ' + task.reason : '';
}
function renderCompletion(run) {
  const receipt = run.completion, box = $('completion-receipt');
  box.hidden = isHistory(run) || run.status !== 'completed' || !['verify','merge','deploy'].includes(receipt?.action);
  if (box.hidden) return;
  const target = state.card?.run_id === run.id ? state.card.target_branch : run.target_branch || run.followup_actions?.merge?.target_branch;
  const mergeTarget = run.followup_actions?.merge?.target_branch || target;
  if (!changed('completion-receipt', [run.id, receipt, run.publication, target, run.followup_actions?.merge])) return;
  const title = el('strong', 'completion-title', completionText(run)), facts = el('div', 'completion-facts');
  if (/^[a-f0-9]{40}$/.test(receipt.head || '')) facts.append(el('span', '', 'Verified source ' + receipt.head.slice(0, 8)));
  if (run.publication?.status === 'merged' && run.publication.integrated_head !== receipt.head && /^[a-f0-9]{40}$/.test(run.publication.integrated_head || '')) facts.append(el('span', '', 'Integrated source ' + run.publication.integrated_head.slice(0, 8)));
  if (target) facts.append(el('span', '', 'Target branch: ' + target));
  if (run.followup_actions?.merge?.available === true && mergeTarget && mergeTarget !== target) facts.append(el('span', '', 'Merge destination: ' + mergeTarget));
  box.replaceChildren(title, facts);
  if (run.publication?.status === 'merged' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/.test(run.publication.run_id || '')) {
    const link = el('a', 'button quiet', 'View merge result'); link.href = '#run/' + encodeURIComponent(run.publication.run_id); box.append(link);
  }
  if (!hasPublishedTarget(run, mergeTarget) && run.followup_actions?.merge?.available === true) {
    const merge = el('button', 'button quiet', 'Merge verified result'); merge.type = 'button'; merge.dataset.mergeFollowup = 'true';
    merge.addEventListener('click', () => sendMessage('merge results', false, 'merge')); box.append(merge);
  }
}
function renderMessages(run) {
  const messages = [...(run.messages || [])];
  const answerJobs = (run.jobs || []).filter((job) => job.stage === 'answer');
  if (!changed('messages', [run.id, messages, run.retry, run.recovery, answerJobs.map((j) => [j.id, j.status, j.result, j.dispatch, j.retry])])) return;
  const items = [];
  if (isHistory(run) && !messages.length && !answerJobs.length) items.push(el('p', 'history-empty', 'Ask a question about this session. Its original conversation is retrieved privately when needed; transcript history is not displayed here.'));
  const original=messages.findIndex(item=>item.role==='user'&&messageText(item).trim()===String(run.idea).trim());
  for (const [index,item] of messages.entries()) {
    if(index===original&&!isHistory(run))continue;
    const body = messageText(item);
    if (body || item.action) {
      const rendered = message(item.role === 'user' || item.sender === 'user' ? 'user' : 'assistant', body, item.created_at || item.at, item.evidence, 'message-' + item.id);
      if (item.action) rendered.append(actionReceipt(item.action));
      if (item.source === 'controller_evidence') rendered.querySelector('.message-meta strong').textContent = 'Recorded evidence';
      if (item.role !== 'user' && item.job_id) { const job = answerJobs.find((candidate) => candidate.id === item.job_id); const info = job?.retry || (run.retry?.job_id === item.job_id ? run.retry : null); if (info) rendered.append(retryControl(run.id, info, job, run.recovery)); }
      items.push(rendered);
    }
  }
  for (const job of answerJobs) {
    if (job.status === 'succeeded' && job.result?.summary && !messages.some((item) => messageText(item) === job.result.summary)) items.push(message('assistant', job.result.summary, job.completed_at || run.updated_at, job.result.data, 'answer-' + job.id));
    if (['queued', 'running'].includes(job.status) || waitingAnswer(job)) items.push(el('div', 'pending-message', job.dispatch?.message || (job.status === 'running' ? 'An agent is reading the run’s evidence…' : 'Follow-up queued for an agent.')));
    if (!waitingAnswer(job) && ['failed', 'blocked', 'cancelled', 'lost'].includes(job.status) && !messages.some((item) => item.job_id === job.id && item.role !== 'user')) { const item = message('system', 'Follow-up ' + human(job.status) + '. ' + (job.result?.summary || job.result?.error || 'No answer was recorded.'), job.completed_at); item.append(retryControl(run.id, job.retry || (run.retry?.job_id === job.id ? run.retry : null), job, run.recovery)); items.push(item); }
  }
  replacePreserving($('messages'), items);
  $('messages').dataset.run = run.id;
}
function latestStageJobs(run, stage) {
  const jobs = (run.jobs || []).filter((job) => job.stage === stage);
  const cycle = Math.max(0, Number(run.cycle || 0));
  // A new repair cycle invalidates earlier test/review/deploy outcomes.
  return stage === 'plan' ? jobs : jobs.filter((job) => Number(job.cycle || 0) === cycle);
}
function stageState(run, stage) {
  const project = findProject(run.project);
  if (stage === 'health') {
    const deploy = latestStageJobs(run, 'deploy');
    const health = deploy.map((j) => j.result?.data?.health).filter(Boolean).at(-1);
    if (health) return [health.ok === true ? 'succeeded' : 'failed', health.ok === true ? 'Verified' : 'Check failed'];
    if (!project?.auto_deploy) return ['skipped', 'Not configured'];
    return ['waiting', 'No result yet'];
  }
  if (stage === 'deploy' && !project?.auto_deploy && !latestStageJobs(run, stage).length) return ['skipped', 'Not configured'];
  const jobs = latestStageJobs(run, stage);
  if (!jobs.length) return ['waiting', terminal.has(run.status) ? 'Not reached' : 'Upcoming'];
  if (jobs.some((j) => j.status === 'running')) return ['running', 'In progress'];
  if (jobs.every((j) => j.status === 'succeeded')) return ['succeeded', jobs.length > 1 ? `${jobs.length} tasks done` : 'Complete'];
  for (const status of ['blocked', 'failed', 'cancelled', 'queued']) if (jobs.some((j) => j.status === status)) return [status, status === 'queued' ? 'Waiting' : human(status)];
  return ['waiting', 'No result yet'];
}
function renderPipeline(run) {
  if (isHistory(run)) { $('pipeline').replaceChildren(); $('sheet-pipeline').replaceChildren(); return; }
  if (!changed('pipeline', [run.id, run.card_id, run.completion_action, run.completion, run.publication, run.status, run.cycle, run.jobs?.map((j) => [j.stage, j.status, j.cycle, j.result?.data?.health]), findProject(run.project)])) return;
  const runStages = run.card_id ? [['plan','Plan'],['implement','Implement'],['test','Test'],['review','Review'], ...(run.completion_action === 'verify' ? [] : [['merge','Merge']]), ...(run.completion_action === 'deploy' ? [['deploy','Deploy'],['health','Health']] : [])] : stages;
  const content = [];
  for (const [stage, name] of runStages) {
    const [status, caption] = stageState(run, stage);
    const item = el('li', 'pipeline-step ' + status);
    const title = el('strong');
    const symbol = el('span'); symbol.append(statusIcon(status)); symbol.setAttribute('aria-hidden', 'true');
    title.append(symbol, document.createTextNode(name));
    const control = el('button','stage-button'); control.type='button'; control.dataset.stage=stage; control.disabled=!latestStageJobs(run,stage === 'health' ? 'deploy' : stage).length; control.append(title,el('small','',caption)); item.append(control);
    item.setAttribute('aria-label', name + ': ' + caption); content.push(item);
  }
  $('pipeline').style.setProperty('--stage-count', runStages.length); $('sheet-pipeline').style.setProperty('--stage-count', runStages.length);
  $('pipeline').replaceChildren(...content);
  $('sheet-pipeline').replaceChildren(...content.map((node) => node.cloneNode(true)));
  const active = runStages.find(([stage]) => stageState(run, stage)[0] === 'running') || runStages.find(([stage]) => stageState(run, stage)[0] === 'queued');
  const caption = run.status === 'completed' ? completionText(run) : terminal.has(run.status) ? human(run.status) : active ? active[1] + ' · ' + stageState(run, active[0])[1] : human(run.status);
  $('mobile-progress-label').textContent = caption;
  $('mobile-progress-track').replaceChildren(...runStages.map(([stage]) => el('i', stageState(run, stage)[0])));
}
function renderJobs(run) {
  const jobs = run.jobs || [];
  $('job-count').textContent = jobs.length;
  const active = jobs.filter((j) => j.status === 'running').length;
  const waiting = jobs.filter((j) => j.status === 'queued').length;
  const complete = jobs.filter((j) => j.status === 'succeeded').length;
  $('work-caption').textContent = `${complete} complete` + (active ? ` · ${active} active` : '') + (waiting ? ` · ${waiting} waiting` : '') + (run.cycle ? ` · repair cycle ${run.cycle}` : '');
  if (!changed('jobs', jobs)) return;
  const items = [];
  for (const job of jobs) {
    const item = el('details', 'job ' + (Object.hasOwn(symbols, job.status) ? job.status : ''));
    item.dataset.key = 'job-' + job.id;
    const heading = el('summary');
    const text = el('div', 'job-text');
    text.append(el('strong', '', job.title || human(job.stage)), el('small', '', [job.harness ? harnessName(job.harness) : ['test', 'deploy'].includes(job.stage) ? 'Trusted commands' : '', human(job.status)].filter(Boolean).join(' · ')));
    const symbol = el('span', 'job-symbol'); symbol.append(statusIcon(job.status)); symbol.setAttribute('aria-hidden', 'true');
    heading.append(symbol, text);
    const body = el('div', 'job-details');
    body.append(el('span', 'job-status', [job.worker_id || 'No worker assigned', job.attempt ? `attempt ${job.attempt}` : '', job.cycle ? `repair ${job.cycle}` : ''].filter(Boolean).join(' · ')));
    body.append(formattedResponse(job.result?.summary || job.result?.error || job.error || (job.status === 'running' ? 'Work is in progress. A result has not been recorded yet.' : 'No result recorded yet.')));
    const sessionInfo = job.result?.data?.session;
    if (sessionInfo) {
      const session = el('div', 'session-resume');
      session.append(el('small', '', harnessName(sessionInfo.harness) + ' · ' + sessionInfo.machine + ' · ' + sessionInfo.id));
      if (sessionInfo.resumable && sessionInfo.copy_command) {
        const copy = el('button', 'text-button', 'Copy resume command'); copy.type = 'button';
        copy.addEventListener('click', async () => { try { await navigator.clipboard.writeText(sessionInfo.copy_command); notice('Resume command copied. Run it on ' + sessionInfo.machine + '.', 'success'); } catch { notice('Clipboard unavailable. The command is in technical evidence.', 'error'); } }); session.append(copy);
      }
      session.append(el('small', '', sessionInfo.desktop_hint || '')); body.append(session);
    } else if (job.evidence_only) body.append(el('small', 'field-note', 'This evidence-only answer uses a temporary session; its answer is retained here.'));
    if (job.depends_on?.length) body.append(el('div', 'job-dependencies', 'Depends on: ' + job.depends_on.map((id) => jobs.find((j) => j.id === id)?.title || id).join(', ')));
    body.append(details({ id: job.id, stage: job.stage, status: job.status, harness: job.harness, worker: job.worker_id || null, attempt: job.attempt, cycle: job.cycle, depends_on: job.depends_on, result: job.result || null }, 'Technical evidence', 'result-' + job.id));
    item.append(heading, body); items.push(item);
  }
  if (!items.length) items.push(el('p', 'empty', isHistory(run) ? 'No answers have been requested yet.' : 'No tasks have been recorded yet.'));
  replacePreserving($('jobs'), items);
}
function eventTitle(kind) {
  return ({ 'run.created': 'Run created', 'run.completed': 'Run completed', 'run.cancelled': 'Run stopped', 'run.failed': 'Run failed', 'run.blocked': 'Run needs attention', 'job.queued': 'Task queued', 'job.claimed': 'Worker picked up a task', 'job.started': 'Worker started', 'session.started': 'Agent session started', 'command.started': 'Command started', 'command.completed': 'Command completed', 'job.succeeded': 'Task completed', 'job.failed': 'Task failed', 'route.selected': 'Worker selected', 'worker.progress': 'Worker progress' })[kind] || human(kind);
}
function renderTimeline(run) {
  const events = run.events || [];
  $('event-count').textContent = events.length;
  if (!changed('events', [run.id, events])) return;
  const content = [];
  for (const event of events.slice(-100).reverse()) {
    const item = el('li'); const data = event.data;
    const description = typeof data === 'string' ? data : data?.summary || data?.reason || data?.message || data?.title || data?.stage || '';
    item.append(el('span', 'event-title', eventTitle(event.kind || event.type)));
    if (description) item.append(el('span', 'event-description', short(description, 250)));
    item.append(el('time', '', when(event.created_at || event.at, true)));
    if (data && typeof data === 'object') item.append(details(data, 'Event details', 'event-' + event.id));
    content.push(item);
  }
  if (!content.length) content.push(el('li', 'empty', 'No events recorded yet.'));
  if (events.length > 100) content.push(el('li', 'empty', 'Showing the latest 100 events available in this response.'));
  replacePreserving($('timeline'), content);
}
function clearArtifactURLs() {
  for (const url of state.artifactURLs.values()) URL.revokeObjectURL(url);
  state.artifactURLs.clear(); state.artifactRun = null;
}
function renderArtifacts(run) {
  const artifacts = (run.artifacts || []).filter((item) => item.kind === 'image' && String(item.mime).startsWith('image/'));
  $('artifact-panel').hidden = !artifacts.length; $('artifact-count').textContent = artifacts.length;
  if (!changed('artifacts', [run.id, artifacts])) return;
  if (state.artifactRun !== run.id) { clearArtifactURLs(); state.artifactRun = run.id; }
  const epoch = state.epoch;
  $('artifacts').replaceChildren(...artifacts.map((artifact) => {
    const item = el('figure', 'artifact-capture');
    const link = el('a'); link.target = '_blank'; link.rel = 'noopener'; link.setAttribute('aria-label', 'Open capture: ' + artifact.name);
    const img = el('img'); img.alt = artifact.name; img.loading = 'lazy'; img.decoding = 'async'; link.append(img);
    const caption = el('figcaption'); caption.append(el('strong', '', artifact.name), el('span', '', [artifact.machine || artifact.worker_id, artifact.size ? Math.ceil(artifact.size / 1024) + ' KB' : ''].filter(Boolean).join(' · ')));
    item.append(link, caption);
    const path = '/api/v1/artifacts/' + encodeURIComponent(artifact.id) + '/file';
    if (!state.token) { img.src = path; link.href = path; }
    else {
      const prior = state.artifactURLs.get(artifact.id);
      if (prior) { img.src = prior; link.href = prior; }
      else fetch(path, { credentials:'same-origin', headers:{Authorization:'Bearer ' + state.token}, cache:'no-store' }).then(async (response) => {
        if (!response.ok) throw new Error('Capture unavailable');
        const blob = await response.blob();
        if (epoch !== state.epoch || state.artifactRun !== run.id) return;
        const url = URL.createObjectURL(blob); state.artifactURLs.set(artifact.id,url); img.src = url; link.href = url;
      }).catch(() => { if (epoch === state.epoch && item.isConnected) item.append(el('p','panel-footnote','Capture could not be loaded. Refresh to retry.')); });
    }
    img.addEventListener('error', () => { img.hidden = true; if (!item.querySelector('.capture-error')) item.append(el('p','capture-error','Capture unavailable. Refresh to retry.')); });
    return item;
  }));
}
function renderHistoryContext(origin = {}, card = null) {
  const box = $('history-context'); box.hidden = false;
  if (!changed('history-context', [origin, card?.id, card?.followup, state.online])) return;
  const content = [el('span', 'history-status', 'Imported history · unverified'), el('h2', '', 'Session history')];
  content.push(el('p', 'history-provider', [harnessName(origin.provider || origin.tool), origin.machine || 'Machine not reported'].join(' · ')));
  const list = el('dl', 'history-facts');
  for (const [label, value] of [['Original session', origin.thread_id], ['Original project directory', origin.project_path], ['Original activity', when(origin.source_updated_at, true) || 'Not reported']]) {
    if (value) { const row = el('div'); row.append(el('dt', '', label), el('dd', '', value)); list.append(row); }
  }
  const note = el('p', 'history-note', 'Kordlet has not verified changes, tests, merge or deployment. Questions use privately retrieved context; they do not resume the original session or change code.');
  if (card) content.push(list, note);
  else {
    content.push(el('p', 'field-note', 'Original activity: ' + (when(origin.source_updated_at, true) || 'Not reported')));
    const more = el('details', 'history-details'); more.dataset.key = 'history-origin'; more.open = !!box.querySelector('.history-details[open]');
    more.append(el('summary', '', 'Original session details'), list, note); content.push(more);
  }
  if (card) {
    const ask = el('button', 'button primary', 'Ask about this session'); ask.type = 'button'; ask.disabled = !!card.deleted_at || !state.online || !card.followup?.available || !card.followup.run_id;
    ask.addEventListener('click', () => { if (card.followup?.available && card.followup.run_id) navigateRun(card.followup.run_id); }); content.push(ask);
    if (!card.followup?.available) content.push(el('p', 'field-note', card.followup?.reason || 'Context-only follow-ups are not available for this session yet.'));
  }
  box.replaceChildren(...content);
}
function brainstormLabel(status) {
  return ({thinking:'Reply pending',needs_answers:'Questions for you',needs_plan:'Plan needs detail',ready:'Plan ready',blocked:'Needs attention',committed:'Added to To do'})[status] || 'Draft';
}
function brainstormUI() {
  const key = state.brainstormId || 'new:' + state.boardProject;
  if (!state.brainstorms.has(key)) state.brainstorms.set(key, {data:null,plan:{summary:'',tasks:[]},answers:{},text:'',idea:'',brain:findProject(state.boardProject)?.planner_harness || 'codex',dirty:false,planChanged:false,autopilot:false,ciAutofix:ciDefault(findProject(state.boardProject)),ciChanged:false,answerDirty:false,editRevision:null,editorVersion:0,busy:false,error:'',syncError:'',replyError:'',pendingMessage:null,operation:null,requests:new Map(),requestKeys:new Map()});
  return state.brainstorms.get(key);
}
function acceptBrainstorm(ui, data) {
  if (!data?.id || ui.data && Number(data.revision) < Number(ui.data.revision)) return;
  ui.data = data;
  if (!ui.dirty) { ui.ciAutofix=data.ci_autofix ?? ciDefault(findProject(data.project));ui.autopilot = !!data.autopilot; const next = data.plan || {summary:'',tasks:[]}; if (JSON.stringify(next) !== JSON.stringify(ui.plan)) { ui.plan = structuredClone(next); ui.editorVersion += 1; } ui.editRevision = data.revision; }
  if (!ui.answerDirty) ui.answers = structuredClone(data.answers || {});
}
function brainstormRequest(ui, operation, body, signature = JSON.stringify(body)) {
  const key = operation + ':' + signature;
  ui.requestKeys.set(operation,key);
  if (ui.requests.has(key)) return ui.requests.get(key);
  const request = {...body,idempotency_key:uuid()}; ui.requests.set(key,request); return request;
}
function forgetBrainstormRequest(ui, operation) {
  ui.requests.delete(ui.requestKeys.get(operation)); ui.requestKeys.delete(operation);
}

function brainstormWorkState(draft) {
  if (!draft) return null;
  const job = draft.active_job, dispatch = draft.dispatch, brain = harnessName(draft.brain_harness);
  if (draft.active_job_id || draft.status === 'thinking') {
    const retry = dispatch?.status === 'retrying' || !!job?.brainstorm_retry_reason || Number(job?.attempt) > 1;
    if (job?.status === 'running' || dispatch?.status === 'running') return {kind:'working',title:job?.provider_started_at?brain+' is working…':'Preparing '+brain+'’s reply…',detail:job?.machine ? 'The assigned worker is processing this round on ' + job.machine + '.' : 'The assigned worker is processing this planning round.',active:true};
    if (retry) return {kind:'retrying',title:'Retrying this round',detail:dispatch?.message || 'The previous attempt did not finish. Waiting to retry with ' + brain + '.',active:true,attempt:job?.attempt,limit:job?.max_attempts};
    return {kind:'queued',title:'Reply queued',detail:dispatch?.message || 'Waiting for an available ' + brain + ' worker.',active:true};
  }
  if (draft.status === 'blocked') return {kind:'failed',title:'Reply needs attention',detail:draft.failure?.summary || dispatch?.message || 'This round did not finish. Your conversation and plan are kept.',action:draft.retry?.available?'retry-round':null,reason:draft.retry?.available?null:draft.retry?.reason};
  return null;
}
function brainstormActivity(ui) {
  const work = brainstormWorkState(ui.data);
  if (ui.pendingMessage?.phase === 'sending') return {kind:'sending',title:'Sending your reply…',detail:'Waiting for Kordlet to confirm receipt.',active:true};
  if (ui.retryingRound) return {kind:'sending',title:'Requesting a retry…',detail:'Waiting for Kordlet to confirm the same round.',active:true};
  if (ui.pendingMessage?.phase === 'uncertain') return {kind:'uncertain',title:'Delivery not confirmed',detail:'Your reply is kept. Retry sending to confirm it without creating a duplicate.' + (work ? ' Latest saved state: ' + work.title.replace(/…$/,'.') : ''),error:ui.pendingMessage.error,action:'resend'};
  if (ui.roundRetry?.phase==='uncertain') return {kind:'uncertain',title:'Retry not confirmed',detail:'Retry this request to confirm the same saved round. It will not add another message.',error:ui.roundRetry.error,action:'retry-round-request'};
  if (!state.online || ui.syncError) return {kind:'offline',title:'Connection interrupted',detail:work ? 'Latest saved state: ' + work.title.replace(/…$/,'.') + ' Progress will update when the connection returns.' : 'Your draft is kept. Reconnect to see the latest reply.',error:ui.syncError,action:'refresh'};
  if (ui.replyError) return {kind:'failed',title:'Reply was not accepted',detail:'Your reply and answers are kept. Review the details before trying again.',error:ui.replyError};
  return work;
}
function brainstormErrorDetails(text, key) {
  const more=el('details','brainstorm-error-details');more.dataset.key=key;more.append(el('summary','','Technical details'),el('pre','',String(text).slice(0,3000)));return more;
}
function renderBrainstormActivity(ui) {
  const activity=brainstormActivity(ui), box=$('brainstorm-activity');
  box.hidden=!activity;
  if (!changed('brainstorm-activity',[state.brainstormId,activity,ui.data?.retry,state.online,ui.busy])) return;
  box.replaceChildren();if(!activity)return;
  box.dataset.state=activity.kind;
  const status=el('div','brainstorm-activity-status');status.setAttribute('role','status');status.setAttribute('aria-live','polite');status.setAttribute('aria-atomic','true');
  const heading=el('div','brainstorm-activity-heading');
  if(activity.active){const pulse=el('span','brainstorm-pulse');pulse.setAttribute('aria-hidden','true');heading.append(pulse);}
  heading.append(el('strong','',activity.title));status.append(heading,el('p','',activity.detail));
  if(Number.isInteger(activity.attempt)&&activity.attempt>0&&Number.isInteger(activity.limit))status.append(el('p','brainstorm-attempt','Attempt '+activity.attempt+' of '+activity.limit));
  box.append(status);
  if(activity.error)box.append(brainstormErrorDetails(activity.error,'activity-error'));
  if(activity.action==='resend'){const retry=el('button','button quiet','Retry sending');retry.type='button';retry.disabled=ui.busy||!state.online;retry.addEventListener('click',()=>void sendBrainstormReply(true));box.append(retry);}
  if(activity.reason)box.append(el('p','field-note',activity.reason));
  if(activity.action==='retry-round'||activity.action==='retry-round-request'){const retry=el('button','button quiet',activity.action==='retry-round-request'?'Retry request':'Retry reply');retry.type='button';retry.disabled=ui.busy||!state.online;retry.addEventListener('click',()=>void retryBrainstormRound(activity.action==='retry-round-request'));box.append(retry);}
  if(activity.action==='refresh'){const retry=el('button','text-button','Check connection');retry.type='button';retry.disabled=ui.busy;retry.addEventListener('click',()=>void refresh());box.append(retry);}
}
function brainstormFailureMessage(item, draft) {
  const summary=item.summary || (draft.failure?.job_id===item.job_id?draft.failure?.summary:null) || 'The lead agent couldn’t complete this reply. Your conversation and plan are kept.';
  const row=message('system',summary,item.created_at);
  row.classList.add('brainstorm-system-notice');row.querySelector('.message-meta strong').textContent='Kordlet';
  const detail=item.details || item.error || messageText(item);if(detail)row.append(brainstormErrorDetails(detail,'failure-'+(item.id || item.job_id || item.created_at)));
  return row;
}
async function retryBrainstormRound(uncertain = false) {
  const id=state.brainstormId,ui=brainstormUI(),draft=ui.data,epoch=state.epoch;
  if(!id||!draft||ui.busy||!state.online||(!uncertain&&!draft.retry?.available))return;
  const body=uncertain?ui.roundRetry?.body:brainstormRequest(ui,'retry',{revision:draft.revision},'retry:'+draft.retry.job_id);
  if(!body)return;
  ui.roundRetry={body,phase:'sending',error:''};ui.retryingRound=true;ui.busy=true;ui.replyError='';renderBrainstorm();
  try{
    const result=await api('/brainstorms/'+encodeURIComponent(id)+'/retry',{method:'POST',body});if(epoch!==state.epoch)return;
    forgetBrainstormRequest(ui,'retry');ui.roundRetry=null;acceptBrainstorm(ui,result.draft || result);
  }catch(error){if(epoch===state.epoch){
    if(!error.status||error.status>=500){ui.roundRetry.phase='uncertain';ui.roundRetry.error=error.message;}
    else{ui.roundRetry=null;ui.replyError=error.message;forgetBrainstormRequest(ui,'retry');if(error.status===409)await refreshBrainstorm();}
  }}finally{ui.busy=false;ui.retryingRound=false;if(epoch===state.epoch&&state.view==='brainstorm'&&state.brainstormId===id)renderBrainstorm();}
}
async function sendBrainstormReply(retry = false) {
  const id=state.brainstormId,ui=brainstormUI(),draft=ui.data,epoch=state.epoch;
  if(!id||!draft||ui.busy||!state.online)return;
  const text=ui.text.trim(),answers=ui.data.status==='committed'?{}:structuredClone(ui.answers);
  if(!retry&&(draft.active_job_id||draft.status==='thinking'||draft.status==='committed'&&draft.committed_followup?.available!==true||ui.dirty&&draft.status!=='committed'))return;
  if(!retry&&!text&&!ui.answerDirty){ui.replyError='Write a reply or answer the questions above.';syncBrainstormControls();return;}
  const body=retry?ui.pendingMessage?.body:brainstormRequest(ui,'message',{text,answers,revision:draft.revision},JSON.stringify([text,answers]));
  if(!body)return;
  ui.pendingMessage={body,phase:'sending',error:''};ui.busy=true;ui.operation='message';ui.error='';ui.replyError='';feedController?.followLatest();renderBrainstorm();
  try{
    const result=await api('/brainstorms/'+encodeURIComponent(id)+'/messages',{method:'POST',body});if(epoch!==state.epoch)return;
    forgetBrainstormRequest(ui,'message');ui.pendingMessage=null;ui.answerDirty=false;if(ui.text.trim()===body.text)ui.text='';acceptBrainstorm(ui,result.draft || result);
  }catch(error){if(epoch===state.epoch){
    if(!error.status||error.status>=500){ui.pendingMessage.phase='uncertain';ui.pendingMessage.error=error.message;}
    else{ui.pendingMessage=null;ui.replyError=error.message;forgetBrainstormRequest(ui,'message');if(error.status===409)await refreshBrainstorm();}
  }}finally{ui.busy=false;ui.operation=null;if(epoch===state.epoch&&state.view==='brainstorm'&&state.brainstormId===id)renderBrainstorm();}
}

async function openBrainstorm(id = 'new') {
  if(feedKey!=='brainstorm:'+id)destroyFeed();
  saveDraft(); state.selected = null; state.detail = null; state.card = null; state.cardId = null; state.brainstormId = id === 'new' ? null : id;
  state.boardLane='brainstorm'; $('board-lane').value='brainstorm';
  state.brainstormLoading = !!state.brainstormId && !brainstormUI().data;
  setView('brainstorm'); state.fingerprints.delete('brainstorm-editor'); state.fingerprints.delete('brainstorm-questions'); state.fingerprints.delete('brainstorm-messages');
  $('page-title').textContent = state.brainstormId ? 'Loading brainstorm…' : 'New idea'; $('page-title').removeAttribute('title'); $('page-context').textContent = 'Brainstorming';
  document.title = 'Kordlet · Brainstorming'; renderBrainstorm(); if (state.brainstormId) await refreshBrainstorm();
}
async function refreshBrainstorm() {
  const id = state.brainstormId, epoch = state.epoch; if (!id || (!state.token && !state.authenticated)) return;
  const ui = brainstormUI();
  try { const result = await api('/brainstorms/' + encodeURIComponent(id)); if (state.epoch !== epoch || state.brainstormId !== id || state.view !== 'brainstorm') return; acceptBrainstorm(ui,result.draft || result); ui.syncError=''; state.brainstormLoading = false; renderBrainstorm(); }
  catch (error) { if (state.epoch === epoch && state.brainstormId === id && state.view === 'brainstorm') { state.brainstormLoading = false; if(ui.data)ui.syncError=error.message;else ui.error=error.message; renderBrainstorm(); } }
}
function renderBrainstorm() {
  if (state.view !== 'brainstorm') return;
  const ui = brainstormUI(), draft = ui.data;
  if(draft)ensureFeed('brainstorm',draft.id).beforeUpdate();
  syncConversationLayout();
  if (draft) syncProjectContext(draft.project);
  $('workspace-label').textContent = findProject(draft?.project || state.boardProject)?.name || 'Workspace';
  $('page-title').textContent = draft?.title || (state.brainstormId ? 'Brainstorm' : 'New idea');
  $('brainstorm-create').hidden = !!state.brainstormId;
  $('brainstorm-content').hidden = !draft;
  $('brainstorm-agent').textContent = draft ? harnessName(draft.brain_harness) + ' · lead agent' : 'Discussion only';
  const group=draft?.status==='committed'?brainstormGroupState(draft):null;
  $('brainstorm-status').textContent = state.brainstormLoading ? 'Loading…' : ui.pendingMessage?.phase==='sending'?'Sending…':group?group.label:draft ? brainstormLabel(draft.status) : 'New idea';
  $('brainstorm-status').classList.toggle('blocked',!!group?.attention||draft?.status==='blocked');
  $('brainstorm-status').classList.toggle('completed',!!group?.total&&group.completed===group.total);
  if (!draft) {
    const allowed = findProject(state.boardProject)?.allowed_harnesses || ['codex','claude'];
    if (!allowed.includes(ui.brain)) ui.brain = allowed.find((h) => ['codex','claude'].includes(h)) || '';
    if (changed('brainstorm-new-providers', [state.boardProject,allowed])) { $('brainstorm-brain').replaceChildren(...allowed.filter((h) => ['codex','claude'].includes(h)).map((h) => { const option=el('option','',harnessName(h)); option.value=h; return option; })); }
    $('brainstorm-idea').value = ui.idea; $('brainstorm-brain').value = ui.brain;
  } else {
    if (changed('brainstorm-messages', [draft.id,draft.messages,draft.brain_harness,draft.questions])) {
      const box = $('brainstorm-messages');
      const priorCount=Number(box.dataset.count||0),sameDraft=box.dataset.draft===draft.id;
      const content = (draft.messages || []).map((item) => {
        const failed=(['failed','blocked','error'].includes(item.status)&&item.source!=='controller_evidence') || item.role==='system' || item.source==='controller';
        const row=failed?brainstormFailureMessage(item,draft):message(item.role || 'assistant',messageText(item) || (Object.keys(item.answers || {}).length?'Answers':''),item.created_at);
        if (item.role === 'assistant'&&!failed) { const provider=item.harness||draft.brain_harness;row.querySelector('.message-meta strong').textContent=item.source==='controller_evidence'?'Recorded evidence':harnessName(provider); row.querySelector('.message-avatar').textContent=item.source==='controller_evidence'?'K':provider==='claude'?'Cl':'Co'; }
        if (item.answers && Object.keys(item.answers).length) { const answers=el('dl','brainstorm-answer-receipt'); for(const [id,value]of Object.entries(item.answers)) { const question=(draft.questions || []).find(q=>q.id===id),entry=el('div'); const values=Array.isArray(value)?value:[value]; entry.append(el('dt','',question?.prompt || id),el('dd','',values.map(v=>question?.options?.find(option=>option.id===v)?.label || v).join(', '))); answers.append(entry); } row.append(answers); }
        return row;
      });
      replacePreserving(box,content.length?content:[el('p','empty','The lead agent will develop the idea here.')]);box.dataset.draft=draft.id;box.dataset.count=String(content.length);
      if(sameDraft&&content.length>priorCount)content.at(-1)?.classList.add('brainstorm-arrived');
    }
    $('brainstorm-message').value = ui.text;
    renderBrainstormQuestions(ui); renderBrainstormEditor(ui); renderBrainstormPreview(ui);
    const content=$('brainstorm-feed-content'),panel=$('brainstorm-plan-panel');
    if(draft.status==='committed'){if(content.firstElementChild!==panel)content.prepend(panel);}
    else if($('brainstorm-messages').nextElementSibling!==panel)$('brainstorm-messages').after(panel);
    renderBrainstormTasks(ui);

  }
  syncBrainstormControls();
  if(draft)finishFeed('brainstorm',draft.id,[draft.revision,draft.messages,draft.questions,draft.plan,draft.active_job,draft.failure,draft.created_tasks,ui.pendingMessage?.phase,ui.syncError,ui.retryingRound]);
}
function syncBrainstormControls() {
  const ui=brainstormUI(), draft=ui.data, active=!!draft?.active_job_id || draft?.status === 'thinking' || !!ui.pendingMessage || !!ui.roundRetry, committed=draft?.status === 'committed', busy=ui.busy || !state.online;
  $('brainstorm-error').hidden=!ui.error; $('brainstorm-error').textContent=ui.error;
  $('brainstorm-start').disabled=busy || !state.boardProject || !$('brainstorm-brain').value;
  $('brainstorm-start').textContent=ui.busy ? 'Starting…' : 'Start brainstorming';
  $('brainstorm-idea').disabled=ui.busy; $('brainstorm-brain').disabled=ui.busy;
  const followupAllowed=committed&&draft.committed_followup?.available===true;
  $('brainstorm-send').disabled=busy || active || committed&&!followupAllowed || !draft || ui.dirty&&!committed || !!ui.pendingMessage;
  $('brainstorm-send').textContent=ui.operation==='message'&&ui.busy ? 'Sending…' : ui.answerDirty ? 'Send answers' : 'Send reply';
  const questions=draft?.questions||[], unanswered=questions.filter(q=>q.required&&!(Array.isArray(ui.answers[q.id])?ui.answers[q.id].length:String(ui.answers[q.id]||'').trim()));
  $('brainstorm-question-panel').hidden=committed||!questions.length;
  const answeredCount=questions.filter(q=>Array.isArray(ui.answers[q.id])?ui.answers[q.id].length:String(ui.answers[q.id]||'').trim()).length;
  $('brainstorm-question-count').textContent=questions.length?`${answeredCount} of ${questions.length} answered`:'';
  $('brainstorm-questions-link').hidden=committed||!questions.length;$('brainstorm-questions-link').textContent=unanswered.length?`Questions · ${unanswered.length}`:'Questions';
  const planCount=(committed?draft.plan?.tasks:ui.plan.tasks)?.length||0;
  $('brainstorm-plan-link').hidden=!draft;$('brainstorm-plan-link').textContent=planCount?`${committed?'Tasks':'Plan'} · ${planCount}`:'Plan';
  $('brainstorm-composer-label').textContent=ui.operation==='message'&&ui.busy?'Sending your reply':committed?'Ask about these tasks':unanswered.length?'Answer the questions above':ui.answerDirty?'Your answers are ready to send':active?'Write your next message':'Continue the conversation';
  $('brainstorm-next-step').textContent=ui.busy?'':committed?(draft.committed_followup?.available||draft.committed_followup?.active?'Read-only replies use the tasks’ recorded progress.':draft.committed_followup?.reason||'Follow-ups are not available on this controller.'): active?'You can keep writing while the reply is prepared.':unanswered.length?`${unanswered.length} required ${unanswered.length===1?'answer':'answers'} remaining`:draft?.can_commit?'The plan is ready to add to To do.':'';
  $('brainstorm-settings-label').textContent='After adding · '+(ui.autopilot?'Auto':'Manual')+(ui.ciAutofix?' · Auto-fix CI':'');
  $('brainstorm-message').disabled=ui.busy || committed&&!followupAllowed&&!active || !draft;
  $('brainstorm-message').placeholder=committed?'Ask about progress, results or what needs attention…':'Add context or refine the plan…';
  $('brainstorm-dispatch').textContent=ui.dirty&&!committed ? 'Save your plan edits before sending another reply.' : '';
  renderBrainstormActivity(ui);
  $('brainstorm-save-row').hidden=!ui.dirty||committed;
  $('brainstorm-save').textContent=ui.planChanged?'Save plan':'Save settings';
  $('brainstorm-save').disabled=busy || active || committed || !ui.dirty;
  $('brainstorm-add-task').disabled=busy || active || committed || !draft || (ui.plan.tasks || []).length>=12;
  $('brainstorm-plan-state').textContent=committed?`${draft.plan?.tasks?.length||0} tasks · approved`:ui.dirty ? 'Unsaved edits' : draft?.plan?.tasks?.length ? `${draft.plan.tasks.length} tasks · saved` : 'Waiting for a plan';
  const conflict=!committed && ui.dirty && ui.editRevision !== draft?.revision;
  $('brainstorm-conflict').hidden=!conflict; $('brainstorm-conflict').textContent='The saved draft changed while you were editing. Your edits are kept; load the latest plan before changing it again.';
  $('brainstorm-load-latest').hidden=!conflict; $('brainstorm-load-latest').disabled=busy;
  $('brainstorm-mode').value=ui.autopilot?'auto':'manual'; $('brainstorm-mode').disabled=busy || active || committed || !draft;
  $('brainstorm-ci-autofix').checked=ui.ciAutofix;$('brainstorm-ci-autofix').disabled=busy||active||committed||!draft;
  $('brainstorm-mode-note').textContent=ui.autopilot?'Eligible tasks start automatically after you click Add to To do.':'Tasks wait in To do until you start them.';
  const hasPlan=!!ui.plan.tasks?.length;$('brainstorm-plan-panel').querySelector('.brainstorm-commit').hidden=!hasPlan;
  $('brainstorm-plan-edit').hidden=committed||!hasPlan&&active;$('brainstorm-plan-settings').hidden=committed||!hasPlan;$('brainstorm-commit-note').hidden=committed||!hasPlan;
  $('brainstorm-commit').hidden=committed||!hasPlan;
  $('brainstorm-commit').disabled=busy || active || committed || !draft?.can_commit || conflict || ui.answerDirty || !(ui.plan.tasks || []).length;
  $('brainstorm-commit').textContent=ui.busy&&ui.operation!=='message' ? 'Saving…' : `Add ${(ui.plan.tasks || []).length || ''} ${(ui.plan.tasks || []).length===1?'task':'tasks'} to To do`;
  $('brainstorm-commit-note').textContent=committed ? '' : ui.answerDirty ? 'Send your answers before adding tasks.' : draft?.commit_blocked_reason || 'Review the plan and add its tasks when you are ready.';
  for (const input of $('brainstorm-plan-editor').querySelectorAll('input,textarea,button')) input.disabled=busy || active || committed;
  for (const input of $('brainstorm-questions').querySelectorAll('input,textarea')) input.disabled=busy || active || committed;
}
function markBrainstormPlan(ui, planChanged = true) {
  ui.planChanged ||= planChanged;
  if (!ui.dirty) ui.editRevision=ui.data?.revision;
  ui.dirty=true; ui.error=''; syncBrainstormControls();
}
function brainstormGroupState(draft) {
  const tasks=draft?.created_tasks||[], completed=tasks.filter(task=>task.lane==='done'&&task.completion).length;
  const attention=tasks.filter(task=>!task.deleted_at&&!task.restore_paused&&(task.recovery?.requires_owner||task.ci_recovery?.requires_owner||['failed','blocked'].includes(task.status)&&!task.dependency_blocked_reason&&!recoveryActive(task.recovery)&&!recoveryActive(task.ci_recovery))).length;
  return {total:tasks.length,completed,attention,label:attention?`${attention} need attention`:tasks.length?`${completed} of ${tasks.length} completed`:'Tasks added'};
}
function renderBrainstormTasks(ui) {
  const draft=ui.data,box=$('brainstorm-created');
  if(!changed('brainstorm-created',[draft.id,draft.status,draft.created_cards,draft.created_tasks]))return;
  if(draft.status!=='committed'){box.replaceChildren();return;}
  const tasks=draft.created_tasks || (draft.created_cards||[]).map((card,index)=>typeof card==='object'?card:{id:card,title:draft.plan?.tasks?.[index]?.title||'Task '+(index+1)});
  const completed=tasks.filter(task=>task.completion&&task.lane==='done').length;
  const heading=el('p','field-note',draft.created_tasks?`${completed} of ${tasks.length} tasks completed`:'Tasks added to To do. Open a task for its current progress.');
  const list=el('ol','approved-tasks');
  for(const task of tasks){
    const row=el('li','approved-task'),link=el('a','approved-task-link',task.title||'Open task');link.href='#card/'+encodeURIComponent(task.id);
    const active=(task.stages||[]).findLast(stage=>['running','queued'].includes(stage.status));
    let label=task.status?human(task.status):'View progress';
    if(active)label=`${human(active.stage)} · ${human(active.status)}`;
    label=recoveryLabel(task.ci_recovery)||recoveryLabel(task.recovery)||label;
    if(task.completion)label=completionText(task);
    if(task.restore_paused)label='Restored · paused';
    if(task.deleted_at)label='In Trash';
    row.append(link,el('span','approved-task-status',label));
    if(task.dependency_blocked_reason)row.append(el('p','field-note',task.dependency_blocked_reason));
    if(task.summary){const detail=el('details','conversation-disclosure');detail.dataset.key='task-summary-'+task.id;detail.append(el('summary','','Latest result'),formattedResponse(task.summary));row.append(detail);}
    list.append(row);
  }
  replacePreserving(box,[heading,list]);
}
function renderBrainstormPreview(ui) {
  if(!changed('brainstorm-preview',[ui.data.id,ui.data.status,ui.plan,ui.dirty]))return;
  const box=$('brainstorm-plan-preview');
  $('brainstorm-plan-panel').querySelector('.plan-heading h2').textContent=ui.data.status==='committed'?'Plan & progress':'Task plan';
  if(ui.data.status==='committed'){box.replaceChildren(formattedResponse(ui.data.plan?.summary||'Approved task plan','plan-summary'));return;}
  replacePreserving(box,[(ui.plan.tasks||[]).length?planContent(ui.plan):el('p','field-note','The plan will appear here as the idea takes shape.')]);
}
function renderBrainstormEditor(ui) {
  const draft=ui.data, box=$('brainstorm-plan-editor');
  if (!changed('brainstorm-editor',[draft.id,ui.editorVersion])) return;
  const plan=ui.plan; plan.tasks ||= [];
  const summaryLabel=el('label','brainstorm-field','Plan summary'), summary=el('textarea'); summary.rows=3; summary.maxLength=2000; summary.value=plan.summary || ''; summary.setAttribute('aria-label','Plan summary'); summary.addEventListener('input',()=>{plan.summary=summary.value;markBrainstormPlan(ui);}); summaryLabel.append(summary);
  const list=el('ol','brainstorm-task-editors');
  for (const [index,task] of plan.tasks.entries()) {
    const row=el('li','brainstorm-task-editor'), heading=el('div','brainstorm-task-title'), titleLabel=el('label','brainstorm-field','Task '+(index+1)), title=el('textarea'); title.rows=2; title.value=task.title || ''; title.maxLength=240; title.setAttribute('aria-label','Task '+(index+1)+' title'); title.addEventListener('input',()=>{task.title=title.value;for(const label of box.querySelectorAll('[data-depends-task]'))if(label.dataset.dependsTask===task.id)label.lastChild.textContent=title.value || task.id;markBrainstormPlan(ui);}); titleLabel.append(title);
    const remove=el('button','icon-button','×'); remove.type='button';remove.setAttribute('aria-label','Remove task '+(index+1));remove.addEventListener('click',()=>{plan.tasks.splice(index,1);for(const next of plan.tasks)next.depends_on=(next.depends_on || []).filter(id=>id!==task.id);markBrainstormPlan(ui);ui.editorVersion+=1;renderBrainstormEditor(ui);syncBrainstormControls();});heading.append(titleLabel,remove);row.append(heading);
    const promptLabel=el('label','brainstorm-field','Description'), prompt=el('textarea');prompt.rows=3;prompt.maxLength=12000;prompt.value=task.prompt || '';prompt.setAttribute('aria-label','Task '+(index+1)+' description');prompt.addEventListener('input',()=>{task.prompt=prompt.value;markBrainstormPlan(ui);});promptLabel.append(prompt);row.append(promptLabel);
    const criteriaLabel=el('label','brainstorm-field','Acceptance checks · one per line'), criteria=el('textarea');criteria.rows=2;criteria.maxLength=4000;criteria.value=Array.isArray(task.acceptance_criteria)?task.acceptance_criteria.join('\n'):'';criteria.setAttribute('aria-label','Task '+(index+1)+' acceptance checks');criteria.addEventListener('input',()=>{task.acceptance_criteria=criteria.value.split('\n').map(s=>s.trim()).filter(Boolean);markBrainstormPlan(ui);});criteriaLabel.append(criteria);row.append(criteriaLabel);
    const dependencies=el('details','brainstorm-dependencies');dependencies.dataset.key='dependencies-'+task.id;const caption=el('summary','','Dependencies'+((task.depends_on || []).length?' · '+task.depends_on.length:''));dependencies.append(caption);
    for (const candidate of plan.tasks) if(candidate.id!==task.id){const label=el('label','brainstorm-choice'),input=el('input');label.dataset.dependsTask=candidate.id;input.type='checkbox';input.checked=(task.depends_on || []).includes(candidate.id);input.addEventListener('change',()=>{task.depends_on=input.checked?[...(task.depends_on || []),candidate.id]:(task.depends_on || []).filter(id=>id!==candidate.id);caption.textContent='Dependencies'+(task.depends_on.length?' · '+task.depends_on.length:'');markBrainstormPlan(ui);});label.append(input,document.createTextNode(candidate.title || candidate.id));dependencies.append(label);}
    if(plan.tasks.length===1)dependencies.append(el('p','field-note','No other tasks in this plan.'));row.append(dependencies);list.append(row);
  }
  box.replaceChildren(summaryLabel,list);
  if(!plan.tasks.length)box.append(el('p','empty','The proposed tasks will appear here. You can edit them before adding them to To do.'));
}
function renderBrainstormQuestions(ui) {
  const draft=ui.data;
  if(!changed('brainstorm-questions',[draft.id,draft.questions,draft.answers]))return;
  const items=[];
  for(const [index,question]of(draft.questions || []).entries()){
    const answered=Object.hasOwn(draft.answers || {},question.id) && (Array.isArray(draft.answers[question.id])?draft.answers[question.id].length>0:!!draft.answers[question.id]);
    const group=el('fieldset','brainstorm-question');group.append(el('legend','',question.prompt));if(question.required)group.append(el('span','field-note',answered?'Saved answer':'Answer required'));
    const update=value=>{ui.answers[question.id]=value;ui.answerDirty=true;ui.error='';syncBrainstormControls();};
    if(['single_choice','multi_choice'].includes(question.type)){
      for(const option of question.options || []){const label=el('label','brainstorm-choice'),input=el('input');input.type=question.type==='multi_choice'?'checkbox':'radio';input.name='brainstorm-question-'+index;input.value=option.id;input.checked=Array.isArray(ui.answers[question.id])?ui.answers[question.id].includes(option.id):ui.answers[question.id]===option.id;
        input.addEventListener('change',()=>update(question.type==='multi_choice'?input.checked?[...(ui.answers[question.id] || []),option.id]:(ui.answers[question.id] || []).filter(v=>v!==option.id):option.id));const text=el('span');text.append(el('strong','',option.label));if(option.description)text.append(el('small','',option.description));label.append(input,text);group.append(label);}
    }else{const input=el('textarea');input.rows=2;input.maxLength=4000;input.value=ui.answers[question.id] || '';input.setAttribute('aria-label',question.prompt);input.addEventListener('input',()=>update(input.value));group.append(input);}
    if(answered){const saved=el('details','brainstorm-answered');saved.dataset.key='answered-'+question.id;saved.append(el('summary','','Answered · '+question.prompt),group);items.push(saved);}else items.push(group);
  }
  $('brainstorm-questions').replaceChildren(...items);
}
async function createBrainstorm(event) {
  event.preventDefault();const ui=brainstormUI(),epoch=state.epoch,project=state.boardProject;if(ui.busy || !state.online || !ui.idea.trim() || !project)return;
  const body=brainstormRequest(ui,'create',{project,idea:ui.idea.trim(),brain_harness:ui.brain,ci_autofix:ciDefault(findProject(project))});ui.busy=true;ui.error='';syncBrainstormControls();
  try{const result=await api('/brainstorms',{method:'POST',body});if(epoch!==state.epoch)return;const draft=result.draft || result;if(!draft.id)throw new Error('The controller did not return a draft.');forgetBrainstormRequest(ui,'create');ui.idea='';const saved={...ui,data:null,requests:new Map(),requestKeys:new Map(),busy:false};acceptBrainstorm(saved,draft);state.brainstorms.set(draft.id,saved);if(state.view==='brainstorm'&&!state.brainstormId&&state.boardProject===project)location.hash='#brainstorm/'+encodeURIComponent(draft.id);}
  catch(error){if(epoch===state.epoch)ui.error=error.message+' Your idea is kept. Retry sends the same request.';}
  finally{ui.busy=false;if(epoch===state.epoch&&state.view==='brainstorm')renderBrainstorm();}
}
async function saveBrainstormPlan(ui, id) {
  if(!ui.dirty)return;
  const changes={...(ui.planChanged?{plan:structuredClone(ui.plan)}:{}),autopilot:ui.autopilot,...(ui.ciChanged?{ci_autofix:ui.ciAutofix}:{})};
  const body=brainstormRequest(ui,'save',{...changes,revision:ui.editRevision},JSON.stringify(changes));
  const result=await api('/brainstorms/'+encodeURIComponent(id),{method:'POST',body});forgetBrainstormRequest(ui,'save');ui.dirty=false;ui.planChanged=false;ui.ciChanged=false;acceptBrainstorm(ui,result.draft || result);
}
async function mutateBrainstorm(operation) {
  if(operation==='message')return sendBrainstormReply();
  const id=state.brainstormId,ui=brainstormUI(),draft=ui.data,epoch=state.epoch;if(!id || !draft || ui.busy || !state.online)return;
  if(operation==='commit'&&!draft.can_commit)return;
  ui.busy=true;ui.error='';syncBrainstormControls();
  try{
    if(operation==='save'||operation==='commit')await saveBrainstormPlan(ui,id);
    if(epoch!==state.epoch)return;
    if(operation==='commit'){
      const body=brainstormRequest(ui,'commit',{revision:ui.data.revision},'commit');
      const result=await api('/brainstorms/'+encodeURIComponent(id)+'/commit',{method:'POST',body});if(epoch!==state.epoch)return;forgetBrainstormRequest(ui,'commit');acceptBrainstorm(ui,result.draft || result);state.boardLane='backlog';$('board-lane').value='backlog';notice(ui.data.autopilot?'Tasks added to To do. Auto can now start eligible work.':'Tasks added to To do. No implementation has started.','success');
    }
  }catch(error){if(epoch===state.epoch){ui.error=error.message+(error.status===409?' Your changes are kept. Review the latest saved draft.':' Your changes are kept. Retry sends the same request.');if(error.status===409){forgetBrainstormRequest(ui,operation);if(operation==='save'||operation==='commit')forgetBrainstormRequest(ui,'save');await refreshBrainstorm();}}}
  finally{ui.busy=false;if(epoch===state.epoch&&state.view==='brainstorm'&&state.brainstormId===id)renderBrainstorm();}
}

function planContent(plan) {
  const content = el('div', 'plan-document');
  if (plan.summary) content.append(formattedResponse(plan.summary, 'plan-summary'));
  const tasks = Array.isArray(plan.tasks) ? plan.tasks : [], list = el('ol', 'plan-tasks');
  for (const [index, task] of tasks.entries()) {
    const item = el('li', 'plan-task'), heading = el('div', 'plan-task-heading');
    heading.append(el('span', 'plan-task-number', String(index + 1)), el('h3', '', task.title || task.id || 'Task ' + (index + 1)));
    const detail=el('details','plan-task-detail'); detail.dataset.key='plan-task-'+(task.id||index);
    const caption=el('summary');caption.append(heading);detail.append(caption);item.append(detail);
    if (task.prompt) detail.append(formattedResponse(task.prompt, 'plan-task-body'));
    if (Array.isArray(task.acceptance_criteria) && task.acceptance_criteria.length) {
      const checks = el('ul', 'plan-criteria'); for (const criterion of task.acceptance_criteria) checks.append(el('li', '', criterion));
      detail.append(el('h4', '', 'Acceptance checks'), checks);
    }
    const dependencies = (task.depends_on || []).map((id) => tasks.find((candidate) => candidate.id === id)?.title || id);
    const metadata = [task.harness ? harnessName(task.harness) : '', dependencies.length ? 'After: ' + dependencies.join(' · ') : 'No dependencies'].filter(Boolean);
    detail.append(el('p', 'plan-task-meta', metadata.join(' · '))); list.append(item);
  }
  content.append(list); return content;
}
function renderRunPlan(run) {
  const plan = run.plan;
  $('run-plan').hidden = isHistory(run) || !Array.isArray(plan?.tasks) || !plan.tasks.length;
  if ($('run-plan').hidden || !changed('run-plan', [run.id, plan])) return;
  const heading = el('div', 'plan-heading'); heading.append(el('h2', '', 'Plan'), el('span', 'count', plan.tasks.length + (plan.tasks.length === 1 ? ' task' : ' tasks')));
  replacePreserving($('run-plan'),[heading, planContent(plan)]);
}
function renderDetail() {
  const run = state.detail;
  if (!run || state.view !== 'runs') return;
  ensureFeed('run',run.id).beforeUpdate();
  const p = findProject(run.project); syncProjectContext(run.project);
  const history = isHistory(run);
  $('history-context').hidden = !history; if (history) renderHistoryContext(run.origin);
  $('conversation').hidden = false; $('execution-panel').hidden = false;$('run-details-link').hidden=false;
  $('project-context').hidden = history; $('artifact-panel').hidden = history;
  $('sheet-pipeline').hidden = history;
  $('work-tab').firstChild.textContent = history ? 'Answers ' : 'Execution ';
  $('mobile-evidence').lastElementChild.textContent = history ? 'Answers' : 'Evidence';
  renderFollowupComposer(run); renderCompletion(run); renderRunPlan(run);
  $('run-origin').hidden=history;if(changed('run-origin',[run.id,run.idea]))$('run-origin').replaceChildren(message('user',run.idea,run.created_at));
  const ci=run.ci_recovery || (state.card?.run_id===run.id?state.card.ci_recovery:null);
  if(changed('run-ci-recovery',[run.id,ci]))$('run-ci-recovery').replaceChildren(ciRecoveryStatus(ci,run.id));$('run-ci-recovery').hidden=!!state.card || !ciRecoveryLabel(ci);
  $('page-title').textContent = short(state.card?.title || run.idea || run.title || run.id, 125);
  $('page-title').title = state.card?.title || run.idea || run.title || run.id;
  $('workspace-label').textContent = p?.name || run.project;
  $('page-context').textContent = history ? 'Session questions' : 'Task';
  $('run-status').replaceWith(Object.assign(history ? el('span', 'history-status', 'History · unverified') : run.recovery?.status !== 'recovered' && recoveryLabel(run.recovery) ? el('span', 'badge', recoveryLabel(run.recovery)) : run.status === 'completed' ? el('span', 'badge completed', completionText(run)) : badge(run.status), { id: 'run-status' }));
  $('run-brain').textContent = (run.brain_harness ? harnessName(run.brain_harness) : 'Project default') + ' · lead agent';
  const firstStarted = (run.jobs || []).map((job) => job.started_at).filter(Boolean).sort()[0];
  $('run-started').textContent = firstStarted ? 'Worker started ' + when(firstStarted, true) : terminal.has(run.status) ? 'Recorded ' + when(run.created_at, true) : 'Accepted ' + when(run.created_at, true) + ' · awaiting worker';
  $('copy-run-id').textContent = run.id;
  $('run-overview').hidden = history;
  const candidate = retryCandidate(run), info = run.retry || (candidate ? { available:true, job_id:candidate.id, stage:candidate.stage } : null);
  const recovery = visibleRecovery(run);
  if (changed('run-recovery', [run.id, recovery, history])) $('run-recovery').replaceChildren(recoveryStatus(recovery, run.id, false, !history)); $('run-recovery').hidden = !!state.card || !recoveryLabel(recovery);
  $('run-retry').replaceChildren(retryControl(run.id, info, candidate, run.recovery)); $('run-retry').hidden = !!state.card || (!candidate && (!['failed','blocked'].includes(run.status) || !(info?.reason || info?.blocked_reason)));
  $('chat-controls').hidden = !!run.deleted_at || !!state.card?.deleted_at || !!state.card?.restore_paused;
  $('run-summary').hidden = history || !run.summary || (run.messages || []).some((item) => item.role !== 'user' && messageText(item) === run.summary);
  if (changed('run-summary', [run.id, run.summary])) $('run-summary').replaceChildren(formattedResponse(run.summary || ''));
  $('conversation').removeAttribute('aria-busy');
  renderMessages(run); renderPipeline(run); renderJobs(run); renderTimeline(run); if (!history) { renderArtifacts(run); renderProjectFacts(p); } renderWorkers(); syncControls();
  $('run-plan-link').hidden=$('run-plan').hidden; $('run-progress-link').hidden=history; $('run-progress').hidden=history;
  $('run-progress').querySelector(':scope > summary').textContent='Execution · '+human(run.status);
  $('task-options').hidden=!state.card;syncTaskBack(); syncConversationLayout();
  finishFeed('run',run.id,[run.messages,run.plan,run.summary,run.status,run.completion,run.recovery,run.ci_recovery,(run.jobs||[]).map(j=>[j.id,j.status,j.dispatch,j.result?.summary])]);
}
function setTab(name, focus = false) {
  state.tab = name;
  for (const tab of ['work', 'activity']) {
    $(tab + '-tab').setAttribute('aria-selected', String(tab === name));
    $(tab + '-tab').tabIndex = tab === name ? 0 : -1;
    $(tab + '-panel').hidden = tab !== name;
  }
  if (focus) $(name + '-tab').focus();
}
function sidebar(open, focus = true) {
  $('sidebar').classList.toggle('open', open);
  $('sidebar-scrim').hidden = !open;
  $('menu-toggle').setAttribute('aria-expanded', String(open));
  $('menu-toggle').setAttribute('aria-label', open ? 'Close navigation' : 'Open navigation');
  if (window.matchMedia('(max-width: 700px)').matches) {
    $('main').inert = open;
    if (open && focus) $('new-run').focus();
    if (!open && focus) $('menu-toggle').focus();
  }
}
function saveDraft() { if (state.selected) state.drafts.set(state.selected, $('message').value); }
function setView(view) {
  if(state.view!==view)destroyFeed();
  $('task-options').hidden=!state.card;for(const id of ['card-recovery','card-ci-recovery','card-retry','card-transition-note'])$(id).hidden=true;
  $('run-plan').hidden = true;
  $('run-retry').hidden = true; $('run-recovery').hidden = true;
  $('completion-receipt').hidden = true;
  state.view = view; syncConversationLayout();
  $('history-context').hidden = true;
  $('history-sync').hidden = view === 'brainstorm' || !state.snapshot?.history;
  $('board-view').hidden = view !== 'board';
  $('brainstorm-view').hidden = view !== 'brainstorm';
  $('trash-view').hidden = view !== 'trash';
  $('trash-nav').classList.toggle('active',view === 'trash');
  $('run-ci-recovery').hidden = true;
  $('machines-view').hidden = view !== 'machines';
  $('access-view').hidden = view !== 'access';
  $('workspace-view').hidden = view !== 'runs';
  $('machines-nav').classList.toggle('active', view === 'machines');
  $('access-nav').classList.toggle('active', view === 'access');
  $('board-nav').classList.toggle('active', view === 'board');
  $('mobile-runs').setAttribute('aria-current', view === 'board' || view === 'brainstorm' || view === 'trash' || (view === 'runs' && state.cardId) ? 'page' : 'false');
  $('mobile-machines').setAttribute('aria-current', view === 'machines' ? 'page' : 'false');
  $('mobile-new').setAttribute('aria-current', view === 'runs' && !state.selected && !state.cardId ? 'page' : 'false');
  $('mobile-evidence').hidden = view !== 'runs' || !state.selected;
  $('workspace-view').classList.toggle('run-selected', view === 'runs' && !!state.selected);
  $('run-overview').hidden = view !== 'runs' || !state.detail || isHistory(state.detail);
  sidebar(false, false); renderRuns();
}
async function selectRun(id) {
  if(feedKey!=='run:'+id)destroyFeed();
  saveDraft(); state.selected = id; state.detail = null;
  state.fingerprints.delete('messages'); state.fingerprints.delete('jobs'); state.fingerprints.delete('events');
  setView('runs');
  $('intake').hidden = true; $('conversation').hidden = false; $('execution-panel').hidden = false;
  $('run-overview').hidden = true; $('project-context').hidden = true; $('artifact-panel').hidden = true;
  $('chat-controls').hidden = true; $('run-summary').hidden = true; $('run-origin').hidden=true; $('new-messages').hidden = true;
  $('page-title').textContent = 'Loading run…'; $('page-context').textContent = 'Run';
  $('run-status').textContent = 'Loading'; $('run-status').className = 'badge';
  $('messages').replaceChildren(el('p', 'loading', 'Loading the conversation and its evidence…'));
  $('jobs').replaceChildren(el('p', 'loading', 'Loading tasks…')); $('timeline').replaceChildren();
  $('conversation').setAttribute('aria-busy', 'true');
  $('message').value = state.drafts.get(id) || '';
  document.title = 'Kordlet · Run'; syncControls();
  if (!state.token && !state.authenticated) return;
  const epoch = state.epoch;
  try {
    const result = await api('/runs/' + encodeURIComponent(id));
    if (state.selected !== id || epoch !== state.epoch) return;
    state.detail = result.run || result;
    if (isBrainstorm(state.detail) && state.detail.brainstorm_id) { location.hash='#brainstorm/'+encodeURIComponent(state.detail.brainstorm_id); return; }
    if(!state.cardId){
      let card=state.cards.find(c=>c.run_id===id);
      if(!card&&state.detail.card_id){try{const result=await api('/cards/'+encodeURIComponent(state.detail.card_id));card=result.card||result;}catch{/* The run remains readable if its card is unavailable. */}}
      if(state.selected!==id||epoch!==state.epoch)return;
      if(card?.run_id===id){state.card=card;state.cardId=card.id;renderCardContext();}
    }
    renderDetail();
  } catch (error) {
    if (state.selected !== id || epoch !== state.epoch) return;
    $('conversation').removeAttribute('aria-busy');
    $('page-title').textContent = 'Run unavailable';
    const box = el('div', 'error-state'); box.append(el('p', '', error.message));
    const retry = el('button', 'button', 'Try again'); retry.type = 'button'; retry.addEventListener('click', () => selectRun(id)); box.append(retry);
    $('messages').replaceChildren(box); $('jobs').replaceChildren(el('p', 'empty', 'Run details could not be loaded.'));
  }
}
function navigateRun(id) {
  const next = '#run/' + encodeURIComponent(id);
  if (location.hash === next) selectRun(id); else location.hash = next;
}
function readLocation() {
  const hash = location.hash;
  if (hash === '#machines') { saveDraft(); setView('machines'); $('page-title').textContent = 'Machines & usage'; $('workspace-label').textContent = 'Workspace'; $('page-context').textContent = 'Infrastructure'; document.title = 'Kordlet · Machines & usage'; refreshManagement(); }
  else if (hash === '#access') { saveDraft(); setView('access'); $('page-title').textContent = 'Sign-in & devices'; $('workspace-label').textContent = 'Workspace'; $('page-context').textContent = 'Access'; document.title = 'Kordlet · Sign-in & devices'; refreshAccess(); }
  else if (hash === '#trash') showTrash();
  else if (hash.startsWith('#brainstorm/')) { try { openBrainstorm(decodeURIComponent(hash.slice(12))); } catch { showBoard(); notice('The brainstorm link is not valid.', 'error'); } }
  else if (hash.startsWith('#card/')) { try { selectCard(decodeURIComponent(hash.slice(6))); } catch { showBoard(); notice('The card link is not valid.', 'error'); } }
  else if (hash.startsWith('#run/')) { state.card = null; state.cardId = null; $('card-context').hidden = true; try { selectRun(decodeURIComponent(hash.slice(5))); } catch { showBoard(); notice('The run link is not valid.', 'error'); } }
  else showBoard();
}
function applySnapshot(snapshot) {
  state.snapshot = snapshot;
  renderProjects(); renderRuns(); renderWorkers();
  $('pause-label').textContent = snapshot.paused ? 'Resume dispatch' : 'Pause dispatch';
  $('pause').firstElementChild.replaceChildren(icon(snapshot.paused ? 'play' : 'pause'));
  $('dispatch-note').hidden = !snapshot.paused;
  for (const [key, id] of [['queued','queue-waiting'],['running','queue-running'],['blocked','queue-blocked']]) $(id).textContent = Number.isFinite(snapshot.queue?.[key]) ? snapshot.queue[key] : '—';
  $('queue-state').textContent = snapshot.queue ? 'Live jobs' : 'Not reported';
  const ready = (snapshot.workers || []).filter((worker) => worker.online && worker.enabled !== false && !['disabled','revoked'].includes(worker.status)).length;
  const history = snapshot.history; $('history-sync').hidden = !history || state.view === 'brainstorm';
  $('history-sync').textContent = history ? [history.scanning ? 'Importing session history…' : '', history.last_success_at ? 'History last imported ' + when(history.last_success_at, true) : 'History has not been imported yet', history.availability === 'unavailable' ? 'Import unavailable' : ''].filter(Boolean).join(' · ') : '';
  $('board-health').textContent = `${ready} worker${ready === 1 ? '' : 's'} online` + (Number.isFinite(snapshot.queue?.queued) ? ` · ${snapshot.queue.queued} jobs waiting` : '');
  $('footer-mode').textContent = snapshot.paused ? 'Dispatch paused' : 'Controller connected';
  connection(true, snapshot.paused ? 'Dispatch paused' : state.authenticated ? 'Connected' : 'Setup access');
  state.lastSync = Date.now();
  $('last-sync').textContent = 'Synced ' + when(new Date().toISOString());
}
async function refresh() {
  if (!state.token && !state.authenticated) return;
  if (state.refreshing) return state.refreshing;
  const epoch = state.epoch;
  const lifecycleVersion = state.lifecycleVersion;
  const selected = state.selected;
  const task = (async () => {
    try {
      const snapshot = await api('/snapshot');
      if (epoch !== state.epoch || lifecycleVersion !== state.lifecycleVersion) return;
      applySnapshot(snapshot);
      if (selected && state.selected === selected && state.view === 'runs') {
        const result = await api('/runs/' + encodeURIComponent(selected));
        if (epoch === state.epoch && state.selected === selected && lifecycleVersion === state.lifecycleVersion) { state.detail = result.run || result; renderDetail(); }
      }
      if (state.cardId && state.view === 'runs') await refreshCard();
      if ($('notice').dataset.connectionError === 'true') { notice(); delete $('notice').dataset.connectionError; }
      if (state.view === 'machines') await refreshManagement();
      if (state.view === 'access') await refreshAccess();
      if (state.view === 'board') await refreshBoard();
      if (state.view === 'trash') await refreshTrash();
      if (state.view === 'brainstorm') { if (state.brainstormId) await refreshBrainstorm(); else renderBrainstorm(); }
    } catch (error) {
      if (epoch !== state.epoch || lifecycleVersion !== state.lifecycleVersion) return;
      connection(false, 'Connection interrupted');
      $('last-sync').textContent = state.lastSync ? 'Last synced ' + when(new Date(state.lastSync).toISOString()) + ' · offline' : 'Waiting for a connection';
      notice(error.message + (state.snapshot ? ' Showing the last recorded state. Reconnecting automatically.' : ' Reconnect to load private work. Only the interface is available offline.'), 'error');
      $('notice').dataset.connectionError = 'true';
    }
  })();
  state.refreshing = task; syncControls();
  try { await task; } finally { if (state.refreshing === task) state.refreshing = null; syncControls(); }
}
async function refreshAfterMutation() {
  if (state.refreshing) await state.refreshing;
  await refresh();
}
function uuid() {
  if (crypto.randomUUID) return crypto.randomUUID();
  const bytes = new Uint8Array(16); crypto.getRandomValues(bytes);
  return [...bytes].map((byte) => byte.toString(16).padStart(2, '0')).join('');
}
function showBoard() {
  saveDraft(); state.selected = null; state.detail = null; state.cardId = null; state.card = null;
  setView('board'); $('card-context').hidden = true; $('run-overview').hidden = true; $('run-retry').hidden = true;
  $('page-title').textContent = 'Board'; $('page-title').removeAttribute('title');
  $('workspace-label').textContent = findProject(state.boardProject)?.name || 'Workspace'; $('page-context').textContent = 'Tasks';
  document.title = 'Kordlet · Board'; resetBoardQuery();
  if (findProject(state.boardProject)?.history_only) { state.boardLane = 'done'; $('board-lane').value = 'done'; }
  refreshBoard();
}
function laneOptions(select, card) {
  select.replaceChildren();
  if (card.restore_paused) {
    const placeholder=el('option','','Restored · paused');placeholder.value='';placeholder.disabled=true;
    const restart=el('option','','Restart with a new Plan');restart.value='plan';restart.disabled=!card.available_transitions?.includes('plan');
    select.append(placeholder,restart);select.value='';select.disabled=!state.online||state.moving.has(card.id)||restart.disabled;return;
  }
  for (const [id, label] of lanes) {
    if (id === 'brainstorm') continue;
    const option = el('option', '', label); option.value = id;
    option.disabled = id !== card.lane && !card.available_transitions?.includes(id);
    if (card.transition_blocked?.[id]) { option.title = card.transition_blocked[id]; option.disabled = true; }
    select.append(option);
  }
  select.value = card.lane; select.disabled = !!card.deleted_at || !!card.managed_externally || state.moving.has(card.id) || !state.online;
}
function resetBoardQuery() {
  if (state.boardQueryProject !== state.boardProject) {
    state.boardQueryProject = state.boardProject; state.boardQuery = ''; $('board-search').value = '';
    clearTimeout(state.boardSearchTimer); state.boardAppliedQuery = ''; state.boardSearching = false; state.boardHistoryOpen = false; state.boardHistoryTotal = 0;
    state.boardVersion += 1; state.boardRefresh = null;
    state.cards = []; state.boardTotal = 0; state.boardCursor = null; state.boardExpanded = false;
    state.boardLoadingMore = false; state.boardPageError = ''; state.boardLaneLimits = {};
    state.fingerprints.delete('board');
  }
}
function changeBoardScope(preserveNormal = false) {
  state.boardVersion += 1; state.boardRefresh = null; state.boardCursor = null; state.boardExpanded = false;
  state.cards = preserveNormal ? state.cards.filter((card) => !isHistory(card)) : []; state.boardLaneLimits = {}; state.boardPageError = ''; state.boardLoadingMore = false;
  state.fingerprints.delete('board'); renderBoard(); void refreshBoard();
}
function searchBoard(immediate = false) {
  clearTimeout(state.boardSearchTimer); state.boardQuery = $('board-search').value.slice(0, 200);
  state.boardSearching = true; renderBoard();
  const apply = () => { const preserve = !state.boardQuery.trim() && !state.boardAppliedQuery; state.boardAppliedQuery = state.boardQuery.trim(); changeBoardScope(preserve); };
  if (immediate) apply(); else state.boardSearchTimer = setTimeout(apply, 250);
}
function mergeBoardPage(result, older) {
  const history = (card) => card.origin?.source === 'session_history' || card.status === 'imported_history';
  const showHistory = state.boardHistoryOpen || !!state.boardAppliedQuery;
  const drafts = (result.brainstorms || []).filter((draft) => draft.status !== 'committed').map((draft) => ({...draft, type:'brainstorm', lane:'brainstorm', draft_id:draft.id, title:draft.title || short(draft.idea), description:draft.idea || '', available_transitions:[]})).filter((draft) => matchesCardMetadata({...draft, assignee:{harness:draft.brain_harness}}, state.boardAppliedQuery));
  const incoming = [...drafts, ...(result.cards || []).filter((card) => !card.deleted_at && (showHistory || !history(card)))], previous = showHistory ? state.cards.filter(history) : [], next = incoming.filter(history);
  for(const card of incoming)if(!isBrainstorm(card))state.lifecycleKeys.delete('restore:'+card.id);
  const fresh = new Map(incoming.map((card) => [card.id, card]));
  const cards = new Map(incoming.filter((card) => !history(card)).map((card) => [card.id, card]));
  for (const card of older ? [...previous, ...next] : [...next, ...previous]) if (!cards.has(card.id)) cards.set(card.id, fresh.get(card.id) || card);
  state.cards = [...cards.values()]; state.boardTotal = Math.max((result.total || 0) + drafts.length, state.cards.length);
  if (state.boardAppliedQuery && state.cards.length && !state.cards.some((card) => card.lane === state.boardLane)) { state.boardLane = state.cards[0].lane; $('board-lane').value = state.boardLane; }
  state.boardHistoryTotal = result.history_total ?? incoming.filter(history).length;
  if (older || !state.boardExpanded) state.boardCursor = result.next_cursor ?? null;
  if (older) state.boardExpanded = true;
}
function matchesCardMetadata(card, query) {
  const term = query.trim().toLocaleLowerCase(); if (!term) return true;
  const origin = card.origin || {};
  return [card.title, card.description, card.assignee?.harness, card.assignee?.worker_id, origin.provider, origin.tool, origin.machine, origin.thread_id,
    state.snapshot?.workers?.find((worker) => worker.id === card.assignee?.worker_id)?.machine].filter((value) => typeof value === 'string').join(' ').toLocaleLowerCase().includes(term);
}
function renderBoard() {
  resetBoardQuery();
  const cards = state.boardSearching ? [] : state.cards;
  if (state.dragCard) return;
  $('board-count').textContent = state.boardAppliedQuery ? `${state.boardTotal} matches` : `${cards.length} current cards`;
  $('board-search-scope').textContent = state.boardSearching ? 'Searching project metadata…' : state.boardAppliedQuery ? `${state.boardTotal} matching cards · ${cards.length} loaded. Search covers this project’s card metadata.` : state.boardHistoryOpen ? `${cards.length} of ${state.boardTotal} cards loaded.` : 'Search this project’s tasks and completed session metadata.';
  $('browse-completed-sessions').hidden = state.boardHistoryOpen || !!state.boardQuery || !state.boardHistoryTotal;
  $('browse-completed-sessions').textContent = `Browse completed sessions (${state.boardHistoryTotal})`;
  $('collapse-completed-sessions').hidden = !state.boardHistoryOpen;
  $('load-older-sessions').hidden = state.boardCursor == null || (!state.boardHistoryOpen && !state.boardAppliedQuery) || state.boardSearching;
  $('load-older-sessions').disabled = state.boardLoadingMore || !state.online;
  $('load-older-sessions').textContent = state.boardLoadingMore ? 'Loading sessions…' : 'Load 10 older sessions';
  $('board-page-error').hidden = !state.boardPageError;
  $('board-page-error').textContent = state.boardPageError;
  $('clear-board-search').hidden = !state.boardQuery;
  $('board-search-empty').hidden = !state.boardQuery.trim() || !!cards.length || state.boardSearching || state.boardLoading;
  $('board-search-empty').textContent = 'No cards match this project’s metadata. Try a title, provider, machine or session ID.';
  $('board-lane-count').textContent = state.boardAppliedQuery ? `${state.boardTotal} matches` : `${cards.filter((card) => card.lane === state.boardLane).length} cards`;
  $('board-lane-count').setAttribute('aria-label', $('board-lane-count').textContent);
  if (!changed('board', [cards, state.boardLane, state.boardQuery, state.boardLaneLimits, state.boardLoading, state.boardHistoryOpen, state.boardHistoryTotal, state.online, [...state.moving]])) return;
  const scroll = $('kanban-board').scrollLeft;
  const laneScroll = new Map([...$('kanban-board').querySelectorAll('.kanban-lane')].map((lane) => [lane.dataset.lane, lane.querySelector('.lane-cards')?.scrollTop || 0]));
  const columns = lanes.map(([id, title]) => {
    const items = cards.filter((card) => card.lane === id);
    const column = el('section', 'kanban-lane lane-' + id + (state.boardLane === id ? ' mobile-selected' : ''));
    column.dataset.lane = id; column.setAttribute('aria-label', title + ' lane');
    const heading = el('div', 'lane-heading'); const name = el('h2');
    const mark = el('span', 'lane-mark'); mark.append(icon(id)); mark.setAttribute('aria-hidden', 'true');
    name.append(mark, document.createTextNode(title)); heading.append(name, el('span', 'lane-count', items.length)); column.append(heading);
    const list = el('div', 'lane-cards');
    const limit = state.boardLaneLimits[id] || (id === 'done' && !state.boardHistoryOpen && !state.boardAppliedQuery ? 3 : 10);
    for (const card of items.slice(0, limit)) {
      const [statusClass, statusLabel] = cardState(card);
      const article = el('article', 'board-card state-' + statusClass); article.dataset.id = card.id; article.draggable = state.online && !!card.available_transitions?.length;
      const open = el('button', 'card-open'); open.type = 'button';
      open.append(el('h3', '', card.title));
      const description = card.description || ''; const excerpt = isHistory(card) ? '' : description.startsWith(card.title + '\n') ? description.slice(card.title.length).trim() : description;
      if (excerpt && excerpt.trim() !== card.title.trim()) open.append(el('p', 'card-excerpt', short(excerpt, 110)));
      open.setAttribute('aria-label', 'Open ' + card.title);
      open.addEventListener('click', () => { location.hash = (isBrainstorm(card) ? '#brainstorm/' : '#card/') + encodeURIComponent(card.draft_id || card.id); });
      const metadata = el('div', 'card-metadata');
      const provider = card.brain_harness || card.assignee?.harness;
      const agent = el('span', 'card-agent'); agent.append(el('span', 'agent-initial', provider === 'claude' ? 'Cl' : provider === 'codex' ? 'Co' : '↗'), document.createTextNode(card.managed_externally ? harnessName(provider || card.origin?.provider || card.origin?.tool) : harnessName(provider)));
      metadata.append(agent);
      metadata.append(el('span', 'card-mode', isBrainstorm(card) ? 'Draft' : isHistory(card) ? 'Session history' : card.managed_externally ? 'External session' : card.autopilot ? 'Auto' : 'Manual'));
      article.append(open, metadata);
      if (!card.managed_externally && !card.restore_paused && recoveryLabel(visibleRecovery(card))) article.append(recoveryStatus(card.recovery, card.run_id, true));
      const machine = card.origin?.machine || (card.assignee?.worker_id ? state.snapshot?.workers?.find((worker) => worker.id === card.assignee.worker_id)?.machine || card.assignee.worker_id : null);
      if (machine) article.append(el('p', 'card-machine', machine));
      if (card.target_branch) { const branch = el('p', 'card-branch'); branch.append(icon('branch'), document.createTextNode(card.target_branch)); article.append(branch); }
      const footer = el('div', 'card-footer');
      const status = el('span', 'card-state', statusLabel); status.title = card.dependency_blocked_reason || card.ci_recovery?.summary || card.summary || statusLabel; footer.append(status);
      const move = document.createElement('select'); move.className = 'card-move'; move.setAttribute('aria-label', 'Move ' + card.title); laneOptions(move, card);
      move.addEventListener('change', () => { const lane = move.value; move.value = card.lane; moveCard(card.id, lane); }); if (!isBrainstorm(card)) footer.append(move); article.append(footer);
      if(!isBrainstorm(card)){const remove=el('button','icon-button card-delete');remove.type='button';remove.append(icon('trash'));remove.setAttribute('aria-label',lifecycleLabel(card)+' '+card.title);remove.title=lifecycleLabel(card);remove.disabled=!state.online||state.lifecycleBusy.has(card.id);remove.addEventListener('click',()=>void askDelete(card));footer.append(remove);}
      if (card.dependency_blocked_reason) article.append(el('p','card-dependency-note',card.dependency_blocked_reason));
      article.addEventListener('dragstart', (event) => { state.dragCard = card.id; event.dataTransfer.setData('text/plain', card.id); event.dataTransfer.effectAllowed = 'move'; article.classList.add('dragging'); });
      article.addEventListener('dragend', () => { state.dragCard = null; article.classList.remove('dragging'); renderBoard(); for (const lane of $('kanban-board').querySelectorAll('.drop-target')) lane.classList.remove('drop-target'); });
      list.append(article);
      if (['failed','blocked'].includes(card.status) && card.retry) article.append(retryControl(card.run_id, card.retry, null, card.recovery));
    }
    if (!items.length) list.append(el('p', 'lane-empty', state.boardSearching ? 'Searching…' : state.boardLoading && !cards.length ? 'Loading cards…' : state.boardQuery.trim() ? 'No matches in this lane' : id === 'done' && !state.boardHistoryOpen && state.boardHistoryTotal ? `${state.boardHistoryTotal} completed sessions are collapsed. Browse or search them above.` : 'No cards'));
    if (id === 'brainstorm' && !state.boardAppliedQuery) { const start = el('button', 'text-button brainstorm-lane-add', '+ New idea'); start.type = 'button'; start.disabled = !state.online; start.addEventListener('click', () => $('new-brainstorm').click()); list.append(start); }
    if (items.length > limit) {
      const more = el('button', 'button quiet lane-show-more', `Show ${Math.min(10, items.length - limit)} more`); more.type = 'button';
      more.setAttribute('aria-label', `Show more in ${title}: ${limit} of ${items.length} cards shown`);
      more.addEventListener('click', () => { state.boardLaneLimits[id] = limit + 10; renderBoard(); });
      list.append(more);
    }
    column.append(list);
    column.addEventListener('dragover', (event) => { if (state.cards.find((card) => card.id === state.dragCard)?.available_transitions?.includes(id)) { event.preventDefault(); event.dataTransfer.dropEffect = 'move'; column.classList.add('drop-target'); } });
    column.addEventListener('dragleave', (event) => { if (!column.contains(event.relatedTarget)) column.classList.remove('drop-target'); });
    column.addEventListener('drop', (event) => { event.preventDefault(); column.classList.remove('drop-target'); const cardId = event.dataTransfer.getData('text/plain'); if (state.cards.find((card) => card.id === cardId)?.available_transitions?.includes(id)) moveCard(cardId, id); });
    return column;
  });
  $('kanban-board').replaceChildren(...columns); $('kanban-board').scrollLeft = scroll;
  for (const lane of $('kanban-board').querySelectorAll('.kanban-lane')) lane.querySelector('.lane-cards').scrollTop = laneScroll.get(lane.dataset.lane) || 0;
}
async function refreshBoard(older = false) {
  if ((!state.token && !state.authenticated) || state.view !== 'board' || !state.boardProject) return;
  resetBoardQuery();
  const project = state.boardProject, epoch = state.epoch, version = state.boardVersion;
  if (state.boardRefresh) {
    if (!older) return state.boardRefresh;
    await state.boardRefresh;
    if (project !== state.boardProject || epoch !== state.epoch || version !== state.boardVersion) return;
  }
  resetBoardQuery();
  const cursor = older ? state.boardCursor : null;
  if (older && (cursor == null || state.boardLoadingMore || (!state.boardHistoryOpen && !state.boardAppliedQuery))) return;
  state.boardLoadingMore = older; state.boardLoading = true; state.boardPageError = ''; renderBoard();
  const task = (async () => {
    try {
      const query = state.boardAppliedQuery;
      const result = await api('/board?project=' + encodeURIComponent(project) + '&limit=10&history=' + (state.boardHistoryOpen || query ? '1' : '0') + (query ? '&q=' + encodeURIComponent(query) : '') + (cursor == null ? '' : '&cursor=' + encodeURIComponent(cursor)));
      if (project !== state.boardProject || epoch !== state.epoch || version !== state.boardVersion) return;
      state.boardSearching = state.boardQuery.trim() !== state.boardAppliedQuery; mergeBoardPage(result, older); renderBoard();
      loadBranches(project);
    } catch (error) {
      if (project !== state.boardProject || epoch !== state.epoch || version !== state.boardVersion) return;
      state.boardSearching = false;
      state.boardPageError = (error.status === 404 ? 'The board is not available on this controller version.' : error.message) + (state.cards.length ? ' Loaded cards are still available.' : '');
      renderBoard();
    }
  })();
  state.boardRefresh = task;
  try { await task; } finally {
    if (state.boardRefresh === task) state.boardRefresh = null;
    if (project === state.boardProject && epoch === state.epoch && version === state.boardVersion) { state.boardLoadingMore = false; state.boardLoading = false; renderBoard(); }
  }
}
async function moveCard(id, lane) {
  if (state.moving.has(id) || !state.online) return;
  state.moving.add(id); renderBoard();
  try {
    const result = await api('/cards/' + encodeURIComponent(id) + '/move', { method: 'POST', body: { lane } });
    state.cards = state.cards.map((card) => card.id === id ? result.card || result : card);
    notice((result.card || result).requested_lane === 'done' ? 'Completion requested. The card stays in Review until all required completion evidence is verified.' : 'Card moved to ' + (lanes.find(([id]) => id === (result.card || result).lane)?.[1] || human((result.card || result).lane)) + '.', 'success');
    if (state.cardId === id) await refreshCard();
    if (state.view === 'board') await refreshBoard();
  } catch (error) { notice(error.message, 'error'); }
  finally { state.moving.delete(id); renderBoard(); if (state.card) renderCardContext(); }
}
function syncTaskBack() {
  const parent=state.card?.origin?.source==='brainstorm'?state.card.origin.draft_id:null;
  $('run-back').href=parent?'#brainstorm/'+encodeURIComponent(parent):'#board';
  $('run-back').textContent=parent?'← Plan':'← Board';
}
function renderCardContext() {
  const card = state.card; if (!card) return;
  $('card-retry').hidden=false;syncTaskBack();
  syncProjectContext(card.project);
  const ci=card.deleted_at||card.restore_paused?null:card.ci_recovery || (state.detail?.id===card.run_id?state.detail?.ci_recovery:null);if(changed('card-ci-recovery',[card.id,ci]))$('card-ci-recovery').replaceChildren(ciRecoveryStatus(ci,card.run_id));$('card-ci-recovery').hidden=!ciRecoveryLabel(ci);
  const recovery = card.deleted_at||card.restore_paused?null:visibleRecovery(card, card.recovery || (state.detail?.id === card.run_id ? state.detail?.recovery : null));
  if (changed('card-recovery', [card.id, card.run_id, recovery, card.managed_externally])) $('card-recovery').replaceChildren(!card.managed_externally ? recoveryStatus(recovery, card.run_id) : document.createTextNode('')); $('card-recovery').hidden = !!card.managed_externally || !recoveryLabel(recovery);
  $('card-retry').replaceChildren(['failed','blocked'].includes(card.status) ? retryControl(card.run_id, card.retry, null, recovery) : document.createTextNode(''));
  $('task-options').hidden=false; $('card-context').hidden = false; $('page-title').textContent = card.title; $('page-title').title = card.title;
  $('workspace-label').textContent = findProject(card.project)?.name || card.project; $('page-context').textContent = lanes.find(([id]) => id === card.lane)?.[1] || human(card.lane);
  laneOptions($('card-lane-move'), card);
  $('card-mode').checked = !!card.autopilot;
  $('card-ci-policy').hidden=!!card.managed_externally||!!card.deleted_at||!!card.restore_paused;$('selected-card-ci').checked=card.ci_autofix ?? ciDefault(findProject(card.project));$('selected-card-ci').disabled=!state.online||!!card.deleted_at||state.ciUpdating.has(card.id);
  $('edit-card').disabled = !!card.deleted_at || !!card.restore_paused || !!card.managed_externally || !!card.active_jobs?.length || card.lane === 'done';
  $('card-mode').disabled = !!card.deleted_at || !!card.restore_paused || !!card.managed_externally || !state.online || card.lane === 'done';
  $('delete-card').textContent=card.deleted_at?'Restore':lifecycleLabel(card);$('delete-card').disabled=!state.online||state.lifecycleBusy.has(card.id);$('delete-run-task').hidden=!!card.deleted_at;
  $('edit-card').title = card.lane === 'done' ? 'Create a follow-up task for completed work.' : card.active_jobs?.length ? 'Task fields can be edited after the current stage finishes.' : 'Edit task details';
  const transitionReason = card.deleted_at ? card.deletion?.status==='cancellation_requested'?'This task is in Trash. Active workers have been asked to stop; their final outcome remains recorded here.':'This task is in Trash. Restore it before starting more work.' : card.restore_paused ? 'Restored paused. Restart with a new Plan creates a manual run; the previous run and evidence stay recorded.' : card.dependency_blocked_reason || card.transition_blocked?.plan || card.transition_blocked?.done;
  $('card-transition-note').textContent = transitionReason || '';
  $('card-transition-note').hidden = !transitionReason;
  $('card-assignment').textContent = card.managed_externally ? [isHistory(card) ? 'Session history' : 'External session', harnessName(card.origin?.provider || card.origin?.tool || card.assignee?.harness), card.origin?.machine].filter(Boolean).join(' · ') : [harnessName(card.assignee?.harness), card.assignee?.worker_id || 'Automatic machine', card.source_context?.branch ? 'Source: ' + card.source_context.branch + ' (frozen)' : '', card.completion_action === 'verify' ? 'Verification only' : '', card.target_branch ? 'Target branch: ' + card.target_branch : 'No merge target selected', card.autopilot ? 'Automatic progression' : 'Manual stages', card.started_at ? 'Agent started ' + when(card.started_at, true) : card.dispatch_at ? 'Worker dispatched ' + when(card.dispatch_at, true) : ''].filter(Boolean).join(' · ');
  if(card.deleted_at||card.restore_paused)$('chat-controls').hidden=true;
  if (state.detail && state.detail.id === card.run_id) renderCompletion(state.detail);
}
async function selectCard(id) {
  destroyFeed();$('run-origin').hidden=true;
  saveDraft(); state.cardId = id; state.card = null; state.selected = null; state.detail = null; setView('runs');
  $('artifact-panel').hidden = true;
  $('page-title').textContent = 'Loading card…'; $('intake').hidden = true; $('conversation').hidden = false; $('chat-controls').hidden = true;
  $('messages').replaceChildren(el('p', 'loading', 'Loading card…')); $('execution-panel').hidden = true; $('card-context').hidden = true;
  if (state.token || state.authenticated) await refreshCard();
}
async function refreshCard() {
  const id = state.cardId, epoch = state.epoch, version=state.lifecycleVersion; if (!id) return;
  try {
    const result = await api('/cards/' + encodeURIComponent(id));
    if (id !== state.cardId || epoch !== state.epoch || version!==state.lifecycleVersion) return;
    const card = result.card || result; state.card = card;
    state.lifecycleKeys.delete((card.deleted_at?'delete:':'restore:')+card.id);
    if (isBrainstorm(card)) { location.hash = '#brainstorm/' + encodeURIComponent(card.draft_id || card.id); return; }
    $('history-context').hidden = !isHistory(card);
    if (isHistory(card)) {
      $('conversation').hidden = false;$('run-status').replaceWith(Object.assign(el('span','history-status','History · unverified'),{id:'run-status'}));$('run-details-link').hidden=true;$('sheet-pipeline').hidden=true; $('run-overview').hidden = true; $('execution-panel').hidden = true; $('chat-controls').hidden = true; $('run-summary').hidden = true; $('project-context').hidden = true;
      ensureFeed('run','card:'+card.id).beforeUpdate();$('run-origin').hidden=true;renderHistoryContext(card.origin, card); renderCardContext();$('messages').replaceChildren();$('run-plan').hidden=true;$('run-progress').hidden=true;$('completion-receipt').hidden=true;$('run-plan-link').hidden=true;$('run-progress-link').hidden=true;finishFeed('run','card:'+card.id,[card.origin,card.followup]);return;
    }
    $('conversation').hidden = false;
    if (card.run_id && card.run_id !== state.selected) await selectRun(card.run_id);
    if (!card.run_id) {
      $('run-details-link').hidden=false;$('sheet-pipeline').hidden=true;
      ensureFeed('run','card:'+card.id).beforeUpdate();
      $('run-origin').hidden=true;$('run-plan').hidden=true;$('run-progress').hidden=true;$('run-plan-link').hidden=true;$('run-progress-link').hidden=true;
      $('run-overview').hidden = true; $('execution-panel').hidden = true; $('chat-controls').hidden = true; $('run-summary').hidden = true;
      $('run-status').replaceWith(Object.assign(card.managed_externally ? el('span', 'badge', cardState(card)[1]) : badge(card.status || card.lane), { id: 'run-status' }));
      if (changed('card-description', [id, card.description, card.external_progress, card.external_status, card.followup, state.online])) {
        const content = [message('user', card.description, card.created_at)];
        if (card.managed_externally) {
          const origin = card.origin || {};
          content.push(el('p', 'external-session-note', ['External session', origin.tool, origin.machine, origin.thread_id, origin.task_id].filter(Boolean).join(' · ')));
          if (card.external_progress) content.push(message('system', card.external_progress, card.external_reported_at));
          content.push(el('p', 'field-note', card.status === 'externally_reported' ? 'Reported complete by the originating session. Kordlet has not verified, merged or deployed this work.' : 'Progress is synchronized from Agent Hub. Continue or steer this work in its originating session.'));
        }
        if (card.managed_externally && card.followup?.mode === 'recorded_context') {
          const ask = el('button', 'button primary', 'Ask about this session'); ask.type = 'button'; ask.disabled = !state.online || !card.followup.available || !card.followup.run_id;
          ask.addEventListener('click', () => { if (card.followup.available && card.followup.run_id) navigateRun(card.followup.run_id); }); content.push(ask);
          if (!card.followup.available) content.push(el('p', 'field-note', card.followup.reason || 'Context-only follow-ups are not available yet.'));
        }
        $('messages').replaceChildren(...content);
      }
      $('project-context').hidden = false; renderProjectFacts(findProject(card.project));
    }
    renderCardContext();if(!card.run_id)finishFeed('run','card:'+card.id,[card.description,card.status,card.recovery,card.external_progress]);
  } catch (error) { if (epoch === state.epoch) notice(error.message, 'error'); }
}
function renderCardWorkers() {
  const selected = $('card-worker').value;
  const option = el('option', '', 'Automatic'); option.value = ''; $('card-worker').replaceChildren(option);
  const harness = $('brain').value, project = $('project').value;
  for (const worker of state.snapshot?.workers || []) {
    if (!worker.projects?.includes(project) || !worker.harnesses?.includes(harness)) continue;
    const item = el('option', '', (worker.machine || worker.id) + (worker.online ? '' : ' · offline')); item.value = worker.id; $('card-worker').append(item);
  }
  if ([...$('card-worker').options].some((item) => item.value === selected)) $('card-worker').value = selected;
}
async function loadBranches(project, force = false) {
  if (!project) return;
  const cached = state.branches.get(project);
  if (!force && cached && Date.now() - cached.at < 60000) { if ($('project').value === project) renderBranches(cached); return cached; }
  if (cached?.loading) return;
  state.branches.set(project, { ...(cached || {}), loading: true, at: 0 });
  try {
    const result = await api('/projects/' + encodeURIComponent(project) + '/branches');
    const data = { ...result, at: Date.now(), loading: false }; state.branches.set(project, data);
    if ($('project').value === project) renderBranches(data); return data;
  } catch (error) {
    const data = { available: false, branches: [], reason: error.message, at: Date.now(), loading: false }; state.branches.set(project, data);
    if ($('project').value === project) renderBranches(data); return data;
  }
}
function renderBranches(data) {
  const previous = state.editCard?.target_branch || $('card-branch').value;
  const placeholder = el('option', '', data.available ? 'Not selected' : selectedProject()?.github_repo ? 'Connect repository access' : 'No repository connected'); placeholder.value = '';
  $('card-branch').replaceChildren(placeholder);
  for (const branch of data.branches || []) { const option = el('option', '', branch.name + (branch.protected ? ' · protected' : '')); option.value = branch.name; $('card-branch').append(option); }
  const defaultBranch = data.default_branch || data.branches?.find((branch) => branch.is_default)?.name;
  const target = previous || defaultBranch;
  if (target && [...$('card-branch').options].some((option) => option.value === target)) $('card-branch').value = target;
  $('card-branch').disabled = !data.available;
  $('branch-note').textContent = !data.available ? (data.reason || 'Connect a GitHub repository through Add project to list its actual branches.') : selectedProject()?.completion_action === 'verify' ? 'Optional for verification-only work. The repository default is used when no branch is selected.' : 'Done follows this project’s configured merge and deployment policy.';
}
async function openBrief(card = null) {
  state.editCard = card;
  $('card-editor-heading').textContent = card ? 'Edit card' : 'Task options';
  $('brief-title').textContent = card ? card.title : 'New card';
  $('card-form-error').textContent = '';
  $('project').disabled = !!card;
  $('card-title').readOnly = !!card?.run_id; $('idea').readOnly = !!card?.run_id;
  $('card-branch').value = '';
  $('card-title').value = card?.title || short($('quick-task').value, 180);
  $('idea').value = card?.description || $('quick-task').value;
  $('brief-count').textContent = $('idea').value.length.toLocaleString() + ' characters';
  $('card-autopilot').checked = card ? !!card.autopilot : true;
  $('card-ci-autofix').checked=card?.ci_autofix ?? ciDefault(findProject(card?.project || state.boardProject));delete $('card-ci-autofix').dataset.changed;
  $('submit-idea').firstChild.textContent = card ? 'Save changes ' : 'Create card ';
  $('project').value = card?.project || state.boardProject;
  renderBrain(true);
  if (card?.assignee?.harness) $('brain').value = card.assignee.harness;
  renderCardWorkers(); $('card-worker').value = card?.assignee?.worker_id || '';
  $('brief-sheet').append($('intake')); $('intake').hidden = false; $('brief-sheet').showModal();
  $('card-title').focus(); syncControls(); await loadBranches($('project').value);
}
async function sendMessage(text, fromComposer = false, kind = fromComposer ? followupKind() : isHistory(state.detail) ? 'question' : 'auto') {
  const id = state.selected;
  if (!id || !text.trim() || state.sending || !state.online) return;
  if (kind === 'task' && state.detail?.followup_actions?.task?.available !== true || kind === 'merge' && state.detail?.followup_actions?.merge?.available !== true) return;
  const originalDraft = $('message').value;
  const epoch = state.epoch;
  state.sending = true; state.sendingRun=id;feedController?.followLatest(); syncControls();
  try {
    const signature = JSON.stringify([id, kind, text.trim()]);
    if (!state.messageKeys.has(signature)) state.messageKeys.set(signature, uuid());
    const result = await api('/runs/' + encodeURIComponent(id) + '/messages', { method: 'POST', body: { text: text.trim(), kind, idempotency_key: state.messageKeys.get(signature) } });
    if (state.epoch !== epoch) return;
    if (!result.message || ['task','merge'].includes(kind) && result.message.action?.kind !== kind) throw new Error('The controller did not confirm this follow-up request.');
    state.messageKeys.delete(signature);
    if (fromComposer) {
      if (state.drafts.get(id) === originalDraft) state.drafts.delete(id);
      if (state.selected === id && $('message').value === originalDraft) { $('message').value = ''; state.drafts.delete(id); }
    }
    const action = result.message?.action || result.action;
    notice(action ? action.reason || (action.kind === 'merge' ? 'Merge request recorded. Follow its linked task for the actual outcome.' : 'Follow-up task recorded. Open the linked task to follow its progress.') : result.dispatch?.message || (result.job ? 'Question saved. Its answer and status will appear here.' : 'Message recorded.'), action?.status === 'blocked' || result.job?.status === 'blocked' ? '' : 'success');
    await refreshAfterMutation();
  } catch (error) { if (state.epoch === epoch) notice(error.message + ' Your draft and request identity are kept; retrying will not duplicate this request.', 'error'); }
  finally { state.sending = false;state.sendingRun=null; syncControls(); }
}

function projectWorkerChoices(project) {
  const choices = new Map((state.snapshot?.workers || []).map((worker) => [worker.id, worker]));
  for (const node of state.nodes || []) if (!choices.has(node.id)) choices.set(node.id, node);
  for (const id of project?.selected_workers || []) if (!choices.has(id)) choices.set(id, { id, online: false });
  const selected = new Set(project?.selected_workers || [...choices.values()].filter((worker) => worker.online && worker.enabled !== false).map((worker) => worker.id));
  $('project-workers').replaceChildren(...[...choices.values()].map((worker) => {
    const label = el('label'), input = document.createElement('input'); input.type = 'checkbox'; input.value = worker.id;
    input.checked = selected.has(worker.id); input.disabled = worker.revoked === true;
    label.append(input, el('span', '', (worker.machine || worker.id) + (worker.online ? '' : ' · offline'))); return label;
  }));
  if (!choices.size) $('project-workers').append(el('p', 'field-note', 'Add a machine under Machines & usage, then select it here.'));
}
function openProjectEditor(project = null) {
  const editing = project?.managed ? project : null;
  state.projectEditing = editing;
  const form = $('project-form'); form.reset(); delete form.dataset.signature; delete form.dataset.submission;
  delete $('project-name').dataset.edited; delete $('project-check').dataset.edited;
  state.projectPreviewEpoch += 1;
  $('project-editor-title').textContent = editing ? 'Edit project' : 'Add project';
  $('save-project').textContent = editing ? 'Save project' : 'Add project';
  $('project-repository').value = editing?.github_repo ? 'https://github.com/' + editing.github_repo : '';
  $('project-repository').readOnly = !!editing;
  $('project-name').value = editing?.name || '';
  $('project-lead').value = editing?.planner_harness || 'codex';
  $('project-check').value = editing?.test_command || '';
  const publication = editing?.publication?.mode || (editing ? editing.completion_action === 'verify' ? 'verify' : 'manual_merge' : 'auto_merge');
  $('project-publication').querySelector('option[value=manual_merge]')?.remove();
  if (publication === 'manual_merge') { const option = el('option', '', 'Manual merge · current policy'); option.value = 'manual_merge'; $('project-publication').append(option); }
  $('project-publication').value = publication; $('project-publication').dataset.initial = publication; renderPublicationNote();
  $('project-preview').textContent = project?.history_only || project?.catalog ? 'History is ready for this project. Connect its GitHub repository and verification checks before starting new work. Saving To do cards does not start agents.' : editing ? [editing.github_repo, editing.default_branch ? 'Default branch: ' + editing.default_branch : '', editing.readiness?.message].filter(Boolean).join(' · ') : project ? 'This entry is a retained system test. Connect your repository to create a working project.' : 'Connect a repository using your machines’ existing GitHub access.';
  $('project-editor-error').textContent = '';
  projectWorkerChoices(editing);
  $('project-editor').showModal();
  (editing ? $('project-name') : $('project-repository')).focus();
}
function renderPublicationNote() {
  const mode = $('project-publication').value, current = state.projectEditing?.publication;
  $('project-publication-note').textContent = current?.mode === mode && current.status === 'needs_worker' && current.reason ? current.reason : mode === 'auto_merge' ? 'Merge into each task’s chosen branch after trusted tests and independent review. Requires an enrolled publishing worker and normal branch protections.' : mode === 'manual_merge' ? 'Keep the existing manual merge policy. Saving other settings does not change it.' : 'Stop after trusted tests and independent review. New tasks will not request a merge or deployment.';
}
async function previewProject() {
  if (state.projectEditing || !$('project-repository').value.trim()) return;
  const epoch = ++state.projectPreviewEpoch, repository = $('project-repository').value.trim();
  $('project-preview').textContent = 'Reading repository details…';
  try {
    const result = await api('/projects/preview', { method:'POST', body:{ github_repo:repository } });
    if (epoch !== state.projectPreviewEpoch || !$('project-editor').open) return;
    if (!$('project-form').dataset.submission && !state.projectSaving) {
      if (!$('project-name').value && !$('project-name').dataset.edited) $('project-name').value = result.name || '';
      if (!$('project-check').value && !$('project-check').dataset.edited && result.suggested_test_command) $('project-check').value = result.suggested_test_command;
    }
    $('project-preview').textContent = result.available ? result.github_repo + ' · Default: ' + result.default_branch + ' · ' + (result.branches || []).length + ' branches' : result.reason || 'Repository details are not available yet.';
  } catch (error) { if (epoch === state.projectPreviewEpoch) $('project-preview').textContent = error.message; }
}
async function saveProject(event) {
  event.preventDefault(); if (state.projectSaving || !state.online) return;
  const epoch = state.epoch; state.projectPreviewEpoch += 1;
  const form = $('project-form');
  const body = { name:$('project-name').value.trim(), planner_harness:$('project-lead').value, test_command:$('project-check').value.trim(), worker_ids:[...$('project-workers').querySelectorAll('input:checked')].map((input) => input.value) };
  if (!state.projectEditing || $('project-publication').value !== $('project-publication').dataset.initial) body.publication = {mode:$('project-publication').value};
  if (!state.projectEditing) body.github_repo = $('project-repository').value.trim();
  if (!body.name) delete body.name;
  const signature = JSON.stringify(body);
  if (form.dataset.signature !== signature) { form.dataset.signature = signature; form.dataset.submission = JSON.stringify({ ...body, idempotency_key:crypto.randomUUID() }); }
  state.projectSaving = true; $('save-project').disabled = true; $('project-editor-error').textContent = '';
  try {
    const result = await api(state.projectEditing ? '/projects/' + encodeURIComponent(state.projectEditing.id) : '/projects', { method:'POST', body:JSON.parse(form.dataset.submission) });
    if (epoch !== state.epoch) return;
    const project = result.project;
    state.boardProject = project.id; session.set('kordlet.project', project.id);
    state.fingerprints.delete('projects'); state.fingerprints.delete('board'); state.branches.delete(project.id);
    delete form.dataset.signature; delete form.dataset.submission;
    $('project-editor').close(); location.hash = '#board';
    await refreshAfterMutation(); showBoard();
    notice(project.readiness?.status === 'ready' ? 'Project saved. Ready for a task.' : 'Project saved. ' + (project.readiness?.message || 'Connecting machines…'), 'success');
  } catch (error) { $('project-editor-error').textContent = error.message + ' Your settings are kept. Retrying the same request will not create a duplicate.'; }
  finally { state.projectSaving = false; $('save-project').disabled = false; }
}
function renderNodes(nodes) {
  state.nodes = nodes;
  $('node-count').textContent = String(nodes.length);
  if (!changed('nodes', [nodes, state.online, state.executionSettings, [...state.nodePermissions]])) return;
  const focusedMode = $('nodes').contains(document.activeElement) ? document.activeElement.getAttribute('aria-label') : null;
  const content = [];
  for (const node of nodes) {
    const row = el('article', 'node-row');
    const heading = el('div', 'node-heading'); heading.append(el('strong', '', node.machine || node.id), badge(node.status || 'registered'));
    row.append(heading, el('div', 'node-id', node.id));
    row.append(el('p', '', [node.harnesses?.map(harnessName).join(' + ') || 'Worker has not reported agents', node.projects?.map((id) => findProject(id)?.name || id).join(', ') || 'No projects'].join(' · ')));
    row.append(el('p', '', node.last_seen ? 'Last heartbeat ' + when(node.last_seen, true) : 'Waiting for the worker’s first heartbeat.'));
    if (node.status !== 'revoked') {
      row.append(nodePermissionControls(node));
      const actions = el('div', 'node-actions');
      const enabled = node.status === 'enabled' || node.enabled === true;
      const toggle = el('button', 'button quiet', enabled ? 'Stop new work' : 'Allow work'); toggle.type = 'button'; toggle.disabled = !state.online;
      toggle.addEventListener('click', () => mutateNode(node, !enabled, toggle));
      actions.append(toggle);
      if (!Number(node.active_jobs || 0)) {
        const remove = el('button', 'text-button danger', 'Remove'); remove.type = 'button'; remove.disabled = !state.online;
        remove.title = 'Revoke this idle worker’s credential. Run history remains recorded.';
        remove.setAttribute('aria-label', 'Remove ' + (node.machine || node.id));
        remove.addEventListener('click', () => mutateNode(node, null, remove)); actions.append(remove);
      } else actions.append(el('small', '', `${node.active_jobs} active job${node.active_jobs === 1 ? '' : 's'}`));
      row.append(actions);
    }
    content.push(row);
  }
  if (!content.length) content.push(el('p', 'empty', 'No machines are enrolled. Add a machine to create its private enrollment credential.'));
  replacePreserving($('nodes'), content);
  if (focusedMode) [...$('nodes').querySelectorAll('select')].find((input) => input.getAttribute('aria-label') === focusedMode)?.focus({ preventScroll: true });
}
const permissionOptions = { codex: [['full_access', 'Full access'], ['workspace_write', 'Workspace write'], ['read_only', 'Read only']], claude: [['bypass_permissions', 'Bypass permissions'], ['accept_edits', 'Accept edits'], ['default', 'Standard permissions']] };
function profileFields(profiles, options, inherit, busy, scope, onChange) {
  const fields = el('div', 'profile-fields');
  for (const provider of ['codex', 'claude']) {
    const profile = profiles[provider] ||= {}, name = harnessName(provider), group = el('fieldset', 'profile-provider'); group.append(el('legend', '', name));
    const set = (field, value) => { if (value === undefined) delete profile[field]; else profile[field] = value; onChange(); };
    const selectField = (caption, suffix) => { const label = el('label', '', caption), select = el('select'); select.setAttribute('aria-label', name + ' ' + suffix + scope); select.disabled = busy; label.append(select); group.append(label); return select; };
    const option = (select, value, text) => { const item = el('option', '', text); item.value = value; select.append(item); };
    const mode = selectField('Permissions', 'permissions'); if (inherit) option(mode, 'inherit', 'Inherit workspace'); for (const [value, label] of permissionOptions[provider]) option(mode, value, label);
    mode.value = profile.permission_mode ?? 'inherit'; mode.addEventListener('change', () => set('permission_mode', mode.value === 'inherit' ? undefined : mode.value));
    const model = selectField('Model', 'model policy'), models = (options?.[provider]?.models || []).map((item) => typeof item === 'string' ? { id: item, name: item } : item).filter((item) => typeof item.id === 'string' && item.visibility !== 'hide');
    if (inherit) option(model, 'inherit', 'Inherit workspace'); option(model, 'default', 'Existing worker default'); for (const item of models) option(model, 'model:' + item.id, item.name || item.label || item.id); option(model, 'custom', 'Custom model ID');
    model.value = !Object.hasOwn(profile, 'model') && inherit ? 'inherit' : profile.model == null ? 'default' : models.some((item) => item.id === profile.model) ? 'model:' + profile.model : 'custom';
    const custom = el('input'); custom.type = 'text'; custom.maxLength = 120; custom.autocomplete = 'off'; custom.spellcheck = false; custom.setAttribute('aria-label', name + ' custom model ID' + scope); custom.placeholder = 'Enter model ID'; custom.value = profile.model || ''; custom.disabled = busy;
    const customVisibility = () => { custom.hidden = model.value !== 'custom'; custom.required = model.value === 'custom'; }; customVisibility(); group.append(custom);
    model.addEventListener('change', () => { set('model', model.value === 'inherit' ? undefined : model.value === 'default' ? null : model.value === 'custom' ? custom.value.trim() : model.value.slice(6)); customVisibility(); refreshEfforts(); if (!custom.hidden) custom.focus(); });
    custom.addEventListener('input', () => { set('model', custom.value.trim()); refreshEfforts(); });
    if (!models.length) group.append(el('small', '', 'No model catalog reported. Custom IDs are optional.'));
    const effort = selectField('Reasoning effort', 'reasoning');
    const refreshEfforts = () => {
      effort.replaceChildren(); if (inherit) option(effort, 'inherit', 'Inherit workspace'); option(effort, 'default', 'Provider default');
      const efforts = models.find((item) => item.id === profile.model)?.reasoning_efforts || options?.[provider]?.reasoning_efforts || (provider === 'codex' ? ['low', 'medium', 'high', 'xhigh'] : ['low', 'medium', 'high', 'max']); for (const value of efforts) option(effort, value, value);
      if (profile.reasoning_effort && !efforts.includes(profile.reasoning_effort)) option(effort, profile.reasoning_effort, profile.reasoning_effort + ' (saved)');
      effort.value = !Object.hasOwn(profile, 'reasoning_effort') && inherit ? 'inherit' : profile.reasoning_effort ?? 'default';
    };
    refreshEfforts(); effort.addEventListener('change', () => set('reasoning_effort', effort.value === 'inherit' ? undefined : effort.value === 'default' ? null : effort.value));
    fields.append(group);
  }
  return fields;
}
function rawProfiles(node) { return { codex: { ...node.execution_profiles?.codex }, claude: { ...node.execution_profiles?.claude } }; }
function nodePermissionControls(node) {
  let draft = state.nodePermissions.get(node.id);
  const inherited = !Object.values(node.execution_profiles || {}).some((profile) => profile && Object.keys(profile).length);
  if (!draft) { draft = { profiles: rawProfiles(node), inherit: inherited, dirty: false, busy: false, error: '', saved: '', key: null, signature: null }; state.nodePermissions.set(node.id, draft); }
  if (!draft.dirty && !draft.busy) { draft.profiles = rawProfiles(node); draft.inherit = inherited; }
  const details = el('details', 'worker-settings'); details.dataset.key = 'permissions-' + node.id;
  details.append(el('summary', '', inherited ? 'Agent settings · workspace defaults' : 'Agent settings · customized'));
  const form = el('form', 'permission-form'), inheritLabel = el('label', 'inherit-settings'), checkbox = el('input'); checkbox.type = 'checkbox'; checkbox.checked = draft.inherit; checkbox.disabled = draft.busy; checkbox.setAttribute('aria-label', 'Use workspace defaults on ' + (node.machine || node.id)); inheritLabel.append(checkbox, document.createTextNode('Use workspace defaults'));
  const status = el('p', 'permission-status', draft.error || draft.saved || permissionModeStatus(node)); status.setAttribute('role', 'status'); if (draft.error) status.classList.add('permission-error');
  const changedDraft = () => { draft.dirty = true; draft.saved = ''; draft.error = ''; status.textContent = 'Unsaved settings · applies to the next job.'; status.classList.remove('permission-error'); };
  const fields = profileFields(draft.profiles, state.executionSettings?.options, true, draft.busy || !state.online, ' on ' + (node.machine || node.id), changedDraft); fields.hidden = draft.inherit; if (draft.inherit) for (const input of fields.querySelectorAll('input,select')) input.disabled = true;
  checkbox.addEventListener('change', () => { draft.inherit = checkbox.checked; fields.hidden = draft.inherit; for (const input of fields.querySelectorAll('input,select')) input.disabled = draft.inherit || draft.busy || !state.online; for (const input of fields.querySelectorAll('input')) input.required = !draft.inherit && !input.hidden; changedDraft(); });
  const save = el('button', 'button quiet', draft.busy ? 'Saving settings…' : 'Save worker settings'); save.type = 'submit'; save.disabled = !state.online || draft.busy;
  form.append(inheritLabel, fields, el('p', 'permission-note', 'Permission changes apply to implementation jobs. Planning and review stay read-only; private history stays tool-free. Active jobs are unchanged.'), save, status); details.append(form);
  form.addEventListener('submit', async (event) => {
    event.preventDefault(); if (draft.busy || !state.online) return;
    const modes = {}, profiles = {};
    for (const provider of ['codex', 'claude']) { const raw = draft.profiles[provider]; modes[provider] = draft.inherit ? null : raw.permission_mode ?? null; const selected = {}; for (const key of ['model', 'reasoning_effort']) if (!draft.inherit && Object.hasOwn(raw, key)) selected[key] = raw[key]; profiles[provider] = Object.keys(selected).length ? selected : null; }
    const signature = JSON.stringify({ modes, profiles }), epoch = state.epoch;
    if (draft.signature !== signature) { draft.signature = signature; draft.key = uuid(); }
    const body = { modes, profiles, idempotency_key: draft.key }; draft.busy = true; draft.error = ''; draft.saved = ''; state.fingerprints.delete('nodes'); renderNodes(state.nodes);
    try {
      const result = await api('/nodes/' + encodeURIComponent(node.id) + '/permissions', { method: 'POST', body }); if (state.epoch !== epoch) return;
      draft.dirty = false; draft.key = null; draft.signature = null; draft.saved = 'Saved for the next job. Active jobs are unchanged.';
      const updated = result.node || result; if (updated?.id === node.id) state.nodes = state.nodes.map((item) => item.id === node.id ? { ...item, ...updated } : item);
    } catch (error) { if (state.epoch === epoch) { draft.error = error.message + ' Settings are kept; retry uses the same request identity.'; draft.dirty = true; } }
    finally { if (state.epoch === epoch) { draft.busy = false; state.fingerprints.delete('nodes'); renderNodes(state.nodes); } }
  });
  return details;
}
function renderExecutionSettings(result) {
  state.executionSettings = result;
  let draft = state.executionDraft;
  if (!draft) draft = state.executionDraft = { defaults: structuredClone(result.defaults), dirty: false, busy: false, key: null, signature: null, error: '', saved: '' };
  if (!draft.dirty && !draft.busy && JSON.stringify(draft.defaults) !== JSON.stringify(result.defaults)) draft.defaults = structuredClone(result.defaults);
  if (!changed('execution-defaults', [result, draft, state.online])) return;
  const form = el('form', 'execution-settings-form'), status = el('p', 'permission-status', draft.error || draft.saved || 'Changes apply to new jobs. Active jobs keep their current settings.'); status.setAttribute('role', 'status'); if (draft.error) status.classList.add('permission-error');
  const fields = profileFields(draft.defaults, result.options, false, draft.busy || !state.online, ' workspace default', () => { draft.dirty = true; draft.error = ''; draft.saved = ''; status.textContent = 'Unsaved workspace defaults.'; status.classList.remove('permission-error'); });
  const save = el('button', 'button quiet', draft.busy ? 'Saving defaults…' : 'Save defaults'); save.type = 'submit'; save.disabled = draft.busy || !state.online;
  form.append(el('h3', '', 'Workspace agent defaults'), el('p', 'panel-footnote', 'Set permissions, model and reasoning once. Workers inherit these settings unless customized below. Historical questions may use the model and reasoning, while their tools stay isolated.'), fields, save, status);
  form.addEventListener('submit', async (event) => {
    event.preventDefault(); if (draft.busy || !state.online) return;
    const signature = JSON.stringify(draft.defaults), epoch = state.epoch;
    if (draft.signature !== signature) { draft.signature = signature; draft.key = uuid(); }
    const body = { defaults: structuredClone(draft.defaults), idempotency_key: draft.key }; draft.busy = true; draft.error = ''; state.fingerprints.delete('execution-defaults'); renderExecutionSettings(state.executionSettings);
    try { const saved = await api('/execution/defaults', { method: 'POST', body }); if (state.epoch !== epoch) return; draft.dirty = false; draft.key = null; draft.signature = null; draft.saved = 'Workspace defaults saved for new jobs. Active jobs are unchanged.'; state.executionSettings = saved.defaults ? saved : { ...state.executionSettings, defaults: body.defaults }; }
    catch (error) { if (state.epoch === epoch) { draft.dirty = true; draft.error = error.message + ' Settings are kept; retry uses the same request identity.'; } }
    finally { if (state.epoch === epoch) { draft.busy = false; state.fingerprints.delete('execution-defaults'); renderExecutionSettings(state.executionSettings); state.fingerprints.delete('nodes'); renderNodes(state.nodes); } }
  });
  $('execution-defaults').replaceChildren(form);
}
function permissionModeStatus(node) {
  const value = node.permission_mode_status;
  const status = typeof value === 'string' ? value : value?.status;
  if (status === 'effective') return 'Worker has applied the saved modes.';
  if (status === 'pending') return 'Saved modes are waiting for the worker.';
  if (value && typeof value === 'object') return ['codex', 'claude'].filter((key) => ['effective', 'pending'].includes(value[key])).map((key) => harnessName(key) + ': ' + value[key]).join(' · ') || 'Applies to the next coding job.';
  return 'Applies to the next coding job.';
}
async function mutateNode(node, enabled, button) {
  button.disabled = true;
  try {
    await api('/nodes/' + encodeURIComponent(node.id), enabled === null ? { method: 'DELETE' } : { method: 'POST', body: { enabled } });
    notice(enabled === null ? 'Enrollment revoked for ' + (node.machine || node.id) + '. Historical work remains recorded.' : enabled ? 'New work is allowed on ' + (node.machine || node.id) + '.' : (node.machine || node.id) + ' will stop accepting new work. Active jobs can finish.', 'success');
    state.fingerprints.delete('nodes');
    await refreshAfterMutation();
  } catch (error) { notice(error.message, 'error'); button.disabled = false; }
}
function number(value) { return typeof value === 'number' && Number.isFinite(value) ? value.toLocaleString() : 'Not reported'; }
function renderUsage(data) {
  const accounts = data.accounts || [];
  const content = [];
  for (const account of accounts) {
    const row = el('article', 'usage-row');
    row.append(el('strong', '', harnessName(account.provider) + (account.worker_id ? ' · ' + account.worker_id : '')));
    row.append(el('p', '', account.reason === 'login_required' ? 'Sign-in required' : account.availability === 'available' ? 'Limits reported' : 'Limits unavailable'));
    if (account.reason === 'login_required') {
      row.append(el('p', '', harnessName(account.provider) + ' needs to be signed in on ' + (account.worker_id || 'this worker') + '. This is the agent provider connection; your Kordlet sign-in is already active.'));
      if (account.provider === 'claude') row.append(el('code', '', 'claude auth login'));
    } else if (account.reason === 'no_supported_account_reader_configured') {
      row.append(el('p', '', 'Signed in; this CLI does not expose supported account limits. ' + harnessName(account.provider) + ' can still run tasks.'));
    } else if (account.reason) row.append(el('p', '', human(account.reason)));
    if (Array.isArray(account.limits)) {
      for (const limit of account.limits) {
        if (typeof limit.used_percent !== 'number' || !Number.isFinite(limit.used_percent)) continue;
        const block = el('div', 'usage-limit');
        const heading = el('div', 'usage-limit-heading');
        heading.append(el('span', '', limit.name || 'Reported window'), el('strong', '', `${limit.used_percent.toFixed(0)}% used`));
        const meter = document.createElement('meter');
        meter.min = 0; meter.max = 100; meter.value = limit.used_percent;
        meter.setAttribute('aria-label', (limit.name || 'Reported window') + ' used');
        block.append(heading, meter);
        if (limit.reset_at) block.append(el('small', '', 'Resets ' + when(limit.reset_at, true)));
        row.append(block);
      }
    }
    if (account.limits && Object.keys(account.limits).length) row.append(details(account.limits, 'Provider-reported limits', 'limits-' + account.provider + '-' + account.worker_id));
    const stale = account.observed_at && Date.now() - date(account.observed_at).getTime() > 3600000;
    row.append(el('small', '', account.observed_at ? 'Observed ' + when(account.observed_at, true) + (stale ? ' · older than one hour' : '') : 'No provider observation recorded'));
    content.push(row);
  }
  if (!content.length) content.push(el('p', 'empty', 'No account observations yet. Provider limits will appear when a worker can report them.'));
  if (changed('usage-accounts', accounts)) replacePreserving($('usage-accounts'), content);
  const totals = data.totals || [];
  if (changed('usage-totals', totals)) {
    const rows = totals.map((total) => {
      const row = el('div', 'usage-total');
      const observed = total.observed_jobs;
      const usage = [`${number(total.jobs)} jobs`, observed === 0 ? 'Token usage not reported' : `${number(total.input_tokens)} input · ${number(total.output_tokens)} output tokens`];
      if (typeof observed === 'number' && observed > 0) usage.push(`reported for ${observed} of ${total.jobs} jobs`);
      if (typeof total.cost_usd === 'number') usage.push('$' + total.cost_usd.toFixed(4) + ' reported cost');
      row.append(el('strong', '', harnessName(total.harness)), el('span', '', usage.join(' / '))); return row;
    });
    $('usage-totals').replaceChildren(...(rows.length ? rows : [el('p', 'empty', 'No job usage has been recorded.')]));
  }
}
async function refreshManagement() {
  if ((!state.token && !state.authenticated) || state.view !== 'machines') return;
  if (state.managementRefresh) return state.managementRefresh;
  const epoch = state.epoch;
  const task = (async () => {
    const results = await Promise.allSettled([api('/nodes'), api('/usage'), api('/execution/defaults')]);
    if (epoch !== state.epoch) return;
    if (results[2].status === 'fulfilled') renderExecutionSettings(results[2].value);
    else { state.fingerprints.delete('execution-defaults'); $('execution-defaults').replaceChildren(el('p', 'nodes-error', results[2].reason.status === 404 ? 'Workspace agent defaults are not available on this controller version.' : results[2].reason.message)); }
    if (results[0].status === 'fulfilled') renderNodes(results[0].value.nodes || []);
    else { state.fingerprints.delete('nodes'); $('nodes').replaceChildren(el('p', 'nodes-error', results[0].reason.status === 404 ? 'Machine management is not available on this controller version.' : results[0].reason.message)); }
    if (results[1].status === 'fulfilled') renderUsage(results[1].value);
    else { state.fingerprints.delete('usage-accounts'); state.fingerprints.delete('usage-totals'); $('usage-accounts').replaceChildren(el('p', 'nodes-error', results[1].reason.status === 404 ? 'Account observations are not available on this controller version.' : results[1].reason.message)); $('usage-totals').replaceChildren(el('p', 'empty', 'Usage could not be loaded.')); }
  })();
  state.managementRefresh = task;
  try { await task; } finally { if (state.managementRefresh === task) state.managementRefresh = null; }
}

function passkeysAvailable() {
  return window.isSecureContext && typeof window.PublicKeyCredential !== 'undefined' && !!navigator.credentials;
}
function suggestedPasskeyName() {
  const platform = navigator.platform || navigator.userAgent;
  if (/iPhone|iPad/.test(platform)) return 'My phone';
  if (/Mac/.test(platform)) return 'My Mac';
  if (/Win/.test(platform)) return 'My Windows device';
  return 'My device';
}
function decodeBase64url(value) {
  const base64 = value.replace(/-/g, '+').replace(/_/g, '/');
  return Uint8Array.from(atob(base64 + '='.repeat((4 - base64.length % 4) % 4)), (character) => character.charCodeAt(0)).buffer;
}
function encodeBase64url(value) {
  let binary = '';
  for (const byte of new Uint8Array(value)) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}
function credentialOptions(options, registration) {
  const parser = registration ? PublicKeyCredential.parseCreationOptionsFromJSON : PublicKeyCredential.parseRequestOptionsFromJSON;
  if (typeof parser === 'function') return parser.call(PublicKeyCredential, options);
  const result = { ...options, challenge: decodeBase64url(options.challenge) };
  if (registration) result.user = { ...options.user, id: decodeBase64url(options.user.id) };
  for (const field of ['allowCredentials', 'excludeCredentials']) {
    if (options[field]) result[field] = options[field].map((credential) => ({ ...credential, id: decodeBase64url(credential.id) }));
  }
  return result;
}
function credentialJSON(credential) {
  if (typeof credential.toJSON === 'function') return credential.toJSON();
  const result = { id: credential.id, rawId: encodeBase64url(credential.rawId), type: credential.type,
    authenticatorAttachment: credential.authenticatorAttachment,
    clientExtensionResults: credential.getClientExtensionResults(), response: {} };
  for (const key of ['clientDataJSON', 'attestationObject', 'authenticatorData', 'signature', 'userHandle']) {
    const value = credential.response[key];
    if (value) result.response[key] = encodeBase64url(value);
    else if (key === 'userHandle' && 'userHandle' in credential.response) result.response[key] = null;
  }
  if (typeof credential.response.getTransports === 'function') result.response.transports = credential.response.getTransports();
  return result;
}
function passkeyError(error) {
  if (error.name === 'AbortError') return 'The passkey request was cancelled.';
  if (error.name === 'NotAllowedError') return 'The passkey request was cancelled or could not be verified. You can try again.';
  if (error.name === 'InvalidStateError') return 'This passkey is already registered. Use another authenticator, or sign in with it.';
  if (error.name === 'SecurityError') return 'Passkeys cannot be used at this address. Open the controller’s configured HTTPS address or localhost.';
  return error.message || 'The passkey request could not be completed.';
}
function renderAuthOptions() {
  const enabled = state.authStatus?.passkeys_enabled;
  const registered = !!state.authStatus?.passkeys_registered;
  const supported = passkeysAvailable();
  $('passkey-login').disabled = state.signingIn || !enabled || !registered || !supported;
  $('passkey-status').textContent = !state.authStatus ? 'Checking sign-in options…' : !supported ? 'Passkeys need a supported browser on HTTPS or localhost.' : !enabled ? 'Passkey sign-in is not configured for this controller address yet.' : !registered ? 'No passkeys yet. Open first-time setup below to add one.' : 'Fingerprint, face recognition, device PIN, or security key.';
  $('connect').firstChild.textContent = enabled && supported ? 'Set up a passkey ' : 'Connect for setup ';
  $('bootstrap-description').textContent = enabled && supported ? 'Use the controller setup token once to register your first passkey. Future sign-ins use your passkey.' : 'Temporary setup access uses the controller token. Configure a stable HTTPS address and passkeys before using this workspace remotely.';
  $('bootstrap-name').hidden = !enabled || !supported;
  document.querySelector('label[for="bootstrap-name"]').hidden = !enabled || !supported;
  $('bootstrap-name').required = !!enabled && supported;
  const note = !supported ? 'This browser or address does not support passkeys. Use HTTPS on the controller’s configured hostname, or localhost.' : !enabled ? 'Passkeys are not configured for this controller address. Set the trusted relying-party ID and origin in the controller configuration.' : state.token ? 'You are using temporary setup access. Add a passkey to switch this browser to a secure session.' : '';
  $('auth-config-note').textContent = note; $('auth-config-note').hidden = !note;
  syncControls();
}
async function authStatus() {
  const result = await api('/auth/status', { token: '', authPublic: true });
  state.authStatus = result; renderAuthOptions();
  return result;
}
async function finishAuthentication() {
  // Verify that the browser accepted the HttpOnly cookie before dropping setup access.
  const status = await authStatus();
  if (!status.authenticated) throw new Error('The browser did not accept the sign-in session. Check cookie settings and the controller address.');
  state.epoch += 1; state.authenticated = true; state.token = '';
  session.remove('swarmhub.token'); $('token').value = '';
  $('login').close(); if ($('passkey-setup').open) $('passkey-setup').close();
  notice(); renderAuthOptions();
  await refreshAfterMutation(); readLocation();
}
async function registerPasskey(name, token = state.token) {
  const begin = await api('/auth/register/begin', { method: 'POST', token, body: { name } });
  const abort = new AbortController(); state.passkeyAbort = abort;
  let credential;
  try { credential = await navigator.credentials.create({ publicKey: credentialOptions(begin.publicKey, true), signal: abort.signal }); }
  finally { if (state.passkeyAbort === abort) state.passkeyAbort = null; }
  if (!credential) throw new Error('No passkey was created.');
  await api('/auth/register/complete', { method: 'POST', token, body: { challenge_id: begin.challenge_id, credential: credentialJSON(credential) } });
  await finishAuthentication();
  notice('Passkey added. This browser now uses a secure sign-in session.', 'success');
  state.fingerprints.delete('access-devices');
  if (state.view === 'access') await refreshAccess();
}
async function refreshAccess() {
  if ((!state.token && !state.authenticated) || state.view !== 'access') return;
  if (state.accessRefresh) return state.accessRefresh;
  const epoch = state.epoch;
  const task = (async () => {
    try {
      const [devices] = await Promise.all([api('/auth/devices'), authStatus()]);
      if (epoch !== state.epoch) return;
      const keys = devices.passkeys || [], sessions = devices.sessions || [];
      const fingerprint = { keys, sessions: sessions.map((s) => ({ ...s, last_seen: s.last_seen ? Math.floor(date(s.last_seen).getTime() / 60000) : null })) };
      if (!changed('access-devices', fingerprint)) return;
      const keyRows = keys.map((key) => {
        const row = el('article', 'access-device');
        const heading = el('div', 'access-device-header'); heading.append(el('strong', '', key.name || 'Passkey'));
        const remove = el('button', 'text-button', 'Remove'); remove.type = 'button';
        remove.disabled = keys.length <= 1;
        remove.title = keys.length <= 1 ? 'Add another passkey before removing your last sign-in method.' : 'Remove this passkey from the workspace.';
        remove.setAttribute('aria-label', 'Remove passkey ' + (key.name || ''));
        remove.addEventListener('click', () => revokeAccess('passkeys', key.id, false, remove));
        heading.append(remove); row.append(heading, el('p', '', 'Added ' + when(key.created_at, true)));
        row.append(el('p', '', key.last_used_at ? 'Last used ' + when(key.last_used_at, true) : 'Not used for sign-in yet'));
        return row;
      });
      $('passkeys').replaceChildren(...(keyRows.length ? keyRows : [el('p', 'empty', 'No passkeys are registered. Add one to replace temporary token access.')]));
      if (keys.length === 1) $('passkeys').append(el('p', 'empty', 'Keep at least one passkey. Add a second before removing this one.'));
      const sessionRows = sessions.map((item) => {
        const row = el('article', 'access-device');
        const heading = el('div', 'access-device-header');
        heading.append(el('strong', '', item.name || (item.current ? 'This browser' : 'Browser session')));
        if (item.current) heading.append(el('span', 'session-current', 'Current'));
        row.append(heading, el('p', '', 'Signed in ' + when(item.created_at, true)));
        if (item.last_seen) row.append(el('p', '', 'Last active ' + when(item.last_seen, true)));
        const revoke = el('button', 'text-button', item.current ? 'Sign out this browser' : 'Revoke session'); revoke.type = 'button';
        revoke.addEventListener('click', () => revokeAccess('sessions', item.id, !!item.current, revoke)); row.append(revoke);
        return row;
      });
      $('auth-sessions').replaceChildren(...(sessionRows.length ? sessionRows : [el('p', 'empty', 'No browser sessions are recorded. Setup tokens do not create a passkey session.')]));
    } catch (error) {
      if (epoch !== state.epoch) return;
      state.fingerprints.delete('access-devices');
      const description = error.status === 404 ? 'Access management is not available on this controller version.' : error.message;
      $('passkeys').replaceChildren(el('p', 'nodes-error', description));
      $('auth-sessions').replaceChildren(el('p', 'nodes-error', 'Sessions could not be loaded.'));
    }
  })();
  state.accessRefresh = task;
  try { await task; } finally { if (state.accessRefresh === task) state.accessRefresh = null; }
}
async function revokeAccess(kind, id, current, button) {
  button.disabled = true;
  try {
    await api('/auth/' + kind + '/' + encodeURIComponent(id), { method: 'DELETE' });
    if (current) { clearSession(); return; }
    notice(kind === 'passkeys' ? 'Passkey removed.' : 'Browser session revoked.', 'success');
    state.fingerprints.delete('access-devices'); await refreshAccess();
  } catch (error) { notice(error.message, 'error'); button.disabled = false; }
}
async function initializeAuth() {
  showLogin();
  $('bootstrap-name').value = suggestedPasskeyName();
  try {
    const status = await authStatus();
    state.authenticated = !!status.authenticated;
    if (state.authenticated) { state.token = ''; session.remove('swarmhub.token'); }
    if (state.authenticated || state.token) { $('login').close(); await refresh(); readLocation(); }
  } catch (error) {
    state.authStatus = { passkeys_enabled: false, passkeys_registered: false, authenticated: false };
    renderAuthOptions();
    if (error.status !== 404) $('login-error').textContent = error.message;
    if (state.token) { $('login').close(); await refresh(); readLocation(); }
  }
}

$('login').addEventListener('cancel', (event) => event.preventDefault());
$('login-form').addEventListener('submit', async (event) => {
  event.preventDefault(); if ($('connect').disabled) return;
  const token = $('token').value.trim(); if (!token) return;
  $('connect').disabled = true; $('connect').firstChild.textContent = 'Connecting… '; $('login-error').textContent = '';
  try {
    if (state.authStatus?.passkeys_enabled && passkeysAvailable()) {
      await registerPasskey($('bootstrap-name').value.trim() || suggestedPasskeyName(), token);
    } else {
      const snapshot = await api('/snapshot', { token });
      state.epoch += 1; state.token = token; state.authenticated = false; session.set('swarmhub.token', token);
      $('token').value = ''; $('login').close(); notice('Temporary setup access is active. Configure passkeys for secure browser sign-in.');
      applySnapshot(snapshot); readLocation(); renderAuthOptions();
    }
  } catch (error) { $('login-error').textContent = passkeyError(error); }
  finally { $('connect').disabled = false; renderAuthOptions(); }
});
$('passkey-login').addEventListener('click', async () => {
  if (state.signingIn || !passkeysAvailable()) return;
  state.signingIn = true; $('login-error').textContent = ''; renderAuthOptions();
  $('passkey-login').firstElementChild.textContent = 'Waiting for your passkey…';
  try {
    const begin = await api('/auth/login/begin', { method: 'POST', body: {}, token: '', authPublic: true });
    const credential = await navigator.credentials.get({ publicKey: credentialOptions(begin.publicKey, false) });
    if (!credential) throw new Error('No passkey was provided.');
    await api('/auth/login/complete', { method: 'POST', token: '', authPublic: true, body: { challenge_id: begin.challenge_id, credential: credentialJSON(credential) } });
    await finishAuthentication();
  } catch (error) { $('login-error').textContent = passkeyError(error); }
  finally { state.signingIn = false; $('passkey-login').firstElementChild.textContent = 'Sign in with a passkey'; renderAuthOptions(); }
});
$('add-passkey').addEventListener('click', () => {
  $('passkey-name').value = suggestedPasskeyName(); $('passkey-error').textContent = ''; $('passkey-setup').showModal(); $('passkey-name').focus();
});
$('cancel-passkey').addEventListener('click', () => $('passkey-setup').close());
$('passkey-form').addEventListener('submit', async (event) => {
  event.preventDefault(); if ($('save-passkey').disabled) return;
  $('save-passkey').disabled = true; $('cancel-passkey').disabled = true; $('passkey-error').textContent = '';
  try { await registerPasskey($('passkey-name').value.trim()); }
  catch (error) { $('passkey-error').textContent = passkeyError(error); }
  finally { $('save-passkey').disabled = false; $('cancel-passkey').disabled = false; }
});
$('passkey-setup').addEventListener('close', () => state.passkeyAbort?.abort());
function clearSession() {
  destroyFeed();window.KordletConversation.reset();
  state.quickCI.clear();state.ciUpdating.clear();state.lifecycleKeys.clear();state.lifecycleBusy.clear();state.trash=[];state.trashError='';state.trashProject=null;state.deleting=null;if($('delete-task-dialog').open)$('delete-task-dialog').close();$('trash-items').replaceChildren();
  state.brainstorms.clear(); state.brainstormId=null; state.brainstormLoading=false; $('brainstorm-idea').value=''; $('brainstorm-message').value=''; $('brainstorm-messages').replaceChildren(); $('brainstorm-questions').replaceChildren(); $('brainstorm-plan-editor').replaceChildren(); $('brainstorm-created').replaceChildren(); $('run-plan').replaceChildren();
  state.nodePermissions.clear(); state.executionSettings = null; state.executionDraft = null; $('execution-defaults').replaceChildren();
  state.retryKeys.clear(); state.retrying = false; state.repairing = false;
  state.messageKeys.clear(); state.messageModes.clear();
  state.projectPreviewEpoch += 1; state.projectEditing = null; state.projectSaving = false;
  $('project-form').reset(); delete $('project-form').dataset.submission; delete $('project-form').dataset.key;
  if ($('project-editor').open) $('project-editor').close();
  clearArtifactURLs(); $('artifacts').replaceChildren(); $('artifact-panel').hidden = true;
  state.epoch += 1; state.token = ''; state.snapshot = null; state.detail = null; state.selected = null; state.nodes = [];
  state.authenticated = false;
  state.cards = []; state.card = null; state.cardId = null; state.boardQuery = ''; state.boardQueryProject = ''; $('board-search').value = '';
  state.drafts.clear(); state.fingerprints.clear(); session.remove('swarmhub.token');
  $('idea').value = ''; $('message').value = ''; $('quick-task').value = '';
  delete $('quick-form').dataset.submission; delete $('quick-form').dataset.key; delete $('quick-form').dataset.signature; $('run-search').value = ''; $('enrollment-result').replaceChildren();
  for (const id of ['messages', 'run-origin', 'jobs', 'timeline', 'nodes', 'usage-accounts', 'usage-totals', 'pipeline', 'sheet-pipeline', 'passkeys', 'auth-sessions', 'kanban-board', 'history-context', 'history-sync', 'run-recovery', 'card-recovery', 'run-ci-recovery', 'card-ci-recovery', 'completion-receipt', 'followup-source', 'followup-availability']) $(id).replaceChildren();
  $('enrollment-result').hidden = true; $('enroll-panel').hidden = true; $('history-context').hidden = true; $('history-sync').hidden = true;
  if ($('inspector-sheet').open) $('inspector-sheet').close();
  if ($('passkey-setup').open) $('passkey-setup').close();
  if ($('brief-sheet').open) $('brief-sheet').close();
  $('bootstrap-panel').open = false;
  history.replaceState(null, '', location.pathname + location.search);
  renderProjects(); renderRuns(); renderWorkers(); showBoard(); connection(false, 'Signed out'); notice(); showLogin(); renderAuthOptions();
}
$('logout').addEventListener('click', async () => {
  $('logout').disabled = true;
  try {
    if (state.authenticated) await api('/auth/logout', { method: 'POST', body: {} });
    clearSession();
  } catch (error) { notice(error.message + ' The server session could not be ended. Try signing out again when connected.', 'error'); }
  finally { $('logout').disabled = false; }
});
$('project').addEventListener('change', () => { $('card-branch').value = '';if(!state.editCard)$('card-ci-autofix').checked=ciDefault(selectedProject()); renderBrain(true); renderWorkers(); renderCardWorkers(); loadBranches($('project').value); });
$('brain').addEventListener('change', () => { syncControls(); renderCardWorkers(); });
$('run-search').addEventListener('input', renderRuns);
$('new-run').addEventListener('click', () => { if (location.hash !== '#board') location.hash = '#board'; else showBoard(); setTimeout(() => $('quick-task').focus(), 0); });
$('board-health').addEventListener('click', () => $('machines-nav').click());
$('board-nav').addEventListener('click', () => { if (location.hash === '#board') showBoard(); else location.hash = '#board'; });
$('new-card').addEventListener('click', () => openBrief());
$('trash-nav').firstElementChild.replaceChildren(icon('trash'));
for(const id of ['trash-nav','board-trash'])$(id).addEventListener('click',()=>{if(location.hash==='#trash')showTrash();else location.hash='#trash';});
$('trash-back').addEventListener('click',()=>{location.hash='#board';});
$('delete-card').addEventListener('click',()=>{if(state.card)void(state.card.deleted_at?taskLifecycle(state.card,'restore'):askDelete(state.card));});
$('delete-run-task').addEventListener('click',()=>{const id=state.card?.id||state.detail?.card_id||state.detail?.source_card_id;if(id)void askDelete(id);});
$('delete-task-cancel').addEventListener('click',()=>{$('delete-task-dialog').close();state.deleting=null;});
$('delete-task-confirm').addEventListener('click',()=>void taskLifecycle(state.deleting,'delete'));
$('delete-task-dialog').addEventListener('cancel',event=>{if(state.deleting&&state.lifecycleBusy.has(state.deleting.id))event.preventDefault();});
$('quick-ci-autofix').addEventListener('change',()=>state.quickCI.set(state.boardProject,$('quick-ci-autofix').checked));
$('new-brainstorm').addEventListener('click', () => { state.brainstormId=null; const ui=brainstormUI(); if(!ui.idea)ui.idea=$('quick-task').value; if(location.hash==='#brainstorm/new')openBrainstorm('new');else location.hash='#brainstorm/new'; });
$('brainstorm-create').addEventListener('submit',createBrainstorm);
$('brainstorm-idea').addEventListener('input',()=>{brainstormUI().idea=$('brainstorm-idea').value;});
$('brainstorm-brain').addEventListener('change',()=>{brainstormUI().brain=$('brainstorm-brain').value;});
$('brainstorm-message').addEventListener('input',()=>{brainstormUI().text=$('brainstorm-message').value;});
$('brainstorm-reply').addEventListener('submit',event=>{event.preventDefault();if(!$('brainstorm-send').disabled)void mutateBrainstorm('message');});
$('brainstorm-message').addEventListener('keydown',event=>{if(event.key==='Enter'&&(event.metaKey||event.ctrlKey)){event.preventDefault();if(!$('brainstorm-send').disabled)void mutateBrainstorm('message');}});
$('brainstorm-ci-autofix').addEventListener('change',()=>{const ui=brainstormUI();ui.ciAutofix=$('brainstorm-ci-autofix').checked;ui.ciChanged=true;markBrainstormPlan(ui,false);});
$('brainstorm-mode').addEventListener('change',()=>{const ui=brainstormUI();ui.autopilot=$('brainstorm-mode').value==='auto';markBrainstormPlan(ui,false);});
$('brainstorm-save').addEventListener('click',()=>void mutateBrainstorm('save'));
$('brainstorm-commit').addEventListener('click',()=>void mutateBrainstorm('commit'));
$('brainstorm-add-task').addEventListener('click',()=>{const ui=brainstormUI();if(!ui.data || ui.busy || ui.plan.tasks.length>=12)return;ui.plan.tasks.push({id:'task-'+uuid().slice(0,8),title:'',prompt:'',harness:ui.data.brain_harness,depends_on:[],acceptance_criteria:[]});markBrainstormPlan(ui);ui.editorVersion+=1;renderBrainstormEditor(ui);syncBrainstormControls();$('brainstorm-plan-editor').querySelectorAll('.brainstorm-task-title textarea')[ui.plan.tasks.length-1]?.focus();});
$('brainstorm-load-latest').addEventListener('click',()=>{const ui=brainstormUI();ui.dirty=false;ui.planChanged=false;ui.ciChanged=false;forgetBrainstormRequest(ui,'save');forgetBrainstormRequest(ui,'commit');ui.error='';acceptBrainstorm(ui,ui.data);ui.editorVersion+=1;renderBrainstorm();});
for(const id of ['brainstorm-feed-content','conversation-feed-content'])$(id).addEventListener('click',event=>{if(event.target.closest('summary'))feedController?.pauseFollowing();});
$('brainstorm-questions-link').addEventListener('click',()=>feedAnchor('brainstorm-question-panel'));
$('brainstorm-plan-link').addEventListener('click',()=>feedAnchor('brainstorm-plan-panel'));
$('brainstorm-latest').addEventListener('click',()=>feedController?.followLatest());
$('run-plan-link').addEventListener('click',()=>feedAnchor('run-plan'));
$('run-progress-link').addEventListener('click',()=>feedAnchor('run-progress'));
$('run-details-link').addEventListener('click',openEvidence);
$('close-brief').addEventListener('click', () => $('brief-sheet').close());
$('brief-sheet').addEventListener('close', () => { $('intake').hidden = true; document.querySelector('.center-column').prepend($('intake')); state.editCard = null; $('project').disabled = !projectRows().length; });
$('board-project').addEventListener('change', () => { state.boardProject = $('board-project').value; session.set('kordlet.project', state.boardProject); if(state.view==='trash'){showTrash();return;} state.cards = []; state.fingerprints.delete('board'); if (location.hash !== '#board') location.hash = '#board'; else showBoard(); loadBranches(state.boardProject); syncControls(); });
$('add-project').addEventListener('click', () => openProjectEditor());
$('manage-project').addEventListener('click', () => openProjectEditor(findProject(state.boardProject)));
$('close-project-editor').addEventListener('click', () => { if (!state.projectSaving) { state.projectPreviewEpoch += 1; $('project-editor').close(); } });
$('card-autopilot').addEventListener('change', syncControls);
$('card-ci-autofix').addEventListener('change',()=>{$('card-ci-autofix').dataset.changed='true';});
$('project-repository').addEventListener('blur', previewProject);
$('project-repository').addEventListener('input', () => { state.projectPreviewEpoch += 1; });
$('project-publication').addEventListener('change', renderPublicationNote);
for (const id of ['project-name', 'project-check']) $(id).addEventListener('input', () => { $(id).dataset.edited = 'true'; });
$('project-form').addEventListener('submit', saveProject);
for (const [id, label] of lanes) { const option = el('option', '', label); option.value = id; $('board-lane').append(option); }
$('board-lane').value = state.boardLane;
$('board-search').addEventListener('input', () => searchBoard());
$('clear-board-search').addEventListener('click', () => { $('board-search').value = ''; searchBoard(true); $('board-search').focus(); });
$('browse-completed-sessions').addEventListener('click', () => { state.boardHistoryOpen = true; state.boardLane = 'done'; $('board-lane').value = 'done'; changeBoardScope(true); });
$('collapse-completed-sessions').addEventListener('click', () => { state.boardHistoryOpen = false; $('board-search').value = ''; searchBoard(true); });
$('load-older-sessions').addEventListener('click', () => { void refreshBoard(true); });
$('board-search').addEventListener('keydown', (event) => { if (event.key === 'Escape') { event.preventDefault(); $('clear-board-search').click(); } });
$('board-lane').addEventListener('change', () => { state.boardLane = $('board-lane').value; renderBoard(); });
$('back-board').addEventListener('click', () => { location.hash = '#board'; });
$('edit-card').addEventListener('click', () => openBrief(state.card));
$('selected-card-ci').addEventListener('change',async()=>{const card=state.card,epoch=state.epoch;if(!card||state.ciUpdating.has(card.id)||!state.online)return;const enabled=$('selected-card-ci').checked;state.ciUpdating.add(card.id);syncControls();try{const response=await api('/cards/'+encodeURIComponent(card.id),{method:'POST',body:{ci_autofix:enabled}});if(epoch!==state.epoch)return;if(state.cardId===card.id){state.card=response.card||response;renderCardContext();}notice(enabled?'Auto-fix CI enabled for this task.':'Auto-fix CI disabled for this task.','success');await refreshAfterMutation();}catch(error){if(epoch===state.epoch){if(state.cardId===card.id)$('selected-card-ci').checked=card.ci_autofix??ciDefault(findProject(card.project));notice(error.message,'error');}}finally{state.ciUpdating.delete(card.id);syncControls();}});
$('card-mode').addEventListener('change', async () => {
  const card = state.card; if (!card) return;
  const enabled = $('card-mode').checked; $('card-mode').disabled = true;
  try { const result = await api('/cards/' + encodeURIComponent(card.id), { method:'POST', body:{autopilot:enabled} }); if (state.cardId === card.id) { state.card = result.card || result; renderCardContext(); } notice(enabled ? 'Auto enabled. Subsequent stages will continue when checks pass.' : 'Manual mode enabled. The current stage can finish; the next stage waits for you.', 'success'); }
  catch (error) { $('card-mode').checked = !!card.autopilot;
  $('edit-card').disabled = !!card.active_jobs?.length || card.lane === 'done';
  $('edit-card').title = card.lane === 'done' ? 'Create a follow-up task for completed work.' : card.active_jobs?.length ? 'Task fields can be edited after the current stage finishes.' : 'Edit task details'; notice(error.message,'error'); }
  finally { syncControls(); }
});
$('card-lane-move').addEventListener('change', () => { if (state.card) moveCard(state.card.id, $('card-lane-move').value); });
$('quick-form').addEventListener('submit', async (event) => {
  event.preventDefault(); if (state.quickSubmitting || !state.online) return;
  const description = $('quick-task').value.trim(); if (!description || !state.boardProject) return;
  const project = findProject(state.boardProject), branches = state.branches.get(state.boardProject);
  const manual = event.submitter?.id === 'quick-todo';
  if (!manual && needsProjectSetup(project)) { $('quick-status').textContent = project.readiness?.message || 'Finish project setup before starting work.'; return; }
  const form = $('quick-form');
  const ciAutofix=$('quick-ci-autofix').checked;
  const signature = JSON.stringify([state.boardProject, description, manual, ciAutofix]);
  if (form.dataset.signature !== signature) { form.dataset.signature = signature; form.dataset.key = uuid(); delete form.dataset.submission; }
  state.quickSubmitting = true; syncControls(); $('quick-status').textContent = 'Submitting task…';
  try {
    if (!form.dataset.submission) form.dataset.submission = JSON.stringify({ idempotency_key: form.dataset.key, project: state.boardProject, title: short(description.split('\n')[0], 180), description, target_branch: branches?.default_branch || branches?.branches?.find((branch) => branch.is_default)?.name || null, autopilot: !manual, ci_autofix:ciAutofix, lane: 'backlog', start_immediately: !manual });
    const result = await api('/cards', { method: 'POST', body: JSON.parse(form.dataset.submission) });
    const card = result.card || result;
    delete form.dataset.key; delete form.dataset.signature; delete form.dataset.submission;
    state.quickCI.delete(project?.id || state.boardProject);
    state.cards = [card, ...state.cards.filter((item) => item.id !== card.id)]; renderBoard();
    if ($('quick-task').value.trim() === description) $('quick-task').value = '';
    $('quick-status').textContent = manual ? 'Added to To do. Move to Plan when ready.' : 'Task accepted · ' + cardState(card)[1].toLowerCase() + '.';
    state.boardLane = card.lane; $('board-lane').value = card.lane; renderBoard();
    refreshBoard();
  } catch (error) { $('quick-status').textContent = error.message; notice(error.message + ' The task text is kept. Check the board before retrying.', 'error'); }
  finally { state.quickSubmitting = false; syncControls(); }
});
$('quick-task').addEventListener('keydown', (event) => { if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); if (!$('quick-submit').disabled) $('quick-form').requestSubmit(); } });
$('machines-nav').addEventListener('click', () => { if (location.hash === '#machines') readLocation(); else location.hash = '#machines'; });
$('access-nav').addEventListener('click', () => { if (location.hash === '#access') readLocation(); else location.hash = '#access'; });
$('manage-access').addEventListener('click', () => $('access-nav').click());
$('menu-toggle').addEventListener('click', () => sidebar(!$('sidebar').classList.contains('open')));
$('sidebar-scrim').addEventListener('click', () => sidebar(false));
$('mobile-runs').addEventListener('click', () => $('board-nav').click());
$('mobile-new').addEventListener('click', () => $('new-run').click());
$('mobile-machines').addEventListener('click', () => $('machines-nav').click());
function openEvidence() {
  if($('inspector-sheet').open)return;
  $('inspector-sheet').append($('inspector'));
  $('inspector-sheet').showModal();
}
for (const id of ['pipeline','sheet-pipeline']) $(id).addEventListener('click', (event) => {
  const stage = event.target.closest('[data-stage]')?.dataset.stage;
  if (!stage || !state.detail) return;
  const job = latestStageJobs(state.detail,stage === 'health' ? 'deploy' : stage)[0]; if (!job) return;
  if (!$('inspector-sheet').open) openEvidence();
  setTab('work'); const item = [...$('jobs').querySelectorAll('details.job')].find((node) => node.dataset.key === 'job-' + job.id);
  if (item) { item.open=true; item.querySelector('summary').focus({preventScroll:true}); item.scrollIntoView({block:'nearest'}); }
});
let laneTouch;
$('kanban-board').addEventListener('touchstart', (event) => {
  if (event.touches.length !== 1 || event.target.closest('button,select,a,input')) { laneTouch=null; return; }
  laneTouch={x:event.touches[0].clientX,y:event.touches[0].clientY};
},{passive:true});
$('kanban-board').addEventListener('touchend', (event) => {
  if (!laneTouch || !window.matchMedia('(max-width:700px)').matches || !event.changedTouches.length) return;
  const dx=event.changedTouches[0].clientX-laneTouch.x,dy=event.changedTouches[0].clientY-laneTouch.y; laneTouch=null;
  if (Math.abs(dx)<70 || Math.abs(dx)<Math.abs(dy)*1.5) return;
  const index=lanes.findIndex(([id])=>id===state.boardLane), next=lanes[index+(dx<0?1:-1)];
  if(next){state.boardLane=next[0];$('board-lane').value=next[0];renderBoard();}
},{passive:true});
$('mobile-evidence').addEventListener('click', openEvidence);
$('mobile-progress').addEventListener('click', openEvidence);
$('close-inspector').addEventListener('click', () => $('inspector-sheet').close());
$('inspector-sheet').addEventListener('close', () => {
  $('workspace-view').append($('inspector'));
  $('run-details-link').focus({preventScroll:true});
});
window.addEventListener('resize', () => { if (!window.matchMedia('(max-width: 700px)').matches) { $('main').inert = false; sidebar(false, false); } });
window.addEventListener('hashchange', readLocation);
$('refresh').addEventListener('click', () => refresh());
$('work-tab').addEventListener('click', () => setTab('work'));
$('activity-tab').addEventListener('click', () => setTab('activity'));
for (const tab of ['work', 'activity']) $(tab + '-tab').addEventListener('keydown', (event) => {
  if (['ArrowRight', 'ArrowLeft', 'Home', 'End'].includes(event.key)) { event.preventDefault(); setTab(event.key === 'Home' ? 'work' : event.key === 'End' ? 'activity' : tab === 'work' ? 'activity' : 'work', true); }
});
$('idea-form').addEventListener('submit', async (event) => {
  event.preventDefault(); if (state.submitting || !state.online) return;
  const idea = $('idea').value.trim(), project = $('project').value, brain = $('brain').value, title = $('card-title').value.trim();
  if (!state.editCard && $('card-autopilot').checked && needsProjectSetup(findProject(project))) { $('card-form-error').textContent = findProject(project).readiness?.message || 'Finish project setup before starting work.'; return; }
  if (!idea || !project || !brain || !title) { notice('Add a title, project, lead agent and task description.', 'error'); return; }
  const signature = JSON.stringify([project, title, idea, brain, $('card-worker').value, $('card-branch').value, $('card-autopilot').checked, $('card-ci-autofix').checked]);
  const form = $('idea-form');
  if (form.dataset.signature !== signature) { form.dataset.signature = signature; form.dataset.key = uuid(); }
  state.submitting = true; $('submit-idea').firstChild.textContent = 'Saving… '; syncControls();
  try {
    const assignee = { harness: brain === 'default' ? selectedProject()?.planner_harness || 'codex' : brain };
    if ($('card-worker').value) assignee.worker_id = $('card-worker').value;
    const body = { title, description: idea, assignee, target_branch: $('card-branch').value || null, autopilot: $('card-autopilot').checked, ci_autofix:$('card-ci-autofix').checked };
    if(state.editCard&&!$('card-ci-autofix').dataset.changed)delete body.ci_autofix;
    if (!state.editCard) { body.project = project; body.idempotency_key = form.dataset.key; body.lane = 'backlog'; body.start_immediately = $('card-autopilot').checked; }
    else {
      for (const key of Object.keys(body)) if (JSON.stringify(body[key]) === JSON.stringify(state.editCard[key])) delete body[key];
      if (!Object.keys(body).length) { $('brief-sheet').close(); return; }
    }
    const result = await api(state.editCard ? '/cards/' + encodeURIComponent(state.editCard.id) : '/cards', { method: 'POST', body });
    const card = result.card || result;
    if (!card.id) throw new Error('The controller did not return a card ID.');
    if ($('idea').value.trim() === idea) $('idea').value = '';
    delete form.dataset.signature; delete form.dataset.key;
    $('brief-sheet').close(); notice('Card saved.', 'success');
    location.hash = '#card/' + encodeURIComponent(card.id); await refreshAfterMutation();
  } catch (error) { $('card-form-error').textContent = error.message + ' Your edits are kept. Check the board before retrying.'; }
  finally { state.submitting = false; $('submit-idea').firstChild.textContent = state.editCard ? 'Save changes ' : 'Create card '; syncControls(); }
});
$('idea').addEventListener('input', () => { $('brief-count').textContent = $('idea').value.length.toLocaleString() + ' characters'; });
$('idea').addEventListener('keydown', (event) => { if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) { event.preventDefault(); if (!$('submit-idea').disabled) $('idea-form').requestSubmit(); } });
$('message-form').addEventListener('submit', (event) => { event.preventDefault(); sendMessage($('message').value, true); });
for (const [id, kind] of [['followup-mode-chat','auto'],['followup-mode-task','task']]) $(id).addEventListener('click', () => {
  if (!state.detail || state.sending || kind === 'task' && state.detail.followup_actions?.task?.available !== true) return;
  state.messageModes.set(state.detail.id, kind === 'auto' && isHistory(state.detail) ? 'question' : kind);
  renderFollowupComposer(state.detail); syncControls(); $('message').focus();
});
$('message').addEventListener('input', saveDraft);
$('message').addEventListener('keydown', (event) => { if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) { event.preventDefault(); sendMessage($('message').value, true); } });
for (const button of document.querySelectorAll('[data-message]')) button.addEventListener('click', () => sendMessage(isHistory(state.detail) ? button.dataset.message === 'summary' ? 'Summarize this session.' : 'What did this session discuss?' : button.dataset.message));
$('new-messages').addEventListener('click',()=>feedController?.followLatest());
$('copy-run-id').addEventListener('click', async () => {
  if (!state.selected) return;
  try { await navigator.clipboard.writeText(state.selected); notice('Run ID copied.', 'success'); }
  catch { notice('Clipboard access is unavailable here. The full run ID is shown above.'); }
});
$('pause').addEventListener('click', async () => {
  if (!state.online || state.controlling) return;
  state.controlling = true; syncControls();
  const paused = !state.snapshot?.paused;
  try { await api('/control', { method: 'POST', body: { paused } }); await refreshAfterMutation(); notice(paused ? 'Dispatch paused. Active jobs can finish; new jobs will wait.' : 'Dispatch resumed. Eligible workers can accept queued jobs.', 'success'); }
  catch (error) { notice(error.message, 'error'); }
  finally { state.controlling = false; syncControls(); }
});
$('retry-run').addEventListener('click', () => { void requestRetry(state.detail?.id, retryCandidate(state.detail)); });
$('cancel-run').addEventListener('click', async () => {
  const id = state.selected; if (!id || state.cancelling || !state.online) return;
  state.cancelling = true; syncControls();
  try { await api('/runs/' + encodeURIComponent(id) + '/cancel', { method: 'POST', body: {} }); await refreshAfterMutation(); notice('Stop requested. Queued jobs are cancelled; active workers stop when they receive the request.', 'success'); }
  catch (error) { notice(error.message, 'error'); }
  finally { state.cancelling = false; syncControls(); }
});
$('show-enroll').addEventListener('click', () => { $('enroll-panel').hidden = false; $('node-id').focus(); });
$('close-enroll').addEventListener('click', () => { $('enroll-panel').hidden = true; $('show-enroll').focus(); });
$('enroll-form').addEventListener('submit', async (event) => {
  event.preventDefault(); if ($('submit-node').disabled) return;
  const projects = [...$('node-projects').querySelectorAll('input:checked')].map((input) => input.value);
  if (!projects.length) { notice('Select at least one project for this worker.', 'error'); return; }
  $('submit-node').disabled = true;
  try {
    const result = await api('/nodes', { method: 'POST', body: { id: $('node-id').value.trim(), machine: $('node-machine').value.trim(), projects } });
    const box = $('enrollment-result'); box.replaceChildren(el('strong', '', 'Enrollment created. Connect the worker next.'));
    if (result.credential_path) box.append(el('p', '', 'Private credential on the controller:'), el('pre', '', result.credential_path));
    if (result.instructions) box.append(el('pre', '', typeof result.instructions === 'string' ? result.instructions : JSON.stringify(result.instructions, null, 2)));
    box.append(el('p', '', 'The credential contents are not shown in this browser. Use the controller’s enrollment instructions to configure the worker.'));
    box.hidden = false; $('enroll-form').reset(); await refreshAfterMutation();
    notice('Machine enrollment saved. It will become available after its worker connects.', 'success');
  } catch (error) { notice(error.message + ' Check the machine registry before retrying.', 'error'); }
  finally { $('submit-node').disabled = false; }
});
document.addEventListener('keydown', (event) => {
  if (event.key === 'Escape' && $('sidebar').classList.contains('open')) { event.preventDefault(); sidebar(false); }
  if (event.key.toLowerCase() === 'n' && !event.metaKey && !event.ctrlKey && !event.altKey && !document.querySelector('dialog[open]') && !/INPUT|TEXTAREA|SELECT/.test(event.target.tagName) && !event.target.isContentEditable) { event.preventDefault(); $('new-run').click(); }
  if (event.key === 'Tab' && $('sidebar').classList.contains('open') && window.matchMedia('(max-width: 700px)').matches) {
    const targets = [...$('sidebar').querySelectorAll('a,button,input')].filter((item) => !item.disabled);
    const first = targets[0], last = targets.at(-1);
    if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last.focus(); }
    if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first.focus(); }
  }
});
if (!/Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent)) { $('idea-shortcut').textContent = 'Ctrl'; $('message-shortcut').textContent = 'Ctrl ↵'; }
async function poll() { await refresh(); setTimeout(poll, document.hidden ? 15000 : 4000); }
document.addEventListener('visibilitychange', () => { if (!document.hidden) refresh(); });
window.addEventListener('offline', () => { connection(false, 'Offline'); notice('You are offline. Reconnect to load your work; this app has not cached conversations or evidence.', 'error'); $('notice').dataset.connectionError = 'true'; });
window.addEventListener('online', () => refresh());
if ('serviceWorker' in navigator && window.isSecureContext) {
  navigator.serviceWorker.register('/sw.js', { scope: '/' }).catch(() => { /* The workspace remains usable when app installation is unavailable. */ });
}
$('controller-address').textContent = location.host;
readLocation();
initializeAuth();
poll();
