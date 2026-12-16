import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import {
  Alert,
  Pressable,
  Text,
  TextInput,
  View,
} from "react-native";
import { router, useLocalSearchParams } from "expo-router";
import * as Crypto from "expo-crypto";
import {
  Button,
  colors,
  Empty,
  Icon,
  Loading,
  Note,
  Pill,
  s,
  Screen,
  SectionTitle,
} from "../../components/ui";
import { useSession } from "../../lib/session";
import { ArtifactEvidence } from "../../components/ArtifactEvidence";
import { SessionEvidence } from "../../components/SessionEvidence";
import { HistorySession } from "../../components/HistorySession";
import { Markdown, RawResponse } from "../../components/Markdown";
import { recoveryActive, recoveryLabel, visibleRecovery } from "../../lib/recovery";
import { RetryAction } from "../../components/RetryAction";
import { RecoveryStatus } from "../../components/RecoveryStatus";
import { CIRecoveryStatus } from "../../components/CIRecoveryStatus";
import { FollowupReceipt } from "../../components/FollowupReceipt";
import { PublicationEvidence } from "../../components/PublicationEvidence";
import { PlanView } from "../../components/PlanView";
import { Sheet } from "../../components/Sheet";
import { ContextSection } from "../../components/ContextSection";
import { ConversationContext, ConversationFeed } from "../../components/ConversationFeed";
import type { ConversationFeedHandle } from "../../components/ConversationFeed";
import { useResource } from "../../lib/useResource";
import { errorMessage } from "../../lib/security";
import { relativeTime } from "../../lib/format";
import type { FollowupKind, Job } from "../../lib/types";
import { StepAttachments } from "../../components/Attachments";
import { conversationMessages, followupState } from "../../lib/conversation";
import { acceptFollowup, actionAvailable, beginFollowup, completionText, editFollowup, failFollowup, followupDraft, subscribeFollowup, hasPublishedTarget, observeRun } from "../../lib/followups";

const stages = [
  ["plan", "Plan"],
  ["implement", "Build"],
  ["test", "Test"],
  ["review", "Review"],
  ["merge", "Merge"],
  ["deploy", "Deploy"],
];
function JobDetail({ job }: { job: Job }) {
  const [open, setOpen] = useState(false);
  return (
    <View style={[s.card, { gap: 10, padding: 16 }]}>
      <Pressable
        accessibilityRole="button"
        accessibilityState={{ expanded: open }}
        onPress={() => setOpen(!open)}
        style={s.spread}
      >
        <View style={{ flex: 1, gap: 7 }}>
          <Text style={s.cardTitle}>{job.title}</Text>
          <View style={s.row}>
            <Text style={s.tiny}>
              {job.stage} · attempt {job.attempt}
            </Text>
            {job.harness && <Text style={s.tiny}>{job.harness}</Text>}
          </View>
        </View>
        <Icon name={open ? "close" : "plus"} size={17} color={colors.muted} />
      </Pressable>
      <Pill status={job.status} />
      <StepAttachments job={job} />
      {open && (
        <View style={{ gap: 10 }}>
          {job.result?.summary ? (
            <Markdown text={job.result.summary} />
          ) : (
            <Text style={s.tiny}>No completed result has been recorded.</Text>
          )}
          {job.worker_id && (
            <Text selectable style={s.tiny}>
              Machine: {job.worker_id}
            </Text>
          )}
          {job.result?.session_id && !job.result?.data?.session && (
            <Text selectable style={s.monospaced}>
              Session: {job.result.session_id}
            </Text>
          )}
          {job.result?.data?.session && <SessionEvidence session={job.result.data.session} screenshots={job.result.data.session_screenshots} />}
          {job.result?.data?.git?.head && (
            <Text selectable style={s.monospaced}>
              Snapshot: {job.result.data.git.head}
            </Text>
          )}
          {job.result?.data?.commands?.map((command, i) => (
            <View key={i}>
              <Text style={s.tiny}>
                Command {i + 1} · exit {command.returncode}
              </Text>
              <Text selectable style={s.monospaced}>
                {command.argv.join(" ")}
              </Text>
            </View>
          ))}
          {job.result?.data?.health && (
            <Text style={s.tiny}>
              Health check: {job.result.data.health.ok ? "Passed" : "Failed"}
              {job.result.data.health.status
                ? ` (${job.result.data.health.status})`
                : ""}
            </Text>
          )}
          {job.result && <RawResponse text={JSON.stringify(job.result, null, 2)} label="Raw result details" />}
        </View>
      )}
    </View>
  );
}

export default function RunScreen() {
  const params = useLocalSearchParams<{ id: string; view?: string; card?: string }>();
  const id = typeof params.id === "string" ? params.id : "";
  const { api } = useSession();
  const loader = useCallback(() => api!.run(id), [api, id]);
  const resource = useResource(api && id ? loader : undefined, 3000);
  const [details, setDetails] = useState(params.view === "details"), [actions, setActions] = useState(false);
  const [detachedScope] = useState(() => ({}));
  const scope = api ?? detachedScope;
  const getDraft = useCallback(() => followupDraft(scope, id), [scope, id]);
  const subscribe = useCallback((listener: () => void) => subscribeFollowup(scope, id, listener), [scope, id]);
  const draft = useSyncExternalStore(subscribe, getDraft, getDraft);
  const data = resource.data && (!draft.observedRun || Date.parse(resource.data.updated_at) >= Date.parse(draft.observedRun.updated_at)) ? resource.data : draft.observedRun;
  useEffect(() => { if (resource.data) observeRun(scope, id, resource.data); }, [scope, id, resource.data]);
  useEffect(() => {
    if (data?.kind === "brainstorm" && data.brainstorm_id && params.view !== "details") router.replace({ pathname: "/brainstorm/[id]", params: { id: data.brainstorm_id } });
  }, [data?.kind, data?.brainstorm_id, params.view]);
  const { text, sending: busy, submittedJob } = draft;
  const setText = (value: string) => editFollowup(scope, id, value);
  const [failure, setFailure] = useState<string | null>(null);
  const feed = useRef<ConversationFeedHandle>(null), anchors = useRef({ plan: 0, progress: 0 });
  const refresh = resource.refresh;
  const history = data?.kind === "session_history";
  async function send(quick?: string, kind: FollowupKind = history ? "question" : "auto") {
    const message = quick ?? text.trim();
    if (!message || !api) return;
    const request = beginFollowup(api, id, message, kind, Crypto.randomUUID);
    if (!request) return;
    // Resume on the explicit action, not on its delayed acknowledgement: the
    // person may start reading earlier messages while the POST is in flight.
    feed.current?.latest(); setActions(false); setFailure(null);
    try {
      const result = await api.message(id, message, request.key, kind);
      acceptFollowup(api, id, request.signature, result.message, result.job?.id, quick === undefined ? text : undefined);
      void refresh();
    } catch (cause) { failFollowup(api, id, errorMessage(cause)); }
  }
  function stop() {
    Alert.alert("Stop this run?", "Your team will stop its current work. Recorded results and local changes are retained for inspection.", [
      { text: "Keep working", style: "cancel" },
      { text: "Stop run", style: "destructive", onPress: () => { void (async () => { try { await api?.cancel(id); await refresh(); } catch (cause) { setFailure(errorMessage(cause)); } })(); } },
    ]);
  }
  const terminal = data && ["completed", "failed", "blocked", "cancelled"].includes(data.status) && !recoveryActive(data.recovery);
  const mergeTarget = data?.followup_actions?.merge?.target_branch ?? data?.target_branch;
  const messages = data ? conversationMessages(data) : [];
  const answers = data?.jobs.filter(job => job.stage === "answer") ?? [];
  const pending = answers.filter(job => ["queued", "running"].includes(job.status) || job.dispatch?.reason === "automatic_recovery_waiting");
  const pendingState = pending.length ? followupState(pending[pending.length - 1]) : null;
  const cardId = params.card ?? data?.card_id ?? data?.source_card_id;
  return <Screen title={history ? "Session questions" : "Conversation"} subtitle={data?.project ?? "Loading run"} back scroll={false}
    action={data && !terminal ? <Pressable accessibilityRole="button" accessibilityLabel="Stop run" onPress={stop} style={s.iconButton}><Icon name="stop" color={colors.red} size={18} /></Pressable> : <View style={{ width: 20 }} />}>
    <ConversationFeed ref={feed} scope={scope} conversationKey={`run:${id}`} ready={!!data} refreshing={resource.loading && !!data} refresh={() => void refresh()}
      header={data && <ConversationContext title={data.idea}>
        <View style={s.spread}>
          <Pill status={history ? "idle" : data.status} label={history ? "Imported history · unverified" : data.recovery?.status !== "recovered" && recoveryLabel(data.recovery) ? recoveryLabel(data.recovery)! : data.completion || data.publication?.status === "merged" ? completionText(data.completion, data.publication) : undefined} />
          <View style={[s.row, { gap: 4, flexWrap: "wrap" }]}>
            {!history && <Button title="Plan" variant="quiet" onPress={() => feed.current?.to(anchors.current.plan)} style={{ minHeight: 44, paddingVertical: 4 }} />}
            <Button title="Progress" variant="quiet" onPress={() => feed.current?.to(anchors.current.progress)} style={{ minHeight: 44, paddingVertical: 4 }} />
            <Button title="Details" variant="quiet" onPress={() => setDetails(true)} style={{ minHeight: 44, paddingVertical: 4 }} />
          </View>
        </View>
      </ConversationContext>}
      composer={data && data.kind !== "brainstorm" ? <>
        {(busy || pendingState) && <Text accessibilityLiveRegion="polite" style={s.tiny}>{busy ? "Sending your message…" : pendingState?.title}</Text>}
        {(failure || draft.error) && <Text style={[s.tiny, { color: colors.red }]} numberOfLines={2}>{failure || draft.error}</Text>}
        {submittedJob && !answers.some(job => job.id === submittedJob) && <Text style={s.tiny}>Question saved. Loading its status…</Text>}
        <View style={[s.row, { alignItems: "flex-end" }]}>
          <Pressable accessibilityRole="button" accessibilityLabel="Conversation actions" onPress={() => setActions(true)} style={s.iconButton}><Icon name="plus" size={20} /></Pressable>
          <TextInput accessibilityLabel={history ? "Ask about this session" : "Ask about this run"} value={text} onChangeText={setText} placeholder={history ? "Ask about this session…" : "Reply or ask about the work…"} placeholderTextColor={colors.muted} multiline maxLength={12000} style={[s.input, { flex: 1, minHeight: 48, maxHeight: 112, textAlignVertical: "top" }]} />
          <Button title={history ? "Ask" : "Send"} icon="send" onPress={() => void send()} busy={busy} disabled={!text.trim()} style={{ paddingHorizontal: 12 }} />
        </View>
      </> : undefined}>
      {!data ? resource.loading ? <Loading /> : <Empty title="Run unavailable" text={resource.error ?? "This run could not be loaded."} icon="runs" /> : <>
        {history ? <HistorySession origin={data.origin} collapsible /> : <>
          {data.kind === "brainstorm" && data.brainstorm_id && <Button title="Open brainstorming conversation" variant="secondary" onPress={() => router.replace({ pathname: "/brainstorm/[id]", params: { id: data.brainstorm_id! } })} />}
          <View onLayout={event => { anchors.current.plan = event.nativeEvent.layout.y; }}>
            <ContextSection title="Plan" hint={data.plan?.tasks.length ? `${data.plan.tasks.length} tasks` : "Recorded main-brain plan"} onOpen={() => feed.current?.pause()} preview={<Text style={s.bodyMuted} numberOfLines={3}>{data.plan?.summary || "The main brain’s plan appears here."}</Text>}>
              <PlanView value={data.plan} pending={["queued", "planning"].includes(data.status)} />
            </ContextSection>
          </View>
        </>}
        <View onLayout={event => { anchors.current.progress = event.nativeEvent.layout.y; }}>
          <ContextSection title="Progress" hint={history ? "Recorded session and question status" : `${data.completion || data.publication?.status === "merged" ? completionText(data.completion, data.publication) : data.status.replace(/_/g, " ")} · ${relativeTime(data.updated_at)}`} onOpen={() => feed.current?.pause()} preview={<Text style={s.bodyMuted} numberOfLines={2}>{data.summary || "Recorded worker progress and evidence."}</Text>}>
            {!history && <Text selectable style={s.tiny}>Target branch: {data.target_branch ?? data.followup_actions?.merge.target_branch ?? "Not selected"}</Text>}
            {!history && <PublicationEvidence receipt={data.publication} />}
            {!history && <View style={[s.row, { flexWrap: "wrap", gap: 7 }]}>{stages.filter(([key]) => data.completion_action === "verify" ? !["merge", "deploy"].includes(key) : data.completion_action === "merge" ? key !== "deploy" : true).map(([key, title]) => {
              const jobs = data.jobs.filter(job => job.stage === key), job = jobs[jobs.length - 1];
              return <Pill key={key} status={job?.status ?? "idle"} label={`${title} · ${job?.status ?? "waiting"}`} />;
            })}</View>}
            <RecoveryStatus recovery={visibleRecovery(data)} runId={data.id} refresh={refresh} allowRepair={!history} onHistory={() => setDetails(true)} />
            {!history && !data.task_deleted && !data.restore_paused && <CIRecoveryStatus recovery={data.ci_recovery} runId={data.id} onActivity={() => setDetails(true)} />}
            <RetryAction recovery={data.recovery} runId={data.id} retry={data.retry} refresh={refresh} />
            {data.summary && !history && <Markdown text={data.summary} />}
            {cardId && <Button title="Task controls" variant="secondary" onPress={() => router.push({ pathname: "/card/[id]", params: { id: cardId } })} />}
            {data.artifacts?.some(item => item.kind === "image") && <Button title={`View captures · ${data.artifacts.filter(item => item.kind === "image").length}`} variant="secondary" onPress={() => setDetails(true)} />}
          </ContextSection>
        </View>
        {!messages.length && data.summary && !history && <View style={{ gap: 8 }}><Text style={s.label}>KORDLET</Text><Markdown text={data.summary} /></View>}
        {messages.slice(-50).map((message, index) => <View key={message.id ?? index} style={{ gap: 8 }}>
          <View style={s.spread}><Text style={[s.label, { color: message.role === "user" ? colors.accent : colors.green }]}>{message.role === "user" ? "You" : message.source === "controller_evidence" ? "Recorded evidence" : message.role === "system" ? "Run status" : "Kordlet"}</Text><Text style={s.tiny}>{relativeTime(message.created_at)}</Text></View>
          <View style={message.role === "user" ? { backgroundColor: colors.soft, padding: 14, borderRadius: 10 } : undefined}>
            {message.role === "user" ? <Text selectable style={s.body}>{message.text}</Text> : <Markdown text={message.text} />}
            {message.action && <FollowupReceipt action={message.action} />}
            {message.role !== "user" && message.job_id && <RetryAction recovery={data.recovery} runId={data.id} retry={answers.find(job => job.id === message.job_id)?.retry ?? (data.retry?.job_id === message.job_id ? data.retry : undefined)} refresh={refresh} />}
          </View>
        </View>)}
        {messages.length > 50 && <Text style={s.tiny}>Showing the latest 50 messages.</Text>}
        {draft.receipt?.action && !messages.some(message => message.action && (message.id && message.id === draft.receipt?.id || JSON.stringify(message.action) === JSON.stringify(draft.receipt?.action))) && <FollowupReceipt action={draft.receipt.action} />}
        {busy && <Text accessibilityLiveRegion="polite" style={s.bodyMuted}>Sending your message…</Text>}
        {answers.map(job => {
          if (job.dispatch?.reason !== "automatic_recovery_waiting" && !["queued", "running"].includes(job.status) && messages.some(message => message.job_id === job.id)) return null;
          const status = followupState(job);
          return status ? <View key={job.id} accessibilityLiveRegion="polite" style={{ gap: 8 }}><Text style={[s.body, { fontWeight: "600", color: status.error ? colors.red : colors.ink }]}>{status.title}</Text><Note tone={status.error ? "error" : undefined}>{status.detail}</Note>{status.error && <><RetryAction recovery={data.recovery} runId={data.id} retry={job.retry ?? (data.retry?.job_id === job.id ? data.retry : undefined)} refresh={refresh} /><Button title="View worker details" variant="quiet" onPress={() => setDetails(true)} /></>}</View> : null;
        })}
        {resource.error && <Note>Connection interrupted. Showing the latest known conversation. Pull to refresh.</Note>}
      </>}
    </ConversationFeed>
    <Sheet visible={details && !!data} title={history ? "Session details" : "Work details"} onClose={() => setDetails(false)}>
      {data && <>
        {!history && <ArtifactEvidence run={data} />}
        {cardId && <Button title="Task controls" variant="secondary" onPress={() => { setDetails(false); router.push({ pathname: "/card/[id]", params: { id: cardId } }); }} />}
        {data.jobs.filter(job => !history || job.stage === "answer").map(job => <JobDetail key={job.id} job={job} />)}
        <SectionTitle>{history ? "Question activity" : "Decision trail"}</SectionTitle>
        {data.events.slice(-40).reverse().map(event => <View key={event.id} style={{ gap: 4, paddingVertical: 7 }}><Text style={s.bodyMuted}>{event.kind.replace(/[._]/g, " ")}</Text><Text style={s.tiny}>{relativeTime(event.created_at)}</Text>{typeof event.data.reason === "string" && <Text style={s.tiny}>{event.data.reason}</Text>}{typeof event.data.worker_id === "string" && <Text style={s.tiny}>{event.data.worker_id}</Text>}</View>)}
        <Text selectable style={s.monospaced}>{history ? "Conversation" : "Run"} {data.id}</Text>
      </>}
    </Sheet>
    <Sheet visible={actions && !!data} title="Conversation actions" onClose={() => setActions(false)}>
      {data && <>
        <Button title="Summary" variant="secondary" onPress={() => void send(history ? "Summarize this session." : "summary")} disabled={busy} />
        <Button title="Full details" variant="secondary" onPress={() => void send(history ? "What did this session discuss?" : "details")} disabled={busy} />
        <Button title="New task" variant="secondary" disabled={busy || !text.trim() || !actionAvailable(data.followup_actions?.task)} onPress={() => void send(undefined, "task")} />
        {actionAvailable(data.followup_actions?.merge) && !hasPublishedTarget(data, mergeTarget) && <Button title="Merge verified result" variant="secondary" disabled={busy} onPress={() => void send("Merge the verified result into its configured target branch.", "merge")} />}
        {actionAvailable(data.followup_actions?.merge) && mergeTarget && mergeTarget !== data.target_branch && <Text selectable style={s.tiny}>Merge destination: {mergeTarget}</Text>}
        {!actionAvailable(data.followup_actions?.task) && data.followup_actions?.task.reason && <Note>New task: {data.followup_actions.task.reason}</Note>}
        {!actionAvailable(data.followup_actions?.merge) && data.followup_actions?.merge.reason && <Note>Merge: {data.followup_actions.merge.reason}</Note>}
        <Text style={s.tiny}>{history ? "Ask uses private context without tools. New task is a separate, explicit request when available." : "Chat handles questions and clear action requests. New task starts new work. Merge requests need a verified result."}</Text>
      </>}
    </Sheet>
  </Screen>;
}
