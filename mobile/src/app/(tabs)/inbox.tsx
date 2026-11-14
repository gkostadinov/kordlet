import React, { useCallback, useEffect, useRef, useState } from "react";
import { Linking, RefreshControl, Text, View } from "react-native";
import { Button, colors, Empty, Loading, Note, s, Screen } from "../../components/ui";
import { useSession } from "../../lib/session";
import { useLive } from "../../stream/useLive";
import { buttonLabel, inboxItems, type InboxItem } from "../../screens/inbox/model";
import { approveAction, declineAllowed } from "../../screens/approvals/policy";
import { enablePush } from "../../push/notifications";

/** Everything waiting for the owner, each with one action (BUILD_PLAN P10-05). */
export default function Inbox() {
  const { connection, locked } = useSession();
  const { live, error: liveError, changes } = useLive();
  const [items, setItems] = useState<InboxItem[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [push, setPush] = useState<string | null>(null);
  /** The newest load: an older one that finishes later is dropped. */
  const generation = useRef(0);
  const mounted = useRef(true);
  /** An action in flight, so a fast second tap sends nothing. */
  const acting = useRef(false);
  useEffect(
    () => () => {
      mounted.current = false;
    },
    [],
  );

  const load = useCallback(async () => {
    if (!live || !connection) return;
    const mine = ++generation.current;
    setLoading(true);
    try {
      // Both must answer: an inbox that could not be read is never shown as empty.
      const [stops, approvals] = await Promise.all([
        live.api.call("GET", "/api/v2/stops"),
        live.api.call("GET", "/api/v2/approvals"),
      ]);
      if (!mounted.current || mine !== generation.current) return;
      setItems(inboxItems(stops, approvals, !locked, connection.url));
      setError(null);
    } catch (e) {
      if (!mounted.current || mine !== generation.current) return;
      setError(`Could not read what needs you: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      if (mounted.current && mine === generation.current) setLoading(false);
    }
  }, [live, connection, locked]);

  // The stream says when something changed; the inbox is read again then, never polled.
  useEffect(() => {
    const t = setTimeout(() => void load(), 0);
    return () => clearTimeout(t);
  }, [load, changes]);

  const act = useCallback(
    async (item: InboxItem, decline = false) => {
      if (!live || !connection || acting.current) return;
      acting.current = true;
      setBusy(item.id);
      // The same tap retried is the same request.
      const key = `mobile-${item.id}-${decline ? "decline" : "act"}`.slice(0, 128);
      try {
        const a = item.action;
        if (a.kind === "stop") {
          await live.api.call("POST", `/api/v2/stops/${encodeURIComponent(a.stopId)}/act`, {
            body: { action: a.actionId },
            key,
          });
        } else if (a.kind === "retry") {
          await live.api.call("POST", `/api/v1/runs/${encodeURIComponent(a.runId)}/retry`, {
            body: { job_id: a.jobId, idempotency_key: key },
            key,
          });
        } else {
          // What approving takes is decided now, on the device as it is now, not as it was at the last read.
          const how = approveAction(a.tier, !locked, connection.url, a.approvalId);
          if (locked) throw new Error("Unlock this device first.");
          if (decline) {
            await live.api.call("POST", `/api/v2/approvals/${encodeURIComponent(a.approvalId)}/decide`, {
              body: { accepted: false, channel: "mobile" },
              key,
            });
          } else if (how.kind === "tap") {
            await live.api.call("POST", `/api/v2/approvals/${encodeURIComponent(a.approvalId)}/decide`, {
              body: { accepted: true, channel: "mobile" },
              key,
            });
          } else if (how.kind === "sheet") {
            await Linking.openURL(how.url);
          } else {
            throw new Error(how.kind === "human" || how.kind === "unlock" ? how.reason : "This approval cannot be taken here.");
          }
        }
        await load();
      } catch (e) {
        if (mounted.current) setError(e instanceof Error ? e.message : String(e));
      } finally {
        acting.current = false;
        if (mounted.current) setBusy(null);
      }
    },
    [live, connection, locked, load],
  );

  return (
    <Screen
      title="Needs you"
      subtitle="One sentence, one button"
      refreshControl={
        <RefreshControl refreshing={loading && !!items} onRefresh={() => void load()} tintColor={colors.accent} />
      }
    >
      <Button
        title="Turn on notifications"
        variant="secondary"
        icon="shield"
        onPress={() =>
          void (async () => {
            const r = await enablePush();
            if (!r.ok) {
              setPush(r.reason);
              return;
            }
            try {
              // The controller sends through Expo's push service to this token: a fixed sentence and an id only.
              await live?.api.call("POST", "/api/v2/push/devices", { body: { token: r.token } });
              setPush("Notifications are on for this phone. They say only that something needs you, never what.");
            } catch (e) {
              setPush(`This phone has a push token, but the controller did not take it: ${e instanceof Error ? e.message : String(e)}`);
            }
          })()
        }
      />
      {push && <Note>{push}</Note>}
      {liveError && <Note tone="error">{liveError}</Note>}
      {error && <Note tone="error">{error}</Note>}
      {!items ? (
        liveError || error ? null : <Loading />
      ) : items.length ? (
        items.map((item) => (
          <View key={item.id} style={[s.card, { gap: 8 }]}>
            <Text style={s.cardTitle}>{item.title}</Text>
            {!!item.why && <Text style={s.bodyMuted}>{item.why}</Text>}
            <View style={{ flexDirection: "row", gap: 8 }}>
              <Button
                title={buttonLabel(item)}
                busy={busy === item.id}
                disabled={busy !== null || (item.action.kind === "approve" && item.action.how.kind === "unlock")}
                onPress={() => void act(item)}
              />
              {item.action.kind === "approve" && (
                <Button
                  title="Decline"
                  variant="secondary"
                  disabled={!declineAllowed(!locked) || busy !== null}
                  onPress={() => void act(item, true)}
                />
              )}
            </View>
          </View>
        ))
      ) : (
        <Empty title="Nothing needs you" text="Kordlet will tell you when something does." icon="check" />
      )}
    </Screen>
  );
}
