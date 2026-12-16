import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { Switch, Text, View } from "react-native";
import { router, useLocalSearchParams } from "expo-router";
import * as Crypto from "expo-crypto";
import { BrainstormAnswers, BrainstormPlanEditor } from "../../components/BrainstormForms";
import { BrainstormReplyActivity, BrainstormSystemNotice } from "../../components/BrainstormActivity";
import { MessageAttachmentList } from "../../components/Attachments";
import { Markdown } from "../../components/Markdown";
import { PlanView } from "../../components/PlanView";
import { Sheet } from "../../components/Sheet";
import { ConversationContext, ConversationFeed } from "../../components/ConversationFeed";
import type { ConversationFeedHandle } from "../../components/ConversationFeed";
import { ContextSection } from "../../components/ContextSection";
import { TaskGroupProgress } from "../../components/TaskGroupProgress";
import { IdeaPanel } from "../../components/IdeaPanel";
import { publishModes } from "../../lib/ideas";
import { Button, Choice, colors, Empty, Loading, Note, Pill, s, Screen, SectionTitle } from "../../components/ui";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { acceptDraftMutation, answeredQuestions, beginDraftMutation, draftEditable, draftEdits, draftEditsVersion, draftLabel, draftRequests, editDraftMessage, failDraftMutation, observeBrainstorm, rebaseDraftEdits, subscribeDraftEdits } from "../../lib/brainstorm";
import { brainstormActivity, brainstormMessageLabel, isBrainstormSystemMessage } from "../../lib/brainstormActivity";
import type { DraftMutation, DraftSettings } from "../../lib/brainstorm";
import { ApiError } from "../../lib/api";
import { errorMessage } from "../../lib/security";
import { taskGroupSummary } from "../../lib/taskGroup";
import { observeBrainstormLifecycle, requestBrainstormLifecycle } from "../../lib/taskLifecycle";
import type { BrainstormDraft, PlanningPlan } from "../../lib/types";

const disconnectedScope = {};

export default function BrainstormScreen() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useSession();
  const loader = useCallback(() => api!.brainstorm(id), [api, id]);
  const resource = useResource(api && id ? loader : undefined, 3000);
  const [error, setError] = useState<string | null>(null), [editing, setEditing] = useState(false), [settings, setSettings] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false), [lifecycleBusy, setLifecycleBusy] = useState(false), lifecyclePending = useRef(false);
  const feed = useRef<ConversationFeedHandle>(null), anchors = useRef({ questions: 0, plan: 0, tasks: 0 });
  const [, redraw] = useState(0);
  const scope = api ?? disconnectedScope;
  const subscribe = useCallback((listener: () => void) => subscribeDraftEdits(scope, id, listener), [scope, id]);
  const snapshot = useCallback(() => draftEditsVersion(scope, id), [scope, id]);
  useSyncExternalStore(subscribe, snapshot, snapshot);
  const local = draftEdits(scope, id), busy = !!local.sending;
  const draft = resource.data && resource.data.revision >= (local.observedDraft?.revision ?? -1) ? resource.data : local.observedDraft;
  useEffect(() => { if (resource.data) { observeBrainstorm(scope, id, resource.data); observeBrainstormLifecycle(scope, resource.data); } }, [scope, id, resource.data]);
  const deleted = !!draft?.deleted_at;
  const activity = draft ? brainstormActivity(draft, local, !!resource.error) : null;
  const group = draft?.status === "committed" && draft.created_tasks ? taskGroupSummary(draft.created_tasks) : null;
  const actionsLocked = busy || deleted || lifecycleBusy || !!local.request || draft?.status === "thinking" || !!activity || draft?.status === "committed" && draft.committed_followup?.available !== true;
  async function mutate(action: DraftMutation["action"], value?: DraftMutation["value"], baseRevision?: number) {
    if (!api || !draft || !local.request && (draft.status === "thinking" || (local.acknowledgedRoundRevision ?? -1) > draft.revision || draft.status === "committed" && (action !== "message" || draft.committed_followup?.available !== true))) return;
    const request = beginDraftMutation(api, id, { action, revision: baseRevision ?? draft.revision, value });
    if (!request) return;
    if (["message", "retry"].includes(request.action)) feed.current?.latest();
    setError(null);
    const { revision } = request; action = request.action; value = request.value;
    try {
      const result = await draftRequests.request<BrainstormDraft | { draft: BrainstormDraft }>(api, action, id, { revision, value }, Crypto.randomUUID, key => {
        if (action === "commit") return api.commitBrainstorm(id, revision, key);
        if (action === "retry") return api.retryBrainstorm(id, revision, key);
        if (action === "mode") return api.configureBrainstorm(id, value === true, revision, key);
        if (action === "ci") return api.configureBrainstormCI(id, value === true, revision, key);
        if (action === "settings") return api.configureBrainstormIdea(id, value as DraftSettings, revision, key);
        if (action === "save") return api.saveBrainstorm(id, value as PlanningPlan, revision, key);
        return api.answerBrainstorm(id, { ...(value as { text: string; answers: Record<string, string | string[]>; attachments?: string[] }), revision }, key);
      });
      const receipt = "draft" in result ? result.draft : result;
      observeBrainstorm(api, id, receipt);
      acceptDraftMutation(api, id, action, receipt.revision);
      if (action === "save") setEditing(false);
      await resource.refresh();
    } catch (failure) {
      const message = errorMessage(failure); setError(message);
      failDraftMutation(api, id, message, failure instanceof ApiError ? failure.status : undefined);
      void resource.refresh();
    }
  }
  /** Moves the draft to this project's Trash, or brings it back; a retry after an unconfirmed answer reuses the key. */
  async function lifecycle() {
    if (!api || !draft || lifecyclePending.current) return;
    const action = draft.deleted_at ? "restore" : "delete";
    lifecyclePending.current = true; setLifecycleBusy(true); setError(null);
    try {
      const receipt = await requestBrainstormLifecycle(api, id, action, Crypto.randomUUID, async key => {
        const result = await (action === "restore" ? api.restoreBrainstorm(id, key) : api.deleteBrainstorm(id, key));
        return "draft" in result ? result.draft : result as unknown as BrainstormDraft;
      });
      observeBrainstorm(api, id, receipt);
      setConfirmDelete(false); setSettings(false);
      await resource.refresh();
    } catch (failure) { setError(errorMessage(failure)); void resource.refresh(); }
    finally { lifecyclePending.current = false; setLifecycleBusy(false); }
  }
  const send = (text: string, answers: Record<string, string | string[]>, revision: number, attachments: string[] = []) => {
    if (draft?.status === "committed" && api && !local.request) editDraftMessage(api, id, revision, text, {});
    void mutate("message", { text, answers: draft?.status === "committed" ? {} : answers, ...(attachments.length && draft?.status !== "committed" ? { attachments } : {}) }, revision);
  };
  const planContext = draft?.plan && <View onLayout={event => { anchors.current.plan = event.nativeEvent.layout.y; }}>
          <ContextSection title="Plan" hint={`${draft.plan.tasks.length} tasks · ${draft.status === "committed" ? "Approved plan" : "Review before adding to To do"}`} onOpen={() => feed.current?.pause()}
            preview={<View style={{ gap: 7 }}><Text style={s.bodyMuted} numberOfLines={3}>{draft.plan?.summary || (draft.status === "thinking" ? "The main brain is preparing the plan." : "No structured plan has been recorded yet.")}</Text>
              {draft.plan?.tasks.slice(0, 3).map((task, index) => <Text key={task.id} numberOfLines={1} style={s.body}>{index + 1}. {task.title}</Text>)}
              {(draft.plan?.tasks.length ?? 0) > 3 && <Text style={s.tiny}>+{draft.plan!.tasks.length - 3} more tasks</Text>}
            </View>}>
            <PlanView value={draft.plan} pending={draft.status === "thinking"} />
            {draftEditable(draft) && <Button title="Edit plan" icon="settings" variant="secondary" disabled={actionsLocked} onPress={() => { setError(null); setEditing(true); }} />}
            {draft.status !== "committed" && <>
              <Button title={`Task settings · ${draft.autopilot ? "Auto" : "Manual"}`} variant="quiet" onPress={() => setSettings(true)} />
              <Button title={draft.plan?.tasks.length ? `Add ${draft.plan.tasks.length} ${draft.plan.tasks.length === 1 ? "task" : "tasks"} to To do` : "Add to To do"} icon="check" busy={busy} disabled={!draft.can_commit || actionsLocked} onPress={() => void mutate("commit")} />
              {draft.commit_blocked_reason && <Note>{draft.commit_blocked_reason}</Note>}
              <Text style={s.tiny}>{draft.autopilot ? "Creates Auto To do cards. Eligible cards start after this action; dependent cards wait for verified prerequisites." : "Creates manual To do cards with their prerequisites. Nothing starts automatically."}</Text>
            </>}
            {draft.created_cards.length > 0 && !draft.created_tasks?.length && <><SectionTitle>Created To do cards</SectionTitle>{draft.created_cards.map((card, index) => <Button key={card} title={`Open task ${index + 1}`} variant="secondary" onPress={() => router.push({ pathname: "/card/[id]", params: { id: card } })} />)}</>}
          </ContextSection>
        </View>;
  return <Screen title="Brainstorming" subtitle={draft ? `${draft.brain_harness === "claude" ? "Claude" : "Codex"} · ${draft.project}` : "Loading draft"} back scroll={false}>
    <ConversationFeed ref={feed} scope={scope} conversationKey={`brainstorm:${id}`} refreshing={resource.loading && !!draft} refresh={() => void resource.refresh()}
      header={draft && <ConversationContext title={draft.title}>
        <View style={s.spread}>
          <Pill status={group?.attention || draft.status === "blocked" ? "blocked" : draft.status === "thinking" ? "running" : "idle"} label={group?.attention ? `${group.attention} need attention` : draftLabel(draft)} />
          <View style={[s.row, { flexWrap: "wrap", gap: 4 }]}>
            {draft.status !== "committed" && !!draft.questions.length && <Button title="Questions" variant="quiet" onPress={() => feed.current?.to(anchors.current.questions)} style={{ minHeight: 44, paddingVertical: 4 }} />}
            {draft.status === "committed" && !!draft.created_tasks?.length && <Button title={`Tasks · ${draft.created_tasks.length}`} variant="quiet" onPress={() => feed.current?.to(anchors.current.tasks)} style={{ minHeight: 44, paddingVertical: 4 }} />}
            <Button title="Plan" variant="quiet" disabled={!draft.plan} onPress={() => feed.current?.to(anchors.current.plan)} style={{ minHeight: 44, paddingVertical: 4 }} />
            <Button title="Details" variant="quiet" onPress={() => setSettings(true)} style={{ minHeight: 44, paddingVertical: 4 }} />
          </View>
        </View>
        {group && <Text style={s.tiny}>{group.completed} of {group.total} completed{group.waiting ? ` · ${group.waiting} waiting for prerequisites` : ""}</Text>}
      </ConversationContext>}
      composer={draft && api ? deleted ? <Text style={s.tiny}>In Trash · restore this brainstorm to reply</Text> : <>
        <BrainstormReplyActivity activity={activity} compact />
        {draft.status === "committed" && !activity && <Text style={s.tiny}>{draft.committed_followup?.reason || "Ask about the approved tasks · read-only"}</Text>}
        <BrainstormAnswers key={draft.id} questionOnly={draft.status === "committed"} section="composer" scope={api} attachApi={api} draft={draft} transportBusy={busy} sending={busy && local.request?.action === "message"} busy={actionsLocked} send={send} />
      </> : undefined}>
      {!draft ? resource.loading ? <Loading /> : <Empty title="Draft unavailable" text={resource.error ?? "This brainstorm could not be loaded."} /> : <>
        {deleted && <View style={{ gap: 8 }}>
          <Note>This brainstorm is in this project’s Trash. Its conversation, plan and attachments are kept. Restore it to continue; a planning round the delete stopped can be retried after.</Note>
          <Button title="Restore brainstorm" icon="refresh" variant="secondary" busy={lifecycleBusy} onPress={() => void lifecycle()} />
        </View>}
        {draft.status === "committed" && <>
          {draft.idea && api && <IdeaPanel api={api} draft={draft} onChanged={() => void resource.refresh()} />}
          {planContext}
          {!!draft.created_tasks?.length && <View onLayout={event => { anchors.current.tasks = event.nativeEvent.layout.y; }}><TaskGroupProgress tasks={draft.created_tasks} onOpen={() => feed.current?.pause()} /></View>}
        </>}
        {draft.messages.slice(-30).map((message, index) => isBrainstormSystemMessage(message) ? <BrainstormSystemNotice key={message.id ?? index} message={message} /> : <View key={message.id ?? index} style={{ gap: 8 }}>
          <Text style={s.label}>{brainstormMessageLabel(message, draft.brain_harness)}</Text>
          {!!message.text && (message.role === "user" ? <Text selectable style={[s.body, { backgroundColor: colors.soft, padding: 12, borderRadius: 10 }]}>{message.text}</Text> : <Markdown text={message.text} />)}
          {api && <MessageAttachmentList api={api} draftId={draft.id} items={message.attachments} />}
          {answeredQuestions(draft.questions, message.answers).map(answer => <View key={answer.question} style={{ gap: 4 }}><Text style={s.tiny}>{answer.question}</Text><Text selectable style={s.body}>{answer.answer}</Text></View>)}
        </View>)}
        {(error || local.error) && !local.request && <Note tone="error">{error || local.error}</Note>}
        {resource.error && <Note>Connection interrupted. The conversation and latest known round status are kept. Pull to refresh.</Note>}
        {local.request && !busy && <><Note>The previous action has no confirmed receipt. Retrying sends its original body and revision, even if this draft has advanced. {local.error}</Note><Button title={local.request.action === "message" ? "Retry sending reply" : "Retry unconfirmed action"} variant="secondary" onPress={() => void mutate(local.request!.action)} /></>}
        {local.conflict && <Button title="Use latest revision with my kept edits" variant="secondary" disabled={busy} onPress={() => { if (api) rebaseDraftEdits(api, id, draft.revision); setError(null); redraw(value => value + 1); }} />}
        {draft.status === "blocked" && <View style={{ gap: 8 }}>
          {draft.failure?.summary && <Note tone="error">{draft.failure.summary}</Note>}
          {draft.retry?.available === true ? <Button title="Retry round" icon="refresh" variant="secondary" disabled={actionsLocked} onPress={() => void mutate("retry")} /> : <Note>{draft.retry?.reason ?? "This round needs your attention. You can send a clarification below."}</Note>}
          <Text style={s.tiny}>Retry repeats the saved read-only round. It does not add a message or create tasks.</Text>
        </View>}
        <View onLayout={event => { anchors.current.questions = event.nativeEvent.layout.y; }}>
          {draft.status !== "committed" && !!draft.questions.length && api && <><SectionTitle>Questions from the main brain</SectionTitle><BrainstormAnswers key={draft.id} section="questions" scope={api} draft={draft} busy={actionsLocked} onInteract={() => feed.current?.pause()} send={send} /></>}
        </View>
        {draft.status !== "committed" && planContext}
      </>}
    </ConversationFeed>
    <Sheet visible={settings && !!draft} title="Brainstorm details" onClose={() => { if (!lifecycleBusy) { setSettings(false); setConfirmDelete(false); } }}>
      {draft && <>
        <Text style={s.bodyMuted}>One main brain clarifies and plans. No implementation runs before you add the plan to To do.</Text>
        <Text selectable style={s.tiny}>Target branch: {draft.target_branch ?? "Project default"} · Draft revision {draft.revision}</Text>
        {draft.status !== "committed" && <>
          <View style={s.spread}><View style={{ flex: 1, gap: 4 }}><Text style={s.body}>Start cards automatically after adding</Text><Text style={s.tiny}>{draft.autopilot ? "Auto · prerequisites still apply" : "Manual · you start each card"}</Text></View><Switch accessibilityLabel="Start cards automatically after adding to To do" value={draft.autopilot} disabled={actionsLocked} onValueChange={value => void mutate("mode", value)} trackColor={{ true: colors.accent }} /></View>
          <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Automatically fix failed PR checks</Text><Text style={s.tiny}>Inherited by cards when added to To do.</Text></View><Switch accessibilityLabel="Automatically fix failed PR checks" value={draft.ci_autofix !== false} disabled={actionsLocked} onValueChange={value => void mutate("ci", value)} trackColor={{ true: colors.accent }} /></View>
          {/* docs/v2/ideas.md: shown only when the controller sends the draft's idea fields. */}
          {draft.publish_mode !== undefined && <>
            <Text style={s.tiny}>Publish</Text>
            {publishModes.map(mode => <Choice key={mode.id} title={mode.title} subtitle={mode.note} selected={draft.publish_mode === mode.id} onPress={() => { if (!actionsLocked && draft.publish_mode !== mode.id) void mutate("settings", { publish_mode: mode.id }); }} />)}
          </>}
          {draft.publish_mode === "idea_branch" && <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Auto-merge the plan’s pull request</Text><Text style={s.tiny}>Kordlet merges the pull request once its required checks pass.</Text></View><Switch accessibilityLabel="Auto-merge the plan's pull request" value={draft.pr_auto_merge === true} disabled={actionsLocked} onValueChange={value => void mutate("settings", { pr_auto_merge: value })} trackColor={{ true: colors.accent }} /></View>}
          {draft.subagents !== undefined && <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Use subagents</Text><Text style={s.tiny}>Each step may split work across its agent’s own subagents.</Text></View><Switch accessibilityLabel="Use subagents" value={draft.subagents !== false} disabled={actionsLocked} onValueChange={value => void mutate("settings", { subagents: value })} trackColor={{ true: colors.accent }} /></View>}
        </>}
        <Button title="Main brain session details" variant="secondary" onPress={() => router.push({ pathname: "/run/[id]", params: { id: draft.brain_run_id, view: "details" } })} />
        <Text style={s.tiny}>Provider sessions are recorded per round. This draft keeps the conversation together without pretending every round has the same provider session.</Text>
        {deleted ? <Button title="Restore brainstorm" variant="quiet" busy={lifecycleBusy} onPress={() => void lifecycle()} />
          : confirmDelete ? <View style={{ gap: 8 }}>
            <Note>This moves the brainstorm to this project’s Trash and stops a planning round in progress. Its conversation, plan and attachments are kept, and you can restore it from Trash.</Note>
            {error && <Note tone="error">{error}</Note>}
            <Button title="Move brainstorm to Trash" busy={lifecycleBusy} onPress={() => void lifecycle()} />
            <Button title="Keep brainstorm" variant="quiet" disabled={lifecycleBusy} onPress={() => setConfirmDelete(false)} />
          </View>
          : <Button title="Delete brainstorm" variant="quiet" disabled={busy || !!local.request} onPress={() => { setError(null); setConfirmDelete(true); }} />}
      </>}
    </Sheet>
    <Sheet visible={editing && !!draft && draft.status !== "committed"} title="Edit draft plan" onClose={() => { if (!busy) setEditing(false); }}>
      {draft && api && draft.status !== "committed" && <BrainstormPlanEditor key={draft.id} scope={api} id={draft.id} revision={draft.revision} initial={draft.plan} busy={actionsLocked} error={error} save={(plan, revision) => void mutate("save", plan, revision)} />}
    </Sheet>
  </Screen>;
}
