// The Computer use section of the card screen (COMPUTER-USE-REQUEST-01): what the card asks of the screen (None,
// Browser or Desktop, with its apps and sites), whether it is in force or waits for the owner (who asked, and a way to
// the approval), the app approvals of its steps, why a step waits, and what a session was refused, with a way to add
// that to the card or to the machine's allow-list. The owner changes the request here; Save posts
// `/api/v2/cards/<id>/computer-use` with an Idempotency-Key kept across a retry. The words are the web app's.

import React, { useMemo, useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import * as Crypto from "expo-crypto";
import { router } from "expo-router";
import { Button, Choice, colors, Note, Pill, s, SectionTitle } from "./ui";
import { useSession } from "../lib/session";
import { errorMessage } from "../lib/security";
import { authHeaders, usableBase } from "../stream/client";
import { createClient } from "../../../web/core/protocol.js";
import {
  APPS_HINT,
  APPS_OFF_HINT,
  LEVEL_HINTS,
  REQUEST_LEVELS,
  SITES_HINT,
  SITES_OFF_HINT,
  cardComputerUse,
  changeMachineApps,
  draftBody,
  draftOf,
  draftWith,
  fieldsOf,
  newSender,
  sameAsInForce,
  saveComputerUse,
  type CardComputerUse,
  type Draft,
  type Sender,
} from "../screens/computerUse/model";

/** The phone's v2 sender of mutations for the connected controller, or null before a connection. */
export function useV2Sender(): Sender | null {
  const { connection } = useSession();
  return useMemo(() => {
    const base = connection ? usableBase(connection.url) : null;
    if (!connection || !base) return null;
    const client = createClient({ base, headers: authHeaders(connection) });
    return newSender((method, path, o) => client.call(method, path, o), () => `k-${Crypto.randomUUID()}`);
  }, [connection]);
}

const APP_PILL: Record<string, string> = { approved: "verified", declined: "failed", pending: "attention" };

/** The waiting, amber box. */
function Box({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <View style={{ backgroundColor: colors.amberSoft, borderLeftWidth: 3, borderLeftColor: colors.amber, borderRadius: 9, padding: 12, gap: 4 }}>
      <Text style={[s.body, { fontWeight: "600" }]}>{title}</Text>
      {children}
    </View>
  );
}

function Editor({
  start,
  view,
  busy,
  error,
  onSave,
  onCancel,
}: {
  start: Draft;
  view: CardComputerUse;
  busy: boolean;
  error: string | null;
  onSave: (draft: Draft) => void;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState<Draft>(start);
  const fields = fieldsOf(draft.level);
  const checked = draftBody(draft);
  const fieldError = (field: string) => (!checked.ok && checked.field === field ? checked.error : null);
  const unchanged = checked.ok && sameAsInForce(checked.body, view) && !view.pending;
  const input = (key: "apps" | "sites", enabled: boolean, placeholder: string) => (
    <TextInput
      accessibilityLabel={key === "apps" ? "Apps" : "Sites"}
      value={draft[key]}
      onChangeText={(text) => setDraft({ ...draft, [key]: text })}
      editable={enabled && !busy}
      multiline
      placeholder={enabled ? placeholder : ""}
      placeholderTextColor={colors.muted}
      autoCapitalize="none"
      autoCorrect={false}
      style={[
        s.input,
        { minHeight: 84, textAlignVertical: "top", fontFamily: "monospace", fontSize: 13 },
        !enabled && s.disabled,
        fieldError(key) ? { borderColor: colors.red } : null,
      ]}
    />
  );
  return (
    <View style={{ gap: 10 }}>
      <Text style={s.fieldLabel}>LEVEL</Text>
      {REQUEST_LEVELS.map((l) => (
        <Choice key={l.value} title={l.label} subtitle={LEVEL_HINTS[l.value]} selected={draft.level === l.value} onPress={() => setDraft({ ...draft, level: l.value })} />
      ))}
      <View>
        <Text style={s.fieldLabel}>APPS</Text>
        {input("apps", fields.apps, "Safari\ncom.apple.Notes")}
        <Text style={s.tiny}>{fields.apps ? APPS_HINT : APPS_OFF_HINT}</Text>
        {fieldError("apps") && <Note tone="error">{fieldError("apps")}</Note>}
      </View>
      <View>
        <Text style={s.fieldLabel}>SITES</Text>
        {input("sites", fields.sites, "https://example.com\n*.example.com")}
        <Text style={s.tiny}>{fields.sites ? SITES_HINT : SITES_OFF_HINT}</Text>
        {fieldError("sites") && <Note tone="error">{fieldError("sites")}</Note>}
      </View>
      {error && <Note tone="error">{error}</Note>}
      <View style={s.row}>
        <Button title="Save" icon="check" busy={busy} disabled={busy || !checked.ok || unchanged} onPress={() => onSave(draft)} style={{ flex: 1 }} />
        <Button title="Cancel" variant="secondary" disabled={busy} onPress={onCancel} />
      </View>
      {unchanged && <Text style={s.tiny}>Nothing to save.</Text>}
    </View>
  );
}

/** The section. `card` is the card as the controller answers it; `refresh` reads it again after a change. */
export function ComputerUseSection({ card, readOnly, refresh }: { card: { id: string; computer_use?: unknown }; readOnly: boolean; refresh: () => Promise<unknown> }) {
  const sender = useV2Sender();
  const view = cardComputerUse(card);
  const [editing, setEditing] = useState<{ draft: Draft; key: number } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [said, setSaid] = useState<string | null>(null);
  const acting = useRef(false);

  async function save(draft: Draft) {
    if (!sender || acting.current) return;
    acting.current = true;
    setBusy(true);
    setError(null);
    try {
      await saveComputerUse(sender, card.id, draft);
      setEditing(null);
      setSaid(draft.level === "none" ? "This card no longer asks for computer use." : "Computer use saved.");
      await refresh();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      acting.current = false;
      setBusy(false);
    }
  }
  async function allow(workerId: string, machine: string, app: string) {
    if (!sender || acting.current) return;
    acting.current = true;
    setBusy(true);
    setError(null);
    try {
      await changeMachineApps(sender, workerId, machine, [], "add", [app]);
      setSaid(`${app} is allowed on ${machine}.`);
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      acting.current = false;
      setBusy(false);
    }
  }
  const open = (draft: Draft) => {
    setError(null);
    setSaid(null);
    setEditing({ draft, key: (editing?.key ?? 0) + 1 });
  };

  return (
    <>
      <SectionTitle aside={view.stateLabel}>Computer use</SectionTitle>
      <View style={[s.card, { gap: 10 }, view.state === "pending" ? { borderColor: colors.amber } : null]}>
        <View style={{ gap: 2 }}>
          <Text selectable style={[s.body, { fontWeight: "600" }]}>{view.request ? view.request.summary : "No computer use"}</Text>
          {view.request && <Text style={s.tiny}>{view.request.byText}</Text>}
        </View>
        {view.pending && (
          <Box title="A request waits for your approval">
            <Text style={s.body}>{view.pending.text}</Text>
            {view.pending.approvalId && <Button title="Open in Needs you" variant="quiet" onPress={() => router.push("/inbox")} style={{ alignSelf: "flex-start", minHeight: 34, paddingVertical: 5 }} />}
          </Box>
        )}
        {view.waiting && (
          <Box title={view.waiting.stage ? `The ${view.waiting.stage} step waits` : "A step waits"}>
            <Text style={s.body}>{view.waiting.message}</Text>
            {view.waiting.missing.map((m) => (
              <Text key={`${m.workerId}-${m.text}`} style={s.body}>· {m.text}</Text>
            ))}
            <Text style={s.tiny}>{view.waiting.hint}</Text>
          </Box>
        )}
        {view.appApprovals.length > 0 && (
          <View style={{ gap: 6 }}>
            <Text style={s.label}>APPS ON EACH MACHINE</Text>
            {view.appApprovals.map((a) => (
              <View key={`${a.workerId}-${a.app}`} style={s.spread}>
                <Text style={[s.body, { flex: 1 }]}>
                  <Text style={{ fontWeight: "600" }}>{a.app}</Text> on {a.machine}
                </Text>
                <Pill status={APP_PILL[a.state]} label={a.stateText} />
              </View>
            ))}
            {view.appApprovals.some((a) => a.state === "pending") && (
              <Button title="Decide in Needs you" variant="quiet" onPress={() => router.push("/inbox")} style={{ alignSelf: "flex-start", minHeight: 34, paddingVertical: 5 }} />
            )}
          </View>
        )}
        {view.notes.length > 0 && (
          <View style={{ gap: 8 }}>
            <Text style={s.label}>REFUSED DURING A SESSION</Text>
            {view.notes.map((n, i) => (
              <View key={`${n.jobId}-${n.kind}-${n.name}-${i}`} style={{ gap: 2 }}>
                <Text style={s.body}>{n.text}</Text>
                {!!n.where && <Text style={s.tiny}>{n.where}</Text>}
                {!readOnly && (
                  <View style={[s.row, { flexWrap: "wrap", gap: 4 }]}>
                    {n.canAddToCard && (
                      <Button title="Add to the card" variant="quiet" accessibilityLabel={`Add ${n.name} to the card`} disabled={busy} onPress={() => open(draftWith(editing?.draft ?? draftOf(view), n))} style={{ minHeight: 34, paddingVertical: 5 }} />
                    )}
                    {n.kind === "app" && !!n.workerId && (
                      <Button title={`Allow on ${n.machine}`} variant="quiet" accessibilityLabel={`Allow ${n.name} on ${n.machine}`} disabled={busy} onPress={() => void allow(n.workerId, n.machine, n.name)} style={{ minHeight: 34, paddingVertical: 5 }} />
                    )}
                  </View>
                )}
              </View>
            ))}
          </View>
        )}
        {said && !editing && <Note tone="green">{said}</Note>}
        {error && !editing && <Note tone="error">{error}</Note>}
        {!readOnly && !editing && (
          <Button title="Change computer use" variant="secondary" disabled={!sender} onPress={() => open(draftOf(view))} />
        )}
        {!readOnly && editing && (
          <Editor key={editing.key} start={editing.draft} view={view} busy={busy} error={error} onSave={(d) => void save(d)} onCancel={() => setEditing(null)} />
        )}
      </View>
    </>
  );
}
