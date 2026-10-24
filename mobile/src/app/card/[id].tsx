import React, { useCallback, useRef, useState } from "react";
import { Pressable, RefreshControl, Text, View } from "react-native";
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
import { PublicationEvidence } from "../../components/PublicationEvidence";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { activityLabel, completionLabel, laneDescriptions, laneNames } from "../../lib/board";
import { errorMessage } from "../../lib/security";
import { relativeTime } from "../../lib/format";
import { firstAgentEvidence } from "../../lib/evidence";
import type { CardDraft, Lane } from "../../lib/types";

export default function CardScreen() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api, preferences, remember } = useSession();
  const loader = useCallback(() => api!.card(id), [api, id]);
  const resource = useResource(api && id ? loader : undefined, 3000);
  const snapshot = useResource(api?.snapshot);
  const [sheet, setSheet] = useState<"edit" | "move" | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const pending = useRef(false);
  const card = resource.data;
  const external = !!card?.managed_externally;
  const history = card?.origin?.source === "session_history";
  const readOnly = external || !!card?.read_only;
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
          {!external && <RecoveryStatus recovery={recovery} runId={runId} refresh={() => Promise.all([resource.refresh(), run.refresh()])} onHistory={runId ? () => router.push({ pathname: "/run/[id]", params: { id: runId, view: "details" } }) : undefined} />}
          <RetryAction recovery={recovery} runId={runId} retry={card.retry ?? run.data?.retry} refresh={resource.refresh} />
          {!external && <PublicationEvidence receipt={card.publication} />}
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
          {runId && (
            <Button
              title="Open conversation & evidence"
              icon="runs"
              onPress={() =>
                router.push({
                  pathname: "/run/[id]",
                  params: { id: runId },
                })
              }
            />
          )}
          <View style={s.row}>
            <Button
              title="Move card"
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
              disabled={readOnly}
              onPress={() => {
                setError(null);
                setSheet("edit");
              }}
              style={{ minWidth: 74 }}
            />
          </View>
          {card.transition_blocked?.done && (
            <Note>{card.transition_blocked.done}</Note>
          )}
          {error && !sheet && <Note tone="error">{error}</Note>}
          <Text selectable style={s.monospaced}>
            {card.id}
          </Text>
        </>
      )}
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
                  <Text style={s.cardTitle}>{laneNames[lane]}</Text>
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
