import React, { useCallback, useRef, useState, useSyncExternalStore } from "react";
import {
  Alert,
  KeyboardAvoidingView,
  Platform,
  Pressable,
  RefreshControl,
  ScrollView,
  Text,
  TextInput,
  View,
} from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { useLocalSearchParams } from "expo-router";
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
import { useResource } from "../../lib/useResource";
import { errorMessage } from "../../lib/security";
import { relativeTime } from "../../lib/format";
import type { FollowupKind, Job } from "../../lib/types";
import { conversationMessages, followupState } from "../../lib/conversation";
import { acceptFollowup, actionAvailable, beginFollowup, completionText, editFollowup, failFollowup, followupDraft, subscribeFollowup, hasPublishedTarget } from "../../lib/followups";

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
          {job.result?.data?.session && <SessionEvidence session={job.result.data.session} />}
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
  const params = useLocalSearchParams<{ id: string; view?: string }>();
  const id = typeof params.id === "string" ? params.id : "";
  const { api } = useSession();
  const loader = useCallback(() => api!.run(id), [api, id]);
  const { data, error, loading, refresh } = useResource(
    api && id ? loader : undefined,
    3000,
  );
  const [tab, setTab] = useState<"conversation" | "details">(params.view === "details" ? "details" : "conversation");
  const [detachedScope] = useState(() => ({}));
  const scope = api ?? detachedScope;
  const getDraft = useCallback(() => followupDraft(scope, id), [scope, id]);
  const subscribe = useCallback((listener: () => void) => subscribeFollowup(scope, id, listener), [scope, id]);
  const draft = useSyncExternalStore(subscribe, getDraft, getDraft);
  const { text, sending: busy, submittedJob } = draft;
  const setText = (value: string) => editFollowup(scope, id, value);
  const [failure, setFailure] = useState<string | null>(null);
  const scroll = useRef<React.ElementRef<typeof ScrollView>>(null);
  const followBottom = useRef(false);
  async function send(quick?: string, kind: FollowupKind = history ? "question" : "auto") {
    const message = quick ?? text.trim();
    if (!message || !api) return;
    const request = beginFollowup(api, id, message, kind, Crypto.randomUUID);
    if (!request) return;
    setFailure(null);
    try {
      const result = await api.message(id, message, request.key, kind);
      acceptFollowup(api, id, request.signature, result.message, result.job?.id, quick === undefined ? text : undefined);
      followBottom.current = true;
      setTab("conversation");
      void refresh();
    } catch (cause) {
      failFollowup(api, id, errorMessage(cause));
    }
  }
  function stop() {
    Alert.alert(
      "Stop this run?",
      "Your team will stop its current work. Recorded results and local changes are retained for inspection.",
      [
        { text: "Keep working", style: "cancel" },
        {
          text: "Stop run",
          style: "destructive",
          onPress: () => {
            void (async () => {
              try {
                await api?.cancel(id);
                await refresh();
              } catch (cause) {
                setFailure(errorMessage(cause));
              }
            })();
          },
        },
      ],
    );
  }
  const terminal =
    data &&
    ["completed", "failed", "blocked", "cancelled"].includes(data.status) && !recoveryActive(data.recovery);
  const history = data?.kind === "session_history";
  const mergeTarget = data?.followup_actions?.merge?.target_branch ?? data?.target_branch;
  const messages = data ? conversationMessages(data) : [];
  const answers = data?.jobs.filter((job) => job.stage === "answer") ?? [];
  return (
    <Screen
      title={history ? "Session questions" : "The work"}
      subtitle={data?.project ?? "Loading run"}
      back
      scroll={false}
      action={
        data && !terminal ? (
          <Pressable
            accessibilityRole="button"
            accessibilityLabel="Stop run"
            onPress={stop}
            style={s.iconButton}
          >
            <Icon name="stop" color={colors.red} size={18} />
          </Pressable>
        ) : (
          <View style={{ width: 20 }} />
        )
      }
    >
      <KeyboardAvoidingView
        style={{ flex: 1 }}
        behavior={Platform.OS === "ios" ? "padding" : undefined}
      >
        <ScrollView
          ref={scroll}
          keyboardShouldPersistTaps="handled"
          refreshControl={
            <RefreshControl
              refreshing={loading && !!data}
              onRefresh={() => {
                void refresh();
              }}
              tintColor={colors.accent}
            />
          }
          onScroll={(event) => {
            const { layoutMeasurement, contentOffset, contentSize } =
              event.nativeEvent;
            followBottom.current =
              layoutMeasurement.height + contentOffset.y >=
              contentSize.height - 90;
          }}
          scrollEventThrottle={100}
          onContentSizeChange={() => {
            if (followBottom.current)
              scroll.current?.scrollToEnd({ animated: false });
          }}
          contentContainerStyle={{ padding: 23, paddingBottom: 30, gap: 17 }}
        >
          {!data ? (
            loading ? (
              <Loading />
            ) : (
              <Empty
                title="Run unavailable"
                text={error ?? "This run could not be loaded."}
                icon="runs"
              />
            )
          ) : (
            <>
              <View style={s.spread}>
                <Pill status={history ? "idle" : data.status} label={history ? "Imported history · unverified" : data.recovery?.status !== "recovered" && recoveryLabel(data.recovery) ? recoveryLabel(data.recovery)! : data.completion || data.publication?.status === "merged" ? completionText(data.completion, data.publication) : undefined} />
                <Text style={s.tiny}>{relativeTime(data.updated_at)}</Text>
              </View>
              <Text
                style={{
                  fontSize: 26,
                  lineHeight: 33,
                  letterSpacing: -0.8,
                  fontWeight: "500",
                  color: colors.ink,
                }}
              >
                {data.idea}
              </Text>
              {!history && <Text selectable style={s.bodyMuted}>Target branch: {data.target_branch ?? data.followup_actions?.merge.target_branch ?? "Not selected"}</Text>}
              {!history && <PublicationEvidence receipt={data.publication} />}
              {!history && <PlanView value={data.plan} pending={["queued", "planning"].includes(data.status)} />}
              <RecoveryStatus recovery={visibleRecovery(data)} runId={data.id} refresh={refresh} allowRepair={!history} onHistory={() => { setTab("details"); scroll.current?.scrollTo({ y: 0, animated: true }); }} />
              {!history && !data.task_deleted && !data.restore_paused && <CIRecoveryStatus recovery={data.ci_recovery} runId={data.id} onActivity={() => { setTab("details"); scroll.current?.scrollTo({ y: 0, animated: true }); }} />}
              <RetryAction recovery={data.recovery} runId={data.id} retry={data.retry} refresh={refresh} />
              {history ? <HistorySession origin={data.origin} collapsible /> : <ScrollView
                horizontal
                showsHorizontalScrollIndicator={false}
                contentContainerStyle={{ gap: 8, paddingVertical: 2 }}
              >
                {stages.filter(([key]) => data.completion_action === "verify" ? !["merge", "deploy"].includes(key) : data.completion_action === "merge" ? key !== "deploy" : true).map(([key, title], index) => {
                  const jobs = data.jobs.filter((job) => job.stage === key);
                  const latest = jobs[jobs.length - 1];
                  const status = latest?.status;
                  const passed = status === "succeeded";
                  const active = status === "running";
                  return (
                    <View
                      key={key}
                      style={{
                        minWidth: 66,
                        borderWidth: 1,
                        borderColor: active ? "#CB9A73" : colors.line,
                        backgroundColor: passed
                          ? colors.greenSoft
                          : active
                            ? colors.accentSoft
                            : colors.surface,
                        borderRadius: 9,
                        padding: 11,
                        gap: 6,
                      }}
                    >
                      <Text
                        style={{
                          color: passed ? colors.green : colors.muted,
                          fontSize: 10,
                        }}
                      >
                        {passed ? "✓" : String(index + 1).padStart(2, "0")}
                      </Text>
                      <Text
                        style={{
                          color: colors.ink,
                          fontSize: 11,
                          fontWeight: "500",
                        }}
                      >
                        {title}
                      </Text>
                    </View>
                  );
                })}
              </ScrollView>}
              {data.summary && !history && (
                <View
                  style={{
                    borderLeftWidth: 2,
                    borderLeftColor: colors.accent,
                    paddingLeft: 14,
                  }}
                >
                  <Markdown text={data.summary} />
                </View>
              )}
              {tab === "conversation" && data.artifacts?.some(item => item.kind === "image") && (
                <Button title={`View captures · ${data.artifacts.filter(item => item.kind === "image").length}`} variant="secondary" onPress={() => { setTab("details"); followBottom.current = false; scroll.current?.scrollTo({ y: 0, animated: true }); }} />
              )}
              <View
                style={{
                  flexDirection: "row",
                  borderBottomWidth: 1,
                  borderBottomColor: colors.line,
                  gap: 24,
                  marginTop: 5,
                }}
              >
                {(["conversation", "details"] as const).map((item) => (
                  <Pressable
                    key={item}
                    accessibilityRole="tab"
                    accessibilityState={{ selected: tab === item }}
                    onPress={() => {
                      setTab(item);
                      followBottom.current = false;
                    }}
                    style={{
                      borderBottomWidth: 2,
                      borderBottomColor:
                        tab === item ? colors.accent : "transparent",
                      paddingBottom: 13,
                      paddingTop: 6,
                    }}
                  >
                    <Text
                      style={{
                        color: tab === item ? colors.ink : colors.muted,
                        fontSize: 13,
                        fontWeight: "600",
                      }}
                    >
                      {item === "conversation"
                        ? "Conversation"
                        : `Details · ${data.jobs.length}`}
                    </Text>
                  </Pressable>
                ))}
              </View>
              {error && <Note tone="error">{error}</Note>}
              {tab === "conversation" ? (
                <View style={{ gap: 24 }}>
                  {messages.slice(-50).map((message, i) => (
                    <View key={message.id ?? i} style={{ gap: 8 }}>
                      <View style={s.spread}>
                        <Text
                          style={[
                            s.label,
                            {
                              color:
                                message.role === "user"
                                  ? colors.accent
                                  : colors.green,
                            },
                          ]}
                        >
                          {message.role === "user" ? "You" : message.source === "controller_evidence" ? "Recorded evidence" : message.role === "system" ? "Run status" : "Kordlet"}
                        </Text>
                        <Text style={s.tiny}>
                          {relativeTime(message.created_at)}
                        </Text>
                      </View>
                      <View
                        style={
                          message.role === "user"
                            ? {
                                backgroundColor: colors.soft,
                                padding: 14,
                                borderRadius: 10,
                              }
                            : undefined
                        }
                      >
                        {message.role === "user" ? <Text selectable style={s.body}>{message.text}</Text> : <Markdown text={message.text} />}
                        {message.action && <FollowupReceipt action={message.action} />}
                        {message.role !== "user" && message.job_id && <RetryAction recovery={data.recovery} runId={data.id} retry={answers.find((job)=>job.id===message.job_id)?.retry ?? (data.retry?.job_id===message.job_id ? data.retry : undefined)} refresh={refresh} />}
                      </View>
                    </View>
                  ))}
                  {messages.length > 50 && (
                    <Text style={s.tiny}>Showing the latest 50 messages.</Text>
                  )}
                  {draft.receipt?.action && !messages.some((message) => message.action && (message.id && message.id === draft.receipt?.id || JSON.stringify(message.action) === JSON.stringify(draft.receipt?.action))) && <FollowupReceipt action={draft.receipt.action} />}
                  {answers.map((job) => {
                    if (job.dispatch?.reason !== "automatic_recovery_waiting" && !["queued", "running"].includes(job.status) && messages.some((message) => message.job_id === job.id)) return null;
                    const status = followupState(job);
                    return status ? (
                      <View key={job.id} accessibilityLiveRegion="polite" style={{ gap: 8 }}>
                        <Text style={[s.body, { fontWeight: "600", color: status.error ? colors.red : colors.ink }]}>{status.title}</Text>
                        <Note tone={status.error ? "error" : undefined}>{status.detail}</Note>
                        {status.error && <><RetryAction recovery={data.recovery} runId={data.id} retry={job.retry ?? (data.retry?.job_id === job.id ? data.retry : undefined)} refresh={refresh} /><Button title="View worker details" variant="quiet" onPress={() => setTab("details")} /></>}
                      </View>
                    ) : null;
                  })}
                </View>
              ) : (
                <View style={{ gap: 14 }}>
                  {!history && <ArtifactEvidence run={data} />}
                  {data.jobs.filter((job) => !history || job.stage === "answer").map((job) => (
                    <JobDetail key={job.id} job={job} />
                  ))}
                  <SectionTitle>{history ? "Question activity" : "Decision trail"}</SectionTitle>
                  {data.events
                    .slice(-40)
                    .reverse()
                    .map((event) => (
                      <View
                        key={event.id}
                        style={{
                          flexDirection: "row",
                          gap: 12,
                          paddingVertical: 7,
                        }}
                      >
                        <View style={{ paddingTop: 6 }}>
                          <View
                            style={[s.dot, { backgroundColor: colors.muted }]}
                          />
                        </View>
                        <View style={{ flex: 1, gap: 4 }}>
                          <Text style={{ color: colors.ink, fontSize: 12 }}>
                            {event.kind.replace(/[._]/g, " ")}
                          </Text>
                          <Text style={s.tiny}>
                            {relativeTime(event.created_at)}
                          </Text>
                          {typeof event.data.reason === "string" && (
                            <Text style={s.tiny}>{event.data.reason}</Text>
                          )}
                          {typeof event.data.worker_id === "string" && (
                            <Text style={s.tiny}>{event.data.worker_id}</Text>
                          )}
                        </View>
                      </View>
                    ))}
                  <Text selectable style={s.monospaced}>
                    {history ? "Conversation" : "Run"} {data.id}
                  </Text>
                </View>
              )}
            </>
          )}
        </ScrollView>
        {data && (
          <SafeAreaView
            edges={["bottom"]}
            style={{
              backgroundColor: colors.surface,
              borderTopWidth: 1,
              borderTopColor: colors.line,
            }}
          >
            <View
              style={{
                paddingHorizontal: 20,
                paddingTop: 10,
                paddingBottom: 12,
                gap: 8,
              }}
            >
              {(failure || draft.error) && <Note tone="error">{failure || draft.error}</Note>}
              {submittedJob && !answers.some((job) => job.id === submittedJob) && <Text style={s.tiny}>Question saved. Loading its status…</Text>}
              <View style={s.row}>
                <Button
                  title="Summary"
                  variant="quiet"
                  onPress={() => {
                    void send(history ? "Summarize this session." : "summary");
                  }}
                  disabled={busy}
                  style={{ minHeight: 44, paddingVertical: 4 }}
                />
                <Button
                  title="Full details"
                  variant="quiet"
                  onPress={() => {
                    void send(history ? "What did this session discuss?" : "details");
                  }}
                  disabled={busy}
                  style={{ minHeight: 44, paddingVertical: 4 }}
                />
              </View>
              <View style={[s.row, { alignItems: "flex-end" }]}>
                <TextInput
                  accessibilityLabel={history ? "Ask about this session" : "Ask about this run"}
                  value={text}
                  onChangeText={setText}
                  placeholder={history ? "Ask about this session…" : "Ask about the work…"}
                  placeholderTextColor="#8D9487"
                  multiline
                  maxLength={12000}
                  style={[
                    s.input,
                    {
                      flex: 1,
                      minHeight: 48,
                      maxHeight: 120,
                      fontSize: 14,
                      paddingTop: 13,
                    },
                  ]}
                />
                <Button
                  title={history ? "Ask" : "Chat"}
                  icon="send"
                  onPress={() => {
                    void send();
                  }}
                  busy={busy}
                  disabled={!text.trim()}
                  style={{ paddingHorizontal: 13 }}
                />
              </View>
              <View style={[s.row, { flexWrap: "wrap" }]}>
                <Button title="New task" variant="secondary" disabled={busy || !text.trim() || !actionAvailable(data.followup_actions?.task)} onPress={() => { void send(undefined, "task"); }} />
                {actionAvailable(data.followup_actions?.merge) && !hasPublishedTarget(data, mergeTarget) && <Button title="Merge verified result" variant="secondary" disabled={busy} onPress={() => { void send("Merge the verified result into its configured target branch.", "merge"); }} />}
              </View>
              {actionAvailable(data.followup_actions?.merge) && mergeTarget && mergeTarget !== data.target_branch && <Text selectable style={s.tiny}>Merge destination: {mergeTarget}</Text>}
              {!actionAvailable(data.followup_actions?.task) && data.followup_actions?.task.reason && <Text style={s.tiny}>New task: {data.followup_actions.task.reason}</Text>}
              {!actionAvailable(data.followup_actions?.merge) && data.followup_actions?.merge.reason && <Text style={s.tiny}>Merge: {data.followup_actions.merge.reason}</Text>}
              <Text
                style={{ color: colors.muted, fontSize: 12, lineHeight: 18 }}
              >
                {history ? "Ask uses private context without tools. New task is a separate, explicit request when available." : "Chat handles questions and clear action requests. New task starts new work. Merge requests need a verified result."}
              </Text>
            </View>
          </SafeAreaView>
        )}
      </KeyboardAvoidingView>
    </Screen>
  );
}
