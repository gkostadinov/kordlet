// The apps a machine allows for every card (COMPUTER-USE-REQUEST-01), on the Machines tab: a card's step that lists
// one of them starts there without asking; any other listed app waits for the owner's approval. The owner removes an
// app or adds one (`POST /api/v2/machines/<id>/apps`, with an Idempotency-Key kept across a retry). Under them, which
// agents can approve listed apps and sites ahead of time, as the worker reports.

import React, { useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import { Button, colors, Note, s } from "./ui";
import { errorMessage } from "../lib/security";
import { useV2Sender } from "./ComputerUseSection";
import { allowListView, changeMachineApps } from "../screens/computerUse/model";

export function MachineApps({
  id,
  name,
  machine,
  refresh,
}: {
  id: string;
  name: string;
  /** The machine's entry in the owner's `GET /api/v2/machines`, `undefined` when that list did not load. */
  machine: Record<string, unknown> | undefined;
  refresh: () => Promise<unknown>;
}) {
  const sender = useV2Sender();
  const view = allowListView(machine, !!sender);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const acting = useRef(false);
  if (machine === undefined) return null;
  async function change(action: "add" | "remove", app: string) {
    if (!sender || acting.current) return;
    acting.current = true;
    setBusy(action === "add" ? "+" : app);
    setError(null);
    try {
      await changeMachineApps(sender, id, name, view.apps, action, [app]);
      if (action === "add") setText("");
      await refresh();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      acting.current = false;
      setBusy(null);
    }
  }
  return (
    <View style={{ gap: 8 }}>
      <Text style={s.label}>APPS ALLOWED FOR EVERY CARD</Text>
      {view.apps.length === 0 && <Text style={s.tiny}>None yet: every app a card lists waits for your approval on this machine.</Text>}
      {view.apps.map((app) => (
        <View key={app} style={s.spread}>
          <Text selectable style={[s.body, { flex: 1, fontFamily: "monospace", fontSize: 13 }]}>{app}</Text>
          {view.editable && (
            <Button
              title="Remove"
              variant="quiet"
              accessibilityLabel={`Remove ${app} from the apps ${name} allows`}
              busy={busy === app}
              disabled={busy !== null}
              onPress={() => void change("remove", app)}
              style={{ minHeight: 34, paddingVertical: 5 }}
            />
          )}
        </View>
      ))}
      {view.editable && (
        <View style={[s.row, { alignItems: "center" }]}>
          <TextInput
            accessibilityLabel={`An app to allow on ${name}`}
            value={text}
            onChangeText={setText}
            placeholder="Safari or com.apple.Notes"
            placeholderTextColor={colors.muted}
            style={[s.input, { flex: 1, minHeight: 42, paddingVertical: 8 }]}
            autoCapitalize="none"
            autoCorrect={false}
            maxLength={128}
            onSubmitEditing={() => void change("add", text)}
          />
          <Button title="Add app" icon="plus" variant="secondary" busy={busy === "+"} disabled={busy !== null} onPress={() => void change("add", text)} />
        </View>
      )}
      {!!error && <Note tone="error">{error}</Note>}
      {view.settle.map((l) => (
        <Text key={l.harness} style={s.tiny}>{l.text}</Text>
      ))}
    </View>
  );
}
