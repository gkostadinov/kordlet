import React from "react";
import { Text, View } from "react-native";
import { router } from "expo-router";
import type { FollowupAction } from "../lib/types";
import { actionBlocked, actionTitle } from "../lib/followups";
import { Button, Note, s } from "./ui";

export function FollowupReceipt({ action }: { action: FollowupAction }) {
  return <View style={[s.card, { marginTop: 10, gap: 9 }]} accessibilityLiveRegion="polite">
    <Text style={s.cardTitle}>{actionTitle(action)}</Text>
    {action.reason && <Note tone={actionBlocked(action) ? "error" : undefined}>{action.reason}</Note>}
    {action.source_head && <Text selectable style={s.monospaced}>Source snapshot: {action.source_head}</Text>}
    {action.target_branch && <Text selectable style={s.bodyMuted}>Target branch: {action.target_branch}</Text>}
    {action.card_id && <Button title="Open linked task" variant="secondary" onPress={() => router.push({ pathname: "/card/[id]", params: { id: action.card_id! } })} />}
    {action.run_id && <Button title="Open linked run" variant="quiet" onPress={() => router.push({ pathname: "/run/[id]", params: { id: action.run_id! } })} />}
  </View>;
}
