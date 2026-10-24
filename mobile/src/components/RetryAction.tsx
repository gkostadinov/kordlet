import React, { useRef, useState } from "react";
import { Pressable, Text, View } from "react-native";
import * as Crypto from "expo-crypto";
import { useSession } from "../lib/session";
import type { RetryInfo } from "../lib/types";
import { colors, Note, s } from "./ui";
import { errorMessage } from "../lib/security";
const keys = new Map<string, string>();
export function RetryAction({ runId, retry, refresh }: { runId?: string | null; retry?: RetryInfo; refresh: () => Promise<unknown> }) {
  const { api } = useSession();
  const [busy, setBusy] = useState(false), [error, setError] = useState<string | null>(null), [accepted, setAccepted] = useState(false);
  const sending = useRef(false);
  if (!retry && !accepted) return null;
  const allowed = !!retry?.available && !!retry.job_id && ["plan", "implement", "test", "review", "answer"].includes(retry.stage || "");
  const reason = retry?.reason || retry?.blocked_reason;
  if (!allowed && !reason && !accepted) return null;
  async function send() {
    if (!api || !runId || !retry?.job_id || !allowed || sending.current) return;
    sending.current = true; setBusy(true); setError(null);
    const identity = runId + ":" + retry.job_id;
    if (!keys.has(identity)) keys.set(identity, Crypto.randomUUID());
    try {
      const response = await api.retry(runId, retry.job_id, keys.get(identity)!);
      if (!response.ok) throw new Error("The controller did not confirm the retry.");
      keys.delete(identity); setAccepted(true); await refresh();
    } catch (cause) { setError(errorMessage(cause) + " Retry keeps the same request identity."); }
    finally { sending.current = false; setBusy(false); }
  }
  return <View style={{ gap: 8 }}>
    {allowed && <Pressable accessibilityRole="button" accessibilityLabel={retry?.stage === "answer" ? "Retry question" : "Retry failed stage"} disabled={busy || !api} onPress={(event) => { event.stopPropagation(); void send(); }} style={{ minHeight: 44, paddingHorizontal: 13, justifyContent: "center", alignSelf: "flex-start", borderWidth: 1, borderColor: colors.line, borderRadius: 6, backgroundColor: colors.accentSoft, opacity: busy ? 0.6 : 1 }}><Text style={[s.body, { color: colors.accent, fontWeight: "600" }]}>{busy ? "Requesting retry…" : retry?.stage === "answer" ? "Retry question" : "Retry failed stage"}</Text></Pressable>}
    {!allowed && reason && <Text style={s.tiny}>{reason}</Text>}
    {accepted && <Text style={s.tiny}>Retry accepted by the controller. Follow the live status for its progress.</Text>}
    {error && <Note tone="error">{error}</Note>}
  </View>;
}
