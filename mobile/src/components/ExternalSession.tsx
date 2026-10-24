import React from "react";
import { Text, View } from "react-native";
import { s } from "./ui";
import { externalProvider, laneNames } from "../lib/board";
import { relativeTime } from "../lib/format";
import type { BoardCard } from "../lib/types";

export function ExternalSession({ card, compact = false }: { card: BoardCard; compact?: boolean }) {
  return <View style={{ gap: compact ? 6 : 12 }}>
    <Text style={[s.body, { fontWeight: "600" }]}>External session</Text>
    <Text selectable={!compact} style={s.bodyMuted}>{externalProvider(card)}{card.origin?.machine ? ` · ${card.origin.machine}` : " · Machine not reported"}</Text>
    {card.external_stage && <Text style={s.tiny}>Reported stage: {laneNames[card.external_stage]}</Text>}
    {!!card.external_progress && <Text selectable={!compact} numberOfLines={compact ? 2 : undefined} style={s.body}>{card.external_progress}</Text>}
    <Text style={s.tiny}>Last report: {relativeTime(card.external_reported_at)}</Text>
    {!compact && <>
      {card.origin?.thread_id && <View style={{ gap: 4 }}><Text style={s.tiny}>Session ID</Text><Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 20 }]}>{card.origin.thread_id}</Text></View>}
      {card.origin?.agent_id && <View style={{ gap: 4 }}><Text style={s.tiny}>Agent ID</Text><Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 20 }]}>{card.origin.agent_id}</Text></View>}
      {card.origin?.task_id && <View style={{ gap: 4 }}><Text style={s.tiny}>Source task</Text><Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 20 }]}>{card.origin.task_id}</Text></View>}
      {card.origin?.task_reference && <Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 20 }]}>{card.origin.task_reference}</Text>}
    </>}
  </View>;
}
