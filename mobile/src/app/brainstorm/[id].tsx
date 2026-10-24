import React, { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import { KeyboardAvoidingView, Platform, RefreshControl, ScrollView, Switch, Text, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { router, useLocalSearchParams } from "expo-router";
import * as Crypto from "expo-crypto";
import { BrainstormAnswers, BrainstormPlanEditor } from "../../components/BrainstormForms";
import { BrainstormReplyActivity, BrainstormSystemNotice } from "../../components/BrainstormActivity";
import { Markdown } from "../../components/Markdown";
import { PlanView } from "../../components/PlanView";
import { Sheet } from "../../components/Sheet";
import { Button, colors, Empty, Loading, Note, Pill, s, Screen, SectionTitle } from "../../components/ui";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { acceptDraftMutation, answeredQuestions, beginDraftMutation, draftEditable, draftEdits, draftEditsVersion, draftLabel, draftRequests, failDraftMutation, observeBrainstorm, rebaseDraftEdits, subscribeDraftEdits } from "../../lib/brainstorm";
import { brainstormActivity, isBrainstormSystemMessage } from "../../lib/brainstormActivity";
import type { DraftMutation } from "../../lib/brainstorm";
import { ApiError } from "../../lib/api";
import { errorMessage } from "../../lib/security";
import type { BrainstormDraft, PlanningPlan } from "../../lib/types";

const disconnectedScope = {};

export default function BrainstormScreen() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useSession();
  const insets = useSafeAreaInsets();
  const loader = useCallback(() => api!.brainstorm(id), [api, id]);
  const resource = useResource(api && id ? loader : undefined, 3000);
  const [error, setError] = useState<string | null>(null), [editing, setEditing] = useState(false);
  const [, redraw] = useState(0);
  const scope = api ?? disconnectedScope;
  const subscribe = useCallback((listener: () => void) => subscribeDraftEdits(scope, id, listener), [scope, id]);
  const snapshot = useCallback(() => draftEditsVersion(scope, id), [scope, id]);
  useSyncExternalStore(subscribe, snapshot, snapshot);
  const local = draftEdits(scope, id), busy = !!local.sending;
  const draft = resource.data && resource.data.revision >= (local.observedDraft?.revision ?? -1) ? resource.data : local.observedDraft;
  useEffect(() => { if (resource.data) observeBrainstorm(scope, id, resource.data); }, [scope, id, resource.data]);
  const activity = draft ? brainstormActivity(draft, local, !!resource.error) : null;
  const actionsLocked = busy || !!local.request || draft?.status === "thinking" || !!activity;
  async function mutate(action: DraftMutation["action"], value?: DraftMutation["value"], baseRevision?: number) {
    if (!api || !draft || !local.request && (draft.status === "thinking" || (local.acknowledgedRoundRevision ?? -1) > draft.revision)) return;
    const request = beginDraftMutation(api, id, { action, revision: baseRevision ?? draft.revision, value });
    if (!request) return;
    setError(null);
    const { revision } = request; action = request.action; value = request.value;
    try {
      const result = await draftRequests.request<BrainstormDraft | { draft: BrainstormDraft }>(api, action, id, { revision, value }, Crypto.randomUUID, key => {
        if (action === "commit") return api.commitBrainstorm(id, revision, key);
        if (action === "retry") return api.retryBrainstorm(id, revision, key);
        if (action === "mode") return api.configureBrainstorm(id, value === true, revision, key);
        if (action === "ci") return api.configureBrainstormCI(id, value === true, revision, key);
        if (action === "save") return api.saveBrainstorm(id, value as PlanningPlan, revision, key);
        return api.answerBrainstorm(id, { ...(value as { text: string; answers: Record<string, string | string[]> }), revision }, key);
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
  return <Screen title="Brainstorming" subtitle={draft ? `${draft.brain_harness === "claude" ? "Claude" : "Codex"} · ${draft.project}` : "Loading draft"} back scroll={false}>
    <KeyboardAvoidingView style={{ flex: 1 }} behavior={Platform.OS === "ios" ? "padding" : Platform.OS === "android" ? "height" : undefined}>
    <ScrollView keyboardShouldPersistTaps="handled" keyboardDismissMode="on-drag" contentContainerStyle={[s.content, { paddingBottom: Math.max(insets.bottom, 20) + 24 }]} refreshControl={<RefreshControl refreshing={resource.loading && !!draft} onRefresh={() => void resource.refresh()} tintColor={colors.accent} />}>
    {!draft ? resource.loading ? <Loading /> : <Empty title="Draft unavailable" text={resource.error ?? "This brainstorm could not be loaded."} /> : <>
      <Pill status={draft.status === "blocked" ? "blocked" : draft.status === "thinking" ? "running" : "idle"} label={draftLabel(draft)} />
      <Text style={[s.cardTitle, { fontSize: 25, lineHeight: 32 }]}>{draft.title}</Text>
      <Note>One main brain clarifies and plans. No implementation runs before you add the plan to To do.</Note>
      <Text style={s.tiny}>Target branch: {draft.target_branch ?? "Project default"} · Draft revision {draft.revision}</Text>
      {(error || local.error) && !local.request && <Note tone="error">{error || local.error}</Note>}
      {resource.error && <Note>Connection interrupted. The conversation and latest known round status are kept. Pull to refresh.</Note>}
      {local.request && !busy && <><Note>The previous action has no confirmed receipt. Retrying sends its original body and revision, even if this draft has advanced. {local.error}</Note><Button title={local.request.action === "message" ? "Retry sending reply" : "Retry unconfirmed action"} variant="secondary" onPress={() => void mutate(local.request!.action)} /></>}
      {local?.conflict && <Button title="Use latest revision with my kept edits" variant="secondary" disabled={busy} onPress={() => { if (api) rebaseDraftEdits(api, id, draft.revision); setError(null); redraw(value => value + 1); }} />}
      <SectionTitle>Conversation</SectionTitle>
      {draft.messages.slice(-30).map((message, index) => isBrainstormSystemMessage(message) ? <BrainstormSystemNotice key={message.id ?? index} message={message} /> : <View key={message.id ?? index} style={{ gap: 8 }}><Text style={s.label}>{message.role === "user" ? "You" : draft.brain_harness === "claude" ? "Claude" : "Codex"}</Text>{!!message.text && (message.role === "user" ? <Text selectable style={s.body}>{message.text}</Text> : <Markdown text={message.text} />)}{answeredQuestions(draft.questions, message.answers).map(answer => <View key={answer.question} style={{ gap: 4 }}><Text style={s.tiny}>{answer.question}</Text><Text selectable style={s.body}>{answer.answer}</Text></View>)}</View>)}
      <BrainstormReplyActivity activity={activity} />
      {draft.status === "blocked" && <View style={{ gap: 8 }}>
        {draft.failure?.summary && <Note tone="error">{draft.failure.summary}</Note>}
        {draft.retry?.available === true ? <Button title="Retry round" icon="refresh" variant="secondary" disabled={actionsLocked} onPress={() => void mutate("retry")} /> : <Note>{draft.retry?.reason ?? "This round needs your attention. You can send a clarification below."}</Note>}
        <Text style={s.tiny}>Retry repeats the saved read-only round. It does not add a message or create tasks.</Text>
      </View>}
      {api && draft.status !== "committed" && <BrainstormAnswers key={draft.id} scope={api} draft={draft} transportBusy={busy} sending={busy && local.request?.action === "message"} busy={actionsLocked} send={(text, answers, revision) => void mutate("message", { text, answers }, revision)} />}
      <PlanView value={draft.plan} pending={draft.status === "thinking"} />
      {draftEditable(draft) && <Button title="Edit plan" icon="settings" variant="secondary" disabled={actionsLocked} onPress={() => { setError(null); setEditing(true); }} />}
      {draft.status !== "committed" && <>
        <View style={s.spread}><View style={{ flex: 1, gap: 4 }}><Text style={s.body}>Start cards automatically after adding</Text><Text style={s.tiny}>{draft.autopilot ? "Auto · prerequisites still apply" : "Manual · you start each card"}</Text></View><Switch accessibilityLabel="Start cards automatically after adding to To do" value={draft.autopilot} disabled={actionsLocked} onValueChange={value => void mutate("mode", value)} trackColor={{ true: colors.accent }} /></View>
        <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Automatically fix failed PR checks</Text><Text style={s.tiny}>Inherited by cards when added to To do.</Text></View><Switch accessibilityLabel="Automatically fix failed PR checks" value={draft.ci_autofix !== false} disabled={actionsLocked} onValueChange={value => void mutate("ci", value)} trackColor={{ true: colors.accent }} /></View>
        <Button title={draft.plan?.tasks.length ? `Add ${draft.plan.tasks.length} ${draft.plan.tasks.length === 1 ? "task" : "tasks"} to To do` : "Add to To do"} icon="check" busy={busy} disabled={!draft.can_commit || actionsLocked} onPress={() => void mutate("commit")} />
        {draft.commit_blocked_reason && <Note>{draft.commit_blocked_reason}</Note>}
        <Text style={s.tiny}>{draft.autopilot ? "Creates Auto To do cards. Eligible cards start after this action; dependent cards wait for verified prerequisites." : "Creates manual To do cards with their prerequisites. Nothing starts automatically."}</Text>
      </>}
      {draft.created_cards.length > 0 && <><SectionTitle>Created To do cards</SectionTitle>{draft.created_cards.map((card, index) => <Button key={card} title={`Open task ${index + 1}`} variant="secondary" onPress={() => router.push({ pathname: "/card/[id]", params: { id: card } })} />)}</>}
      <Button title="Main brain session details" variant="quiet" onPress={() => router.push({ pathname: "/run/[id]", params: { id: draft.brain_run_id, view: "details" } })} />
      <Text style={s.tiny}>Provider sessions are recorded per round. This draft keeps the conversation together without pretending every round has the same provider session.</Text>
    </>}
    </ScrollView>
    </KeyboardAvoidingView>
    <Sheet visible={editing && !!draft} title="Edit draft plan" onClose={() => { if (!busy) setEditing(false); }}>
      {draft && api && <BrainstormPlanEditor key={draft.id} scope={api} id={draft.id} revision={draft.revision} initial={draft.plan} busy={actionsLocked} error={error} save={(plan, revision) => void mutate("save", plan, revision)} />}
    </Sheet>
  </Screen>;
}
