import React, { useCallback, useRef, useState } from "react";
import { Pressable, RefreshControl, Switch, Text, View } from "react-native";
import * as Crypto from "expo-crypto";
import { router, useLocalSearchParams } from "expo-router";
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
import { Sheet } from "../../components/Sheet";
import { CardForm } from "../../components/CardForm";
import { ExternalSession } from "../../components/ExternalSession";
import { HistorySession } from "../../components/HistorySession";
import { RetryAction } from "../../components/RetryAction";
import { RecoveryStatus } from "../../components/RecoveryStatus";
import { visibleRecovery } from "../../lib/recovery";
import { CIRecoveryStatus } from "../../components/CIRecoveryStatus";
import { ArtifactEvidence } from "../../components/ArtifactEvidence";
import { PublicationEvidence } from "../../components/PublicationEvidence";
import { PlanView } from "../../components/PlanView";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { activityLabel, completionLabel, laneDescriptions, laneNames } from "../../lib/board";
import { errorMessage } from "../../lib/security";
import { relativeTime } from "../../lib/format";
import { firstAgentEvidence } from "../../lib/evidence";
import type { CardAttachment, CardDraft, Lane } from "../../lib/types";
import { observeTask, requestTaskLifecycle } from "../../lib/taskLifecycle";
import { waitSkip } from "../../lib/dependencies";
import { CardAttachmentList } from "../../components/Attachments";
import { ComputerUseSection } from "../../components/ComputerUseSection";
import { attachmentsAvailable, cardScope, PICKER_MISSING_MESSAGE, uploadAttachment } from "../../lib/attachments.ts";
import { cardAttachments, observeCardAttachments, pickForCard, requestAttachmentAction, uploadKeys } from "../../lib/cardAttachments.ts";

export default function CardScreen() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api, preferences, remember } = useSession();
  const loader = useCallback(() => api!.card(id), [api, id]);
  const resource = useResource(api && id ? loader : undefined, 3000);
  const snapshot = useResource(api?.snapshot);
  const [sheet, setSheet] = useState<"edit" | "move" | "delete" | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirmSkip, setConfirmSkip] = useState(false);
  const pending = useRef(false);
  const card = resource.data;
  const skip = card ? waitSkip(card) : null;
  if (api && card) { observeTask(api, card); observeCardAttachments(api, card); }
  const [fileBusy, setFileBusy] = useState<string | null>(null), [removing, setRemoving] = useState<string | null>(null);
  const [uploading, setUploading] = useState(false), [fileNote, setFileNote] = useState<string | null>(null), [fileError, setFileError] = useState<string | null>(null);
  const keys = useRef(uploadKeys(() => Crypto.randomUUID()));
  const external = !!card?.managed_externally;
  const history = card?.origin?.source === "session_history";
  const readOnly = external || !!card?.read_only || !!card?.deleted_at;
  const runId = external ? null : card?.run_id;
  const runLoader = useCallback(() => api!.run(runId!), [api, runId]);
  const run = useResource(api && runId ? runLoader : undefined, 3000);
  const recovery = card?.recovery ?? run.data?.recovery;
  const firstAgent = card
    ? firstAgentEvidence(
        card.created_at,
        card.first_action_at ?? card.started_at,
      )
    : null;
  const activeIds = new Set(card?.active_jobs?.map((job) => job.id));
  const currentJob =
    run.data?.jobs.find((job) => activeIds.has(job.id) && job.status === "running") ??
    run.data?.jobs.find((job) => activeIds.has(job.id) && job.status === "queued");
  async function save(draft: CardDraft) {
    if (!api || pending.current || readOnly) return;
    pending.current = true;
    setBusy(true);
    setError(null);
    try {
      await api.updateCard(id, draft);
      if (card)
        await remember({
          project: card.project,
          harness: draft.assignee?.harness ?? card.assignee.harness,
          projects: {
            ...preferences.projects,
            [card.project]: {
              harness: draft.assignee?.harness ?? card.assignee.harness,
              target_branch: draft.target_branch,
            },
          },
        });
      setSheet(null);
      await resource.refresh();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      pending.current = false;
      setBusy(false);
    }
  }
  async function move(lane: Lane) {
    if (!api || pending.current || readOnly) return;
    pending.current = true;
    setBusy(true);
    setError(null);
    try {
      await api.moveCard(id, lane);
      setSheet(null);
      await resource.refresh();
    } catch (failure) {
      setError(errorMessage(failure));
      await resource.refresh();
    } finally {
      pending.current = false;
      setBusy(false);
    }
  }
  async function lifecycle() {
    if (!api || !card || pending.current) return;
    pending.current = true; setBusy(true); setError(null);
    const action = card.deleted_at ? "restore" : "delete";
    try {
      await requestTaskLifecycle(api, id, action, Crypto.randomUUID, key => action === "restore" ? api.restoreCard(id, key) : api.deleteCard(id, key));
      setSheet(null); await resource.refresh();
    } catch (failure) { setError(errorMessage(failure)); void resource.refresh(); }
    finally { pending.current = false; setBusy(false); }
  }
  async function startWithoutWaiting() {
    if (!api || !skip || pending.current || readOnly) return;
    pending.current = true; setBusy(true); setError(null);
    try {
      await api.startWithoutWaiting(skip.cardId, skip.prerequisite, Crypto.randomUUID());
      setConfirmSkip(false); await resource.refresh();
    } catch (failure) { setError(errorMessage(failure)); void resource.refresh(); }
    finally { pending.current = false; setBusy(false); }
  }
  async function changeFile(item: CardAttachment, action: "pin" | "unpin" | "remove") {
    if (!api || !card || pending.current || readOnly) return;
    pending.current = true; setFileBusy(item.id); setFileError(null);
    try {
      await requestAttachmentAction(api, id, item.id, action, Crypto.randomUUID, key => action === "remove" ? api.removeCardAttachment(id, item.id, key) : api.pinCardAttachment(id, item.id, action === "pin", key));
      setRemoving(null); await resource.refresh();
    } catch (failure) { setFileError(errorMessage(failure)); void resource.refresh(); }
    finally { pending.current = false; setFileBusy(null); }
  }
  async function attach() {
    if (!api || !card || pending.current || readOnly) return;
    setFileError(null); setFileNote(null);
    const { files, rejected, error: pickError } = await pickForCard();
    if (pickError) { setFileError(pickError); return; }
    if (rejected.length) setFileNote(rejected.join("\n"));
    if (!files.length) return;
    pending.current = true; setUploading(true);
    const failed: string[] = [];
    for (const file of files) {
      try { await uploadAttachment(api, cardScope(id), file, undefined, { key: keys.current.keyFor(file) }); keys.current.confirmed(file); }
      catch (failure) { failed.push(errorMessage(failure)); }
    }
    if (failed.length) setFileError(failed.join("\n"));
    pending.current = false; setUploading(false);
    await resource.refresh();
  }
  async function configureCI(value: boolean) {
    if (!api || !card || pending.current || readOnly || card.restore_paused) return;
    pending.current = true; setBusy(true); setError(null);
    try { await api.configureCardCI(id, value); await resource.refresh(); }
    catch (failure) { setError(errorMessage(failure)); }
    finally { pending.current = false; setBusy(false); }
  }
  return (
    <Screen
      title="Card"
      subtitle={card?.project ?? "Loading card"}
      back
      refreshControl={
        <RefreshControl
          refreshing={resource.loading && !!card}
          onRefresh={() => {
            void resource.refresh();
          }}
          tintColor={colors.accent}
        />
      }
    >
      {!card ? (
        resource.loading ? (
          <Loading />
        ) : (
          <Empty
            title="Card unavailable"
            text={resource.error ?? "This card could not be loaded."}
            icon="runs"
          />
        )
      ) : (
        <>
          <View style={s.spread}>
            <Pill status={card.status} label={completionLabel(card) ?? activityLabel(card)} />
            <Text style={s.tiny}>{relativeTime(card.updated_at)}</Text>
          </View>
          <Text
            style={{
              fontSize: 29,
              lineHeight: 36,
              letterSpacing: -0.9,
              fontWeight: "500",
              color: colors.ink,
            }}
          >
            {card.title}
          </Text>
          <Button title="Watch live and steer" icon="play" variant="secondary" onPress={() => router.push({ pathname: "/live/[id]", params: { id: card.id } })} />
          {card.origin?.source === "brainstorm" && card.origin.draft_id && <Button title="Back to plan conversation" variant="secondary" onPress={() => router.push({ pathname: "/brainstorm/[id]", params: { id: card.origin!.draft_id! } })} />}
          {!!card.idea_id && card.origin?.source !== "brainstorm" && <Button title="Open idea" variant="secondary" onPress={() => router.push({ pathname: "/brainstorm/[id]", params: { id: card.idea_id! } })} />}
          {(card.deleted_at || card.restore_paused) && <Note>{card.deleted_at ? "This task is in Trash. Its source, evidence, pull requests and provider history are retained." : "Restored paused. Restart creates a new manual run; the previous run and evidence stay recorded."}</Note>}
          {card.deletion?.status === "cancellation_requested" && <Note>Cancellation requested. The previous worker has not yet acknowledged stopping.</Note>}
          {card.status === "waiting_dependencies" && !skip && <Note>{card.dependency_blocked_reason || card.transition_blocked?.plan || "A prerequisite card must finish before this card can start."}</Note>}
          {skip && !readOnly && <>
            <SectionTitle>{skip.title}</SectionTitle>
            <Note>{confirmSkip ? skip.confirm : skip.explanation}</Note>
            {confirmSkip
              ? <><Button title={skip.label} icon="play" busy={busy} disabled={busy} onPress={() => void startWithoutWaiting()} /><Button title="Keep waiting" variant="quiet" disabled={busy} onPress={() => setConfirmSkip(false)} /></>
              : <Button title={skip.label} icon="play" variant="secondary" disabled={busy} onPress={() => setConfirmSkip(true)} />}
          </>}
          {!!card.depends_on_cards?.length && <><SectionTitle>Prerequisite cards</SectionTitle>{card.depends_on_cards.map((dependency, index) => <Button key={dependency} title={`Open prerequisite ${index + 1}`} variant="quiet" onPress={() => router.push({ pathname: "/card/[id]", params: { id: dependency } })} />)}</>}
          {!external && <RecoveryStatus recovery={visibleRecovery(card, recovery)} runId={runId} refresh={() => Promise.all([resource.refresh(), run.refresh()])} onHistory={runId ? () => router.push({ pathname: "/run/[id]", params: { id: runId, view: "details" } }) : undefined} />}
          {!external && !card.deleted_at && !card.restore_paused && <CIRecoveryStatus recovery={card.ci_recovery ?? run.data?.ci_recovery} runId={runId} onActivity={runId ? () => router.push({ pathname: "/run/[id]", params: { id: runId, view: "details" } }) : undefined} />}
          <RetryAction recovery={recovery} runId={runId} retry={card.retry ?? run.data?.retry} refresh={resource.refresh} />
          {!external && <PublicationEvidence receipt={card.publication} />}
          {!external && <PlanView value={run.data?.plan} pending={card.status === "planning"} />}
          <View style={s.row}>
            <View
              style={{
                backgroundColor: colors.soft,
                paddingHorizontal: 10,
                paddingVertical: 7,
                borderRadius: 7,
              }}
            >
              <Text
                style={{ color: colors.ink, fontSize: 12, fontWeight: "600" }}
              >
                {laneNames[card.lane]}
              </Text>
            </View>
            <Text style={s.tiny}>
              {history ? "Imported session history" : external ? "Controlled by the source session" : card.autopilot
                ? "Auto · agents advance the work"
                : "Manual · one lane at a time"}
            </Text>
          </View>
          {resource.error && <Note tone="error">{resource.error}</Note>}
          {runId && (
            <View
              style={[
                s.card,
                {
                  backgroundColor: card.current_stage_started_at
                    ? colors.greenSoft
                    : colors.surface,
                },
              ]}
            >
              <Text style={s.label}>ACTIVITY</Text>
              <Text style={s.body}>{activityLabel(card) ?? completionLabel(card) ?? "Waiting for your next move"}</Text>
              <Text style={s.body}>
                {firstAgent
                  ? `First agent started${firstAgent.elapsed_seconds !== null ? ` in ${firstAgent.elapsed_seconds.toFixed(1)}s` : ""}`
                  : "First agent start has not been recorded"}
              </Text>
              {firstAgent && (
                <Text style={s.tiny}>
                  {relativeTime(firstAgent.started_at)} · worker action recorded
                </Text>
              )}
              {currentJob && (
                <View style={s.spread}>
                  <Text style={[s.body, { flex: 1 }]}>{currentJob.title}</Text>
                  <Pill status={currentJob.status} label={activityLabel(card)} />
                </View>
              )}
              {run.error && <Text style={s.tiny}>{run.error}</Text>}
            </View>
          )}
          {history ? <>
            <View style={s.card}><HistorySession origin={card.origin} /></View>
            <Button title="Ask about this session" icon="runs" disabled={!card.followup?.available || !card.followup.run_id} onPress={() => { if (card.followup?.available && card.followup.run_id) router.push({ pathname:"/run/[id]", params:{id:card.followup.run_id} }); }} />
            {!card.followup?.available && <Note>{card.followup?.reason || "Context-only follow-ups are not available for this session yet."}</Note>}
          </> : external ? <>
            <Note>{card.mutation_blocked || "This card mirrors a session reported through the agent hub. Update its source task to change progress; Kordlet cannot edit, move or switch its mode."}</Note>
            {card.lane === "done" && <Text style={s.bodyMuted}>The source session reported completion. Kordlet has not verified this work.</Text>}
            <View style={s.card}><ExternalSession card={card} /></View>
          </> : <Text style={s.bodyMuted}>{laneDescriptions[card.lane]}</Text>}
          {external && !history && card.followup?.mode === "recorded_context" && <>
            <Button title="Ask about this session" icon="runs" disabled={!card.followup.available || !card.followup.run_id} onPress={() => { if (card.followup?.available && card.followup.run_id) router.push({ pathname:"/run/[id]", params:{id:card.followup.run_id} }); }} />
            {!card.followup.available && <Note>{card.followup.reason || "Context-only follow-ups are not available for this session yet."}</Note>}
          </>}
          {!!card.description && !history && (
            <>
              <SectionTitle>Outcome & requirements</SectionTitle>
              <Text selectable style={s.body}>
                {card.description}
              </Text>
            </>
          )}
          {!!card.summary && !external && (
            <View
              style={{
                borderLeftWidth: 2,
                borderLeftColor: colors.accent,
                paddingLeft: 14,
              }}
            >
              <Text selectable style={s.body}>
                {card.summary}
              </Text>
            </View>
          )}
          {!external && <View style={s.card}>
            <View style={s.spread}>
              <Text style={s.tiny}>Assigned harness</Text>
              <Text style={s.body}>
                {card.assignee.harness === "claude" ? "Claude" : "Codex"}
              </Text>
            </View>
            <View style={s.spread}>
              <Text style={s.tiny}>Machine</Text>
              <Text style={[s.body, { flex: 1, textAlign: "right" }]}>
                {card.assignee.worker_id ?? "Automatic routing"}
              </Text>
            </View>
            {card.source_context?.branch && <View style={s.spread}>
              <Text style={s.tiny}>Source · frozen</Text>
              <Text selectable style={[s.body, { flex: 1, textAlign: "right" }]}>{card.source_context.branch}</Text>
            </View>}
            <View style={s.spread}>
              <Text style={s.tiny}>Merge target</Text>
              <Text
                selectable
                style={[s.body, { flex: 1, textAlign: "right" }]}
              >
                {card.target_branch ?? "Not selected"}
              </Text>
            </View>
          </View>}
          {!external && !history && <ComputerUseSection card={card} readOnly={readOnly || !!card.restore_paused || card.lane === "done"} refresh={resource.refresh} />}
          {!external && !history && api && <>
            <SectionTitle>Attachments</SectionTitle>
            <CardAttachmentList api={api} cardId={card.id} items={cardAttachments(card)} disabled={readOnly || uploading} busyId={fileBusy} confirming={removing}
              onPin={item => void changeFile(item, item.pinned ? "unpin" : "pin")} onAskRemove={item => { setFileError(null); setRemoving(item.id); }} onRemove={item => void changeFile(item, "remove")} onCancelRemove={() => setRemoving(null)} />
            {!attachmentsAvailable() && !readOnly && <Note>{PICKER_MISSING_MESSAGE}</Note>}
            {!!fileNote && <Note>{fileNote}</Note>}
            {!!fileError && <Note tone="error">{fileError}</Note>}
            <Button title="Attach" icon="plus" variant="secondary" busy={uploading} disabled={readOnly || !attachmentsAvailable() || !!fileBusy} onPress={() => void attach()} />
          </>}
          {!external && !history && run.data && <ArtifactEvidence run={run.data} />}
          {runId && (
            <Button
              title="Open conversation & evidence"
              icon="runs"
              onPress={() =>
                router.push({
                  pathname: "/run/[id]",
                  params: { id: runId, card: card.id },
                })
              }
            />
          )}
          <View style={s.row}>
            <Button
              title={card.restore_paused ? "Restart task" : "Move card"}
              icon="arrow"
              disabled={readOnly || !card.available_transitions.length}
              onPress={() => {
                setError(null);
                setSheet("move");
              }}
              style={{ flex: 1 }}
            />
            <Button
              title="Edit"
              variant="secondary"
              disabled={readOnly || !!card.restore_paused}
              onPress={() => {
                setError(null);
                setSheet("edit");
              }}
              style={{ minWidth: 74 }}
            />
          </View>
          {!external && !card.deleted_at && !card.restore_paused && card.lane !== "done" && <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Automatically fix failed PR checks</Text><Text style={s.tiny}>Applies to the next eligible CI recovery decision.</Text></View><Switch accessibilityLabel="Automatically fix failed PR checks" value={card.ci_autofix !== false} disabled={busy} onValueChange={value => void configureCI(value)} trackColor={{ true: colors.accent }} /></View>}
          <Button title={card.deleted_at ? "Restore task" : external ? "Hide session" : "Delete task"} variant="quiet" busy={busy} onPress={() => { setError(null); if (card.deleted_at) void lifecycle(); else setSheet("delete"); }} />
          {/* The controller explains every lane a card cannot take; only a verified card's Done is news. */}
          {card.status === "verified" && card.transition_blocked?.done && (
            <Note>{card.transition_blocked.done}</Note>
          )}
          {!readOnly && !card.available_transitions.length && !(card.status === "verified" && card.transition_blocked?.done) && <Note>{card.dependency_blocked_reason || card.transition_blocked?.plan || "No move is available while the controller completes this stage. Refresh to check its latest state."}</Note>}
          {error && !sheet && <Note tone="error">{error}</Note>}
          <Text selectable style={s.monospaced}>
            {card.id}
          </Text>
        </>
      )}
      <Sheet
        visible={sheet === "delete"}
        title={external ? "Hide session?" : "Delete task?"}
        onClose={() => { if (!busy) setSheet(null); }}
      >
        <Note>{external ? "This hides the imported session in Kordlet. Its source task and provider history are not changed. Restore it from this project's Trash." : "This moves the task to Trash and requests cancellation of active work. Source, evidence, pull requests and provider history are retained. Restoring will not restart it."}</Note>
        {error && <Note tone="error">{error}</Note>}
        <Button title={external ? "Hide session" : "Move task to Trash"} busy={busy} onPress={() => void lifecycle()} />
        <Button title="Keep task" variant="quiet" disabled={busy} onPress={() => setSheet(null)} />
      </Sheet>
      <Sheet
        visible={sheet === "move" && !readOnly}
        title="Move card"
        onClose={() => {
          if (!busy) setSheet(null);
        }}
      >
        {card && !readOnly && (
          <>
            <Text style={s.bodyMuted}>
              Only the controller’s available transitions are shown. A move to
              Done is recorded after the tested and reviewed source satisfies the
              project’s configured verification, merge or deployment policy.
            </Text>
            {card.available_transitions.map((lane) => (
              <Pressable
                key={lane}
                accessibilityRole="button"
                disabled={busy}
                onPress={() => {
                  void move(lane);
                }}
                style={[s.card, { padding: 16, gap: 6 }, busy && s.disabled]}
              >
                <View style={s.spread}>
                  <Text style={s.cardTitle}>{card.restore_paused && lane === "plan" ? "Restart with a new Plan" : laneNames[lane]}</Text>
                  <Icon name="arrow" size={18} color={colors.accent} />
                </View>
                <Text style={s.tiny}>{laneDescriptions[lane]}</Text>
              </Pressable>
            ))}
            {error && <Note tone="error">{error}</Note>}
            {busy && <Loading />}
          </>
        )}
      </Sheet>
      <Sheet
        visible={sheet === "edit" && !readOnly}
        title="Edit card"
        onClose={() => {
          if (!busy) setSheet(null);
        }}
      >
        {card && !readOnly && sheet === "edit" && (
          <CardForm
            key={card.id}
            project={card.project}
            projectName={
              snapshot.data?.projects.find((p) => p.id === card.project)
                ?.name ?? card.project
            }
            workers={snapshot.data?.workers ?? []}
            initial={card}
            busy={busy}
            error={error}
            onSave={(draft) => {
              void save(draft);
            }}
          />
        )}
      </Sheet>
    </Screen>
  );
}
