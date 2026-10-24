import React, { useCallback, useState } from "react";
import { RefreshControl, Text, View } from "react-native";
import { router, useLocalSearchParams } from "expo-router";
import * as Crypto from "expo-crypto";
import { Button, colors, Empty, Loading, Note, s, Screen } from "../components/ui";
import { useSession } from "../lib/session";
import { useResource } from "../lib/useResource";
import { observeTask, requestTaskLifecycle } from "../lib/taskLifecycle";
import { errorMessage } from "../lib/security";

export default function TrashScreen() {
  const { project } = useLocalSearchParams<{ project: string }>(), { api } = useSession();
  const loader = useCallback(() => api!.trash(project), [api, project]);
  const resource = useResource(api && project ? loader : undefined, 5000);
  const [busy, setBusy] = useState<string | null>(null), [error, setError] = useState<string | null>(null);
  const cards = resource.data?.cards ?? [];
  if (api) for (const card of cards) observeTask(api, card);
  async function restore(id: string) {
    if (!api || busy) return; setBusy(id); setError(null);
    try { await requestTaskLifecycle(api, id, "restore", Crypto.randomUUID, key => api.restoreCard(id, key)); await resource.refresh(); }
    catch (failure) { setError(errorMessage(failure)); void resource.refresh(); }
    finally { setBusy(null); }
  }
  return <Screen title="Trash" subtitle={project} back refreshControl={<RefreshControl refreshing={resource.loading && !!resource.data} onRefresh={() => void resource.refresh()} tintColor={colors.accent} />}>
    <Note>Deleted tasks retain their evidence, source, pull requests and provider history. Restore brings a task back paused; restarting is a separate action. Hidden external sessions remain controlled by their source.</Note>
    {(error || resource.error) && <Note tone="error">{error || resource.error}</Note>}
    {!resource.data && resource.loading ? <Loading /> : !cards.length ? <Empty title="Trash is empty" text="Deleted tasks and hidden sessions for this project appear here." /> : cards.map(card => <View key={card.id} style={[s.card, { gap: 12 }]}>
      <Text style={s.cardTitle}>{card.title}</Text>
      <Text style={s.tiny}>{card.managed_externally ? "Hidden external session" : "Deleted task"}</Text>
      {card.deletion?.status === "cancellation_requested" && <Text style={s.bodyMuted}>Cancellation requested. Worker stop has not yet been acknowledged.</Text>}
      <Button title="Restore" variant="secondary" busy={busy === card.id} disabled={!!busy && busy !== card.id} onPress={() => void restore(card.id)} />
      <Button title="Open retained task details" variant="quiet" onPress={() => router.push({ pathname: "/card/[id]", params: { id: card.id } })} />
    </View>)}
  </Screen>;
}
