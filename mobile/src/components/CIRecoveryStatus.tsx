import React from "react";
import { Text, View } from "react-native";
import { router } from "expo-router";
import type { CIRecoveryInfo } from "../lib/types";
import { ciRecoveryAttempts, ciRecoveryLabel } from "../lib/ciRecovery";
import { Button, colors, s } from "./ui";

export function CIRecoveryStatus({ recovery, runId, compact = false, onActivity }: { recovery?: CIRecoveryInfo; runId?: string | null; compact?: boolean; onActivity?: () => void }) {
  const label = ciRecoveryLabel(recovery); if (!recovery || !label) return null;
  const attempts = ciRecoveryAttempts(recovery), tone = recovery.requires_owner ? colors.red : recovery.status === "recovered" ? colors.green : colors.accent;
  if (compact) return <View style={{ borderLeftWidth: 2, borderLeftColor: tone, paddingLeft: 10 }}><Text style={[s.tiny, { color: tone }]}>{label}{attempts ? ` · ${recovery.attempt}/${recovery.limit}` : ""}</Text></View>;
  return <View accessibilityLiveRegion="polite" style={{ gap: 8, borderLeftWidth: 2, borderLeftColor: tone, backgroundColor: colors.soft, padding: 14 }}>
    <Text style={[s.body, { color: tone, fontWeight: "600" }]}>{label}</Text>
    {!!recovery.summary && <Text selectable style={s.body}>{recovery.summary}</Text>}
    {attempts && <Text style={s.tiny}>{attempts}</Text>}
    {recovery.run_id && recovery.run_id !== runId && <Button title="View CI repair task" variant="quiet" onPress={() => router.push({ pathname: "/run/[id]", params: { id: recovery.run_id! } })} />}
    {onActivity && <Button title="View recorded CI activity" variant="quiet" onPress={onActivity} />}
  </View>;
}
