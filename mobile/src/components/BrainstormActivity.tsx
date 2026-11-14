import React, { useState } from "react";
import { Text, View } from "react-native";
import type { BrainstormActivity as Activity } from "../lib/brainstormActivity";
import type { Message } from "../lib/types";
import { brainstormSystemNotice } from "../lib/brainstormActivity";
import { Button, colors, Icon, s } from "./ui";

/** Static status avoids pulsing/typing animation, including with reduced motion. */
export function BrainstormReplyActivity({ activity, compact = false }: { activity: Activity | null; compact?: boolean }) {
  if (!activity) return null;
  return <View accessibilityLiveRegion="polite" role="status" style={compact ? { gap: 3 } : [s.card, { gap: 8, backgroundColor: colors.accentSoft }]}>
    {!compact && <Text style={s.label}>MAIN BRAIN</Text>}
    <View style={s.row}><Icon name="spark" size={18} color={colors.accent} /><Text style={[s.body, { flex: 1, fontWeight: "600" }]}>{activity.title}</Text></View>
    {!compact && <Text style={s.bodyMuted}>{activity.detail}</Text>}
    {activity.connectionInterrupted && <Text style={s.tiny}>Connection interrupted · showing the latest known state.</Text>}
  </View>;
}

export function BrainstormSystemNotice({ message }: { message: Message }) {
  const [details, setDetails] = useState(false);
  const notice = brainstormSystemNotice(message);
  return <View style={[s.card, { gap: 8, backgroundColor: colors.redSoft }]}>
    <Text style={s.label}>KORDLET · SYSTEM NOTICE</Text>
    <Text style={s.body}>{notice.title}</Text>
    {!!notice.detail && <><Button title={details ? "Hide status details" : "Show status details"} variant="quiet" onPress={() => setDetails(value => !value)} />{details && <Text selectable style={s.bodyMuted}>{notice.detail}</Text>}</>}
  </View>;
}
