import React, { useState } from "react";
import { Pressable, Text, View } from "react-native";
import { s } from "./ui";
import type { SessionOrigin } from "../lib/types";

export function HistorySession({ origin, compact = false, collapsible = false }: { origin?: SessionOrigin; compact?: boolean; collapsible?: boolean }) {
  const [open, setOpen] = useState(false);
  const provider = origin?.provider || origin?.tool;
  const name = provider === "codex" ? "Codex" : provider === "claude" ? "Claude" : provider || "Provider not reported";
  const stamp = origin?.source_updated_at ? new Date(origin.source_updated_at) : null;
  return <View style={{ gap: compact ? 5 : 10 }}>
    <Text style={[s.body, { fontWeight: "600" }]}>Session history</Text>
    <Text selectable={!compact} style={s.bodyMuted}>{name} · {origin?.machine || "Machine not reported"}</Text>
    <Text style={s.tiny}>Original activity: {stamp && Number.isFinite(stamp.getTime()) ? stamp.toLocaleString() : "Not reported"}</Text>
    {collapsible && <Pressable accessibilityRole="button" accessibilityState={{expanded:open}} onPress={() => setOpen(!open)} style={{minHeight:44,justifyContent:"center"}}><Text style={s.body}>{open ? "Hide original session details" : "Original session details"}</Text></Pressable>}
    {!compact && (!collapsible || open) && <>
      {!!origin?.thread_id && <View style={{ gap: 4 }}><Text style={s.tiny}>Original session ID</Text><Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 20 }]}>{origin.thread_id}</Text></View>}
      {!!origin?.project_path && <View style={{ gap: 4 }}><Text style={s.tiny}>Original project directory</Text><Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 20 }]}>{origin.project_path}</Text></View>}
      <Text style={s.bodyMuted}>Kordlet has not verified changes, tests, merge or deployment. Questions use privately retrieved context; they do not resume the original session or change code.</Text>
    </>}
  </View>;
}
