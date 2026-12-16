import React from "react";
import { Text, View } from "react-native";
import { colors, s } from "./ui";
import { sessionResume } from "../lib/evidence";
import type { HarnessSession, SessionScreenshots } from "../lib/types";

export function SessionEvidence({ session, screenshots }: { session: HarnessSession; screenshots?: SessionScreenshots }) {
  const resume = sessionResume(session);
  const mono = [s.monospaced, { fontSize: 13, lineHeight: 20 }];
  return <View style={{ gap: 10, borderTopWidth: 1, borderTopColor: colors.line, paddingTop: 14 }}>
    <Text style={[s.body, { fontWeight: "600" }]}>{resume.label}</Text>
    <Text selectable style={s.bodyMuted}>{session.harness === "claude" ? "Claude" : "Codex"} · {session.machine}</Text>
    <View style={{ gap: 4 }}><Text style={s.tiny}>Session ID</Text><Text selectable style={mono}>{session.session_id || session.id}</Text></View>
    <View style={{ gap: 4 }}><Text style={s.tiny}>Working directory on {session.machine}</Text><Text selectable style={mono}>{session.cwd}</Text></View>
    {resume.command ? <>
      <Text style={s.tiny}>Resume on the original machine · {session.shell === "powershell" ? "PowerShell" : "Shell"}</Text>
      <Text selectable accessibilityLabel="Resume command" style={mono}>{resume.command}</Text>
      <Text style={s.tiny}>Select the command to copy it. Use the same local user; the saved history and checkout must still exist on that machine.</Text>
    </> : <Text style={s.bodyMuted}>No resume command is available for this session.</Text>}
    {screenshots && <Text style={s.bodyMuted}>Advisory session screenshots: {screenshots.seen} seen · {screenshots.kept} kept · {screenshots.skipped} skipped. View them in captured evidence.</Text>}
    {!!session.desktop_hint && <Text style={s.tiny}>{session.desktop_hint}</Text>}
  </View>;
}
