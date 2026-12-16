import React, { useRef, useState } from "react";
import { Linking, Switch, Text, View } from "react-native";
import { router } from "expo-router";
import * as Crypto from "expo-crypto";
import { Button, colors, Note, Pill, s, SectionTitle } from "./ui";
import type { ApiClient } from "../lib/api";
import { errorMessage } from "../lib/security";
import { ideaChecksLabel, ideaOpen, ideaProgress, ideaStatusLabel, stoppedActions, stoppedIdeaCard, stoppedLabel, stoppedNote } from "../lib/ideas";
import type { BrainstormDraft, IdeaChange } from "../lib/types";

/**
 * A committed plan's idea (docs/v2/ideas.md): its branch, progress, finish card and pull request, and what the owner
 * can change. A retry after an unconfirmed answer sends the same request with the same key.
 */
export function IdeaPanel({ api, draft, onChanged }: { api: ApiClient; draft: BrainstormDraft; onChanged: () => void }) {
  const idea = draft.idea!;
  const [busy, setBusy] = useState(false), [error, setError] = useState<string | null>(null), [abandoning, setAbandoning] = useState(false);
  const pending = useRef<{ signature: string; key: string } | null>(null);
  const progress = ideaProgress(idea, draft.created_tasks ?? []);
  // Retry, Finish without it and Re-plan answer the idea's `stopped` card, only while it waits for the owner.
  const stopped = stoppedIdeaCard(idea, draft.created_tasks ?? []);
  const open = ideaOpen(idea);
  const checks = ideaChecksLabel(idea.pr);
  // An idea of one task made on its own has no plan to re-plan, and without its task it closes. A stopped finish card
  // is retried, re-planned or the idea abandoned, never finished without.
  const oneCard = draft.origin?.source === "card";
  const choices = stoppedActions(stopped, oneCard);
  async function change(body: IdeaChange) {
    if (busy) return;
    const signature = JSON.stringify(body);
    if (pending.current?.signature !== signature) pending.current = { signature, key: Crypto.randomUUID() };
    setBusy(true); setError(null);
    try {
      await api.updateIdea(draft.id, body, pending.current.key);
      pending.current = null; setAbandoning(false);
      onChanged();
    } catch (failure) { setError(`${errorMessage(failure)} Trying again sends the same request.`); }
    finally { setBusy(false); }
  }
  return <View style={{ gap: 10 }}>
    <SectionTitle>Idea</SectionTitle>
    <View style={s.spread}><Pill status={idea.status === "merged" ? "completed" : idea.status === "needs_owner" ? "blocked" : "idle"} label={ideaStatusLabel(idea.status)} /></View>
    <Text selectable style={s.body}>{idea.branch}{idea.target_branch ? ` → ${idea.target_branch}` : ""}</Text>
    <Text style={s.tiny}>{progress.landed} of {progress.total} cards landed{progress.dropped ? ` · ${progress.dropped} dropped` : ""}</Text>
    {!!idea.finish_card_id && <Button title="Open finish card" variant="secondary" onPress={() => router.push({ pathname: "/card/[id]", params: { id: idea.finish_card_id! } })} />}
    {!!idea.pr?.url && <Button title={`Pull request #${idea.pr.number ?? ""}${checks ? ` · ${checks}` : ""}`} variant="quiet" onPress={() => { void Linking.openURL(idea.pr!.url!).catch(() => setError("The pull request link could not be opened.")); }} />}
    {/* The settings stay visible after the idea merged or closed, but no longer change. */}
    <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Auto-merge the pull request</Text><Text style={s.tiny}>Kordlet merges the pull request once its required checks pass.</Text></View><Switch accessibilityLabel="Auto-merge the idea's pull request" value={idea.pr_auto_merge === true} disabled={busy || !open} onValueChange={value => void change({ pr_auto_merge: value })} trackColor={{ true: colors.accent }} /></View>
    <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Automatically fix failed PR checks</Text><Text style={s.tiny}>At most two repairs in 72 hours.</Text></View><Switch accessibilityLabel="Automatically fix the idea's failed PR checks" value={idea.ci_autofix !== false} disabled={busy || !open} onValueChange={value => void change({ ci_autofix: value })} trackColor={{ true: colors.accent }} /></View>
    {stopped && <View style={{ gap: 8 }}>
      <Note>{stoppedNote(stopped, oneCard)}</Note>
      <View style={{ gap: 6 }}>
        <Text style={s.body}>{stopped.title} · {stoppedLabel(stopped.because)}</Text>
        {choices.includes("retry") && <Button title="Retry card" icon="refresh" variant="secondary" busy={busy} onPress={() => void change({ action: "retry", card_id: stopped.id })} />}
        {choices.includes("finish_without") && <Button title={oneCard ? "Close the idea" : "Finish without it"} variant="quiet" disabled={busy} onPress={() => void change({ action: "finish_without", card_id: stopped.id })} />}
      </View>
      {choices.includes("replan") && <Button title="Re-plan" variant="secondary" disabled={busy} onPress={() => void change({ action: "replan" })} />}
    </View>}
    {idea.replanning && <Note>Re-planning: the brainstorm plans the rest, and adding its plan to To do adds the cards to this idea.</Note>}
    {open && (abandoning ? <View style={{ gap: 8 }}>
      <Note>No more cards publish into {idea.branch} and no pull request is opened. The branch stays as it is.</Note>
      <Button title="Abandon idea" busy={busy} onPress={() => void change({ action: "abandon" })} />
      <Button title="Keep idea" variant="quiet" disabled={busy} onPress={() => setAbandoning(false)} />
    </View> : <Button title="Abandon idea" variant="quiet" disabled={busy} onPress={() => setAbandoning(true)} />)}
    {error && <Note tone="error">{error}</Note>}
  </View>;
}
