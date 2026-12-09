import React, { useCallback, useState } from "react";
import { RefreshControl, Text, View } from "react-native";
import { router, useLocalSearchParams } from "expo-router";
import * as Crypto from "expo-crypto";
import { Button, colors, Empty, Loading, Note, s, Screen, SectionTitle } from "../components/ui";
import { useSession } from "../lib/session";
import { useResource } from "../lib/useResource";
import { observeBrainstormLifecycle, observeTask, requestBrainstormLifecycle, requestTaskLifecycle } from "../lib/taskLifecycle";
import { errorMessage } from "../lib/security";

export default function TrashScreen() {
  const { project } = useLocalSearchParams<{ project: string }>(), { api } = useSession();
  const loader = useCallback(() => api!.trash(project), [api, project]);
  const resource = useResource(api && project ? loader : undefined, 5000);
  const [busy, setBusy] = useState<string | null>(null), [error, setError] = useState<string | null>(null);
  const draftLoader = useCallback(() => api!.brainstorms(project, true), [api, project]);
  const deletedDrafts = useResource(api && project ? draftLoader : undefined, 5000);
  const cards = resource.data?.cards ?? [], drafts = (deletedDrafts.data?.drafts ?? []).filter(draft => !!draft.deleted_at);
  if (api) { for (const card of cards) observeTask(api, card); for (const draft of drafts) observeBrainstormLifecycle(api, draft); }
  const refreshAll = () => { void resource.refresh(); void deletedDrafts.refresh(); };
  async function restore(id: string) {
    if (!api || busy) return; setBusy(id); setError(null);
    try { await requestTaskLifecycle(api, id, "restore", Crypto.randomUUID, key => api.restoreCard(id, key)); await resource.refresh(); }
    catch (failure) { setError(errorMessage(failure)); void resource.refresh(); }
    finally { setBusy(null); }
  }
  async function restoreDraft(id: string) {
    if (!api || busy) return; setBusy(id); setError(null);
    try {
      await requestBrainstormLifecycle(api, id, "restore", Crypto.randomUUID, async key => (await api.restoreBrainstorm(id, key)).draft);
      await deletedDrafts.refresh();
    } catch (failure) { setError(errorMessage(failure)); void deletedDrafts.refresh(); }
    finally { setBusy(null); }
  }
  const loading = (!resource.data && resource.loading) || (!deletedDrafts.data && deletedDrafts.loading);
  return <Screen title="Trash" subtitle={project} back refreshControl={<RefreshControl refreshing={(resource.loading && !!resource.data) || (deletedDrafts.loading && !!deletedDrafts.data)} onRefresh={refreshAll} tintColor={colors.accent} />}>
    <Note>Deleted tasks retain their evidence, source, pull requests and provider history. Restore brings a task back paused; restarting is a separate action. Hidden external sessions remain controlled by their source.</Note>
    {(error || resource.error || deletedDrafts.error) && <Note tone="error">{error || resource.error || deletedDrafts.error}</Note>}
    {loading ? <Loading /> : !cards.length && !drafts.length ? <Empty title="Trash is empty" text="Deleted tasks, brainstorms and hidden sessions for this project appear here." /> : <>
    {!!drafts.length && <>
      <SectionTitle>Deleted brainstorms</SectionTitle>
      <Note>Deleted brainstorms keep their conversation, plan and attachments. Restore brings one back as it was; a planning round the delete stopped can be retried after.</Note>
      {drafts.map(draft => <View key={draft.id} style={[s.card, { gap: 12 }]}>
        <Text style={s.cardTitle}>{draft.title}</Text>
        <Text style={s.tiny}>Deleted brainstorm · {draft.brain_harness === "claude" ? "Claude" : "Codex"}</Text>
        <Button title="Restore" variant="secondary" busy={busy === draft.id} disabled={!!busy && busy !== draft.id} onPress={() => void restoreDraft(draft.id)} />
        <Button title="Open conversation" variant="quiet" onPress={() => router.push({ pathname: "/brainstorm/[id]", params: { id: draft.id } })} />
      </View>)}
    </>}
    {!!cards.length && !!drafts.length && <SectionTitle>Deleted tasks</SectionTitle>}
    {cards.map(card => <View key={card.id} style={[s.card, { gap: 12 }]}>
      <Text style={s.cardTitle}>{card.title}</Text>
      <Text style={s.tiny}>{card.managed_externally ? "Hidden external session" : "Deleted task"}</Text>
      {card.deletion?.status === "cancellation_requested" && <Text style={s.bodyMuted}>Cancellation requested. Worker stop has not yet been acknowledged.</Text>}
      <Button title="Restore" variant="secondary" busy={busy === card.id} disabled={!!busy && busy !== card.id} onPress={() => void restore(card.id)} />
      <Button title="Open retained task details" variant="quiet" onPress={() => router.push({ pathname: "/card/[id]", params: { id: card.id } })} />
    </View>)}
    </>}
  </Screen>;
}
