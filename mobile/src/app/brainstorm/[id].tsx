import React, { useCallback, useRef, useState } from "react";
import { RefreshControl, Switch, Text, View } from "react-native";
import { router, useLocalSearchParams } from "expo-router";
import * as Crypto from "expo-crypto";
import { BrainstormAnswers, BrainstormPlanEditor } from "../../components/BrainstormForms";
import { Markdown } from "../../components/Markdown";
import { PlanView } from "../../components/PlanView";
import { Sheet } from "../../components/Sheet";
import { Button, colors, Empty, Loading, Note, Pill, s, Screen, SectionTitle } from "../../components/ui";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { answeredQuestions, draftEditable, draftEdits, draftLabel, draftRequests, rebaseDraftEdits, retainDraftMutation } from "../../lib/brainstorm";
import type { DraftMutation } from "../../lib/brainstorm";
import { ApiError } from "../../lib/api";
import { errorMessage } from "../../lib/security";
import type { PlanningPlan } from "../../lib/types";

export default function BrainstormScreen() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useSession();
  const loader = useCallback(() => api!.brainstorm(id), [api, id]);
  const resource = useResource(api && id ? loader : undefined, 3000);
  const draft = resource.data;
  const [busy, setBusy] = useState(false), [error, setError] = useState<string | null>(null), [editing, setEditing] = useState(false);
  const [, redraw] = useState(0);
  const sending = useRef(false);
  const local = api ? draftEdits(api, id) : undefined;
  async function mutate(action: DraftMutation["action"], value?: DraftMutation["value"], baseRevision?: number) {
    if (!api || !draft || sending.current) return;
    sending.current = true; setBusy(true); setError(null);
    const retained = draftEdits(api, id);
    const request = retainDraftMutation(api, id, { action, revision: baseRevision ?? draft.revision, value });
    delete retained.error;
    const { revision } = request; action = request.action; value = request.value;
    try {
      await draftRequests.request<unknown>(api, action, id, { revision, value }, Crypto.randomUUID, key => {
        if (action === "commit") return api.commitBrainstorm(id, revision, key);
        if (action === "mode") return api.configureBrainstorm(id, value === true, revision, key);
        if (action === "ci") return api.configureBrainstormCI(id, value === true, revision, key);
        if (action === "save") return api.saveBrainstorm(id, value as PlanningPlan, revision, key);
        return api.answerBrainstorm(id, { ...(value as { text: string; answers: Record<string, string | string[]> }), revision }, key);
      });
      delete retained.request; delete retained.error;
      if (action === "message") delete retained.message;
      if (action === "save") delete retained.plan;
      if (action === "save") setEditing(false);
      await resource.refresh();
    } catch (failure) {
      const message = errorMessage(failure); setError(message); retained.error = message;
      if (failure instanceof ApiError && failure.status >= 400 && failure.status < 500 && ![408,429].includes(failure.status)) {
        delete retained.request; retained.conflict = failure.status === 409;
      }
      void resource.refresh();
    } finally { sending.current = false; setBusy(false); redraw(value => value + 1); }
  }
  return <Screen title="Brainstorming" subtitle={draft ? `${draft.brain_harness === "claude" ? "Claude" : "Codex"} · ${draft.project}` : "Loading draft"} back refreshControl={<RefreshControl refreshing={resource.loading && !!draft} onRefresh={() => void resource.refresh()} tintColor={colors.accent} />}>
    {!draft ? resource.loading ? <Loading /> : <Empty title="Draft unavailable" text={resource.error ?? "This brainstorm could not be loaded."} /> : <>
      <Pill status={draft.status === "blocked" ? "blocked" : draft.status === "thinking" ? "running" : "idle"} label={draftLabel(draft)} />
      <Text style={[s.cardTitle, { fontSize: 25, lineHeight: 32 }]}>{draft.title}</Text>
      <Note>One main brain clarifies and plans. No implementation runs before you add the plan to To do.</Note>
      <Text style={s.tiny}>Target branch: {draft.target_branch ?? "Project default"} · Draft revision {draft.revision}</Text>
      {draft.active_job && <Text style={s.bodyMuted}>{draft.active_job.status === "running" ? "Main brain is responding" : "Waiting for the selected main brain"}{draft.active_job.worker_id ? ` · ${draft.active_job.worker_id}` : ""}</Text>}
      {(resource.error || error || local?.error) && <Note tone="error">{error || local?.error || resource.error}</Note>}
      {local?.request && <><Note>The previous action has no confirmed receipt. Retrying sends its original body and revision, even if this draft has advanced.</Note><Button title="Retry unconfirmed action" variant="secondary" busy={busy} onPress={() => void mutate(local.request!.action)} /></>}
      {local?.conflict && <Button title="Use latest revision with my kept edits" variant="secondary" disabled={busy} onPress={() => { if (api) rebaseDraftEdits(api, id, draft.revision); setError(null); redraw(value => value + 1); }} />}
      <SectionTitle>Conversation</SectionTitle>
      {draft.messages.slice(-30).map((message, index) => <View key={message.id ?? index} style={{ gap: 8 }}><Text style={s.label}>{message.role === "user" ? "You" : draft.brain_harness === "claude" ? "Claude" : "Codex"}</Text>{!!message.text && (message.role === "user" ? <Text selectable style={s.body}>{message.text}</Text> : <Markdown text={message.text} />)}{answeredQuestions(draft.questions, message.answers).map(answer => <View key={answer.question} style={{ gap: 4 }}><Text style={s.tiny}>{answer.question}</Text><Text selectable style={s.body}>{answer.answer}</Text></View>)}</View>)}
      {api && draftEditable(draft) && <BrainstormAnswers key={draft.id} scope={api} draft={draft} busy={busy || !!local?.request} send={(text, answers, revision) => void mutate("message", { text, answers }, revision)} />}
      <PlanView value={draft.plan} pending={draft.status === "thinking"} />
      {draftEditable(draft) && <Button title="Edit plan" icon="settings" variant="secondary" disabled={busy || !!local?.request} onPress={() => { setError(null); setEditing(true); }} />}
      {draft.status !== "committed" && <>
        <View style={s.spread}><View style={{ flex: 1, gap: 4 }}><Text style={s.body}>Start cards automatically after adding</Text><Text style={s.tiny}>{draft.autopilot ? "Auto · prerequisites still apply" : "Manual · you start each card"}</Text></View><Switch accessibilityLabel="Start cards automatically after adding to To do" value={draft.autopilot} disabled={busy || !!local?.request || draft.status === "thinking"} onValueChange={value => void mutate("mode", value)} trackColor={{ true: colors.accent }} /></View>
        <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Automatically fix failed PR checks</Text><Text style={s.tiny}>Inherited by cards when added to To do.</Text></View><Switch accessibilityLabel="Automatically fix failed PR checks" value={draft.ci_autofix !== false} disabled={busy || !!local?.request || draft.status === "thinking"} onValueChange={value => void mutate("ci", value)} trackColor={{ true: colors.accent }} /></View>
        <Button title={draft.plan?.tasks.length ? `Add ${draft.plan.tasks.length} ${draft.plan.tasks.length === 1 ? "task" : "tasks"} to To do` : "Add to To do"} icon="check" busy={busy} disabled={!draft.can_commit || draft.status === "thinking" || !!local?.request} onPress={() => void mutate("commit")} />
        {draft.commit_blocked_reason && <Note>{draft.commit_blocked_reason}</Note>}
        <Text style={s.tiny}>{draft.autopilot ? "Creates Auto To do cards. Eligible cards start after this action; dependent cards wait for verified prerequisites." : "Creates manual To do cards with their prerequisites. Nothing starts automatically."}</Text>
      </>}
      {draft.created_cards.length > 0 && <><SectionTitle>Created To do cards</SectionTitle>{draft.created_cards.map((card, index) => <Button key={card} title={`Open task ${index + 1}`} variant="secondary" onPress={() => router.push({ pathname: "/card/[id]", params: { id: card } })} />)}</>}
      <Button title="Main brain session details" variant="quiet" onPress={() => router.push({ pathname: "/run/[id]", params: { id: draft.brain_run_id, view: "details" } })} />
      <Text style={s.tiny}>Provider sessions are recorded per round. This draft keeps the conversation together without pretending every round has the same provider session.</Text>
    </>}
    <Sheet visible={editing && !!draft} title="Edit draft plan" onClose={() => { if (!busy) setEditing(false); }}>
      {draft && api && <BrainstormPlanEditor key={draft.id} scope={api} id={draft.id} revision={draft.revision} initial={draft.plan} busy={busy || !!local?.request} error={error} save={(plan, revision) => void mutate("save", plan, revision)} />}
    </Sheet>
  </Screen>;
}
