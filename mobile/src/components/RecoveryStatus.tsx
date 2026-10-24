import React, { useState } from "react";
import { Pressable, Text, View } from "react-native";
import { router } from "expo-router";
import * as Crypto from "expo-crypto";
import type { RecoveryInfo } from "../lib/types";
import { recoveryAction, recoveryAttempts, recoveryLabel, recoveryRequests } from "../lib/recovery";
import { useSession } from "../lib/session";
import { errorMessage } from "../lib/security";
import { colors, Note, s } from "./ui";

export function RecoveryStatus({ recovery, runId, refresh, compact = false, onHistory, allowRepair = true }: {
  recovery?: RecoveryInfo; runId?: string | null; refresh: () => Promise<unknown>; compact?: boolean; onHistory?: () => void; allowRepair?: boolean;
}) {
  const { api } = useSession();
  const [busy, setBusy] = useState(false), [error, setError] = useState<{ identity: string; message: string } | null>(null), [accepted, setAccepted] = useState<string | null>(null);
  const label = recoveryLabel(recovery);
  if (!label || !recovery) return null;
  const candidate = recoveryAction(recovery), action = candidate === "repair" && !allowRepair ? null : candidate;
  const identity = [runId, recovery.job_id, action, recovery.updated_at].join(":");
  const confirmed = accepted === identity;
  const attempts = recoveryAttempts(recovery);
  const scheduled = typeof recovery.not_before === "number" && Number.isFinite(recovery.not_before) && recovery.not_before > 0 ? new Date(recovery.not_before * 1000).toLocaleString() : null;
  const tone = recovery.status === "needs_owner" ? colors.red : recovery.status === "recovered" ? colors.green : colors.accent;
  async function send() {
    if (!api || !runId || !recovery?.job_id || busy || confirmed || (action !== "retry" && action !== "repair")) return;
    setBusy(true); setError(null);
    try {
      await recoveryRequests.request(api, action, runId, recovery.job_id, () => Crypto.randomUUID(), key => api[action](runId, recovery.job_id!, key));
      setAccepted(identity); await refresh();
    } catch (cause) { setError({ identity, message: errorMessage(cause) + " The request identity is kept; retrying will not duplicate work." }); }
    finally { setBusy(false); }
  }
  if (compact) return <View style={{ borderLeftWidth: 2, borderLeftColor: tone, paddingLeft: 10 }}>
    <Text style={[s.tiny, { color: tone }]} numberOfLines={1} accessibilityLabel={[label, recovery.summary, attempts].filter(Boolean).join(". ")}>{label}{attempts ? ` · ${recovery.attempt}/${recovery.limit}` : ""} · {recovery.summary}</Text>
  </View>;
  return <View accessibilityLiveRegion="polite" style={{ gap: 10, borderLeftWidth: 2, borderLeftColor: tone, padding: 14, backgroundColor: colors.soft, borderRadius: 4 }}>
    <Text style={[s.body, { color: tone, fontWeight: "600" }]}>{label}</Text>
    {!!recovery.summary && <Text selectable style={s.body}>{recovery.summary}</Text>}
    {attempts && <Text style={s.tiny}>{attempts}{recovery.stage ? ` · ${recovery.stage}` : ""}</Text>}
    {scheduled && <Text style={s.tiny}>Scheduled for {scheduled}</Text>}
    {action && !confirmed && <Pressable accessibilityRole="button" disabled={busy || !api || (action !== "settings" && !runId)} onPress={() => { if (action === "settings") router.push("/(tabs)/machines"); else void send(); }} style={{ minHeight: 44, justifyContent: "center", paddingHorizontal: 12, borderWidth: 1, borderColor: colors.line, borderRadius: 6, alignSelf: "flex-start", opacity: busy ? 0.6 : 1 }}>
      <Text style={[s.body, { color: colors.accent }]}>{busy ? "Requesting recovery…" : action === "repair" ? "Repair in Implement" : action === "retry" ? recovery.stage === "answer" ? "Retry question" : "Retry failed stage" : "Machines & usage"}</Text>
    </Pressable>}
    {confirmed && <Text style={s.tiny}>Request accepted by the controller. Follow the recorded status for progress.</Text>}
    {onHistory && <Pressable accessibilityRole="button" onPress={onHistory} style={{ minHeight: 44, justifyContent: "center", alignSelf: "flex-start" }}><Text style={[s.body, { color: colors.accent }]}>View recovery history</Text></Pressable>}
    {error?.identity === identity && <Note tone="error">{error.message}</Note>}
  </View>;
}
