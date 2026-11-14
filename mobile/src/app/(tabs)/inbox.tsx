import React, { useCallback, useEffect, useState } from "react";
import { Linking, RefreshControl, Text, View } from "react-native";
import { Button, colors, Empty, Loading, Note, s, Screen } from "../../components/ui";
import { useSession } from "../../lib/session";
import { useLive } from "../../stream/useLive";
import { buttonLabel, inboxItems, type InboxItem } from "../../screens/inbox/model";
import { declineAllowed } from "../../screens/approvals/policy";

/** Everything waiting for the owner, each with one action (BUILD_PLAN P10-05). */
export default function Inbox() {
  const { connection, locked } = useSession();
  const { live, tick } = useLive();
  const [items, setItems] = useState<InboxItem[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  const load = useCallback(async () => {
    if (!live || !connection) return;
    setLoading(true);
    try {
      const [stops, approvals] = await Promise.all([
        live.api.call("GET", "/api/v2/stops").catch(() => null),
        live.api.call("GET", "/api/v2/approvals").catch(() => null),
      ]);
      setItems(inboxItems(stops, approvals, !locked, connection.url));
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, [live, connection, locked]);

  // The stream says when something changed; the inbox is read again then, never polled.
  useEffect(() => {
    void load();
  }, [load, tick]);

  const act = useCallback(
    async (item: InboxItem, decline = false) => {
      if (!live) return;
      setBusy(item.id);
      try {
        const a = item.action;
        if (a.kind === "stop") {
          await live.api.call("POST", `/api/v2/stops/${encodeURIComponent(a.stopId)}/act`, { body: { action: a.actionId } });
        } else if (a.kind === "retry") {
          await live.api.call("POST", `/api/v1/runs/${encodeURIComponent(a.runId)}/retry`, {
            body: { job_id: a.jobId, idempotency_key: `mobile-${Date.now().toString(36)}` },
          });
        } else if (decline) {
          await live.api.call("POST", `/api/v2/approvals/${encodeURIComponent(a.approvalId)}/decide`, {
            body: { accepted: false, channel: "mobile" },
          });
        } else if (a.how.kind === "tap") {
          await live.api.call("POST", `/api/v2/approvals/${encodeURIComponent(a.approvalId)}/decide`, {
            body: { accepted: true, channel: "mobile" },
          });
        } else if (a.how.kind === "sheet") {
          await Linking.openURL(a.how.url);
        } else {
          setError(a.how.reason);
        }
        await load();
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      } finally {
        setBusy(null);
      }
    },
    [live, load],
  );

  return (
    <Screen
      title="Needs you"
      subtitle="One sentence, one button"
      refreshControl={
        <RefreshControl refreshing={loading && !!items} onRefresh={() => void load()} tintColor={colors.accent} />
      }
    >
      {error && <Note tone="error">{error}</Note>}
      {!items ? (
        <Loading />
      ) : items.length ? (
        items.map((item) => (
          <View key={item.id} style={[s.card, { gap: 8 }]}>
            <Text style={s.cardTitle}>{item.title}</Text>
            {!!item.why && <Text style={s.bodyMuted}>{item.why}</Text>}
            <View style={{ flexDirection: "row", gap: 8 }}>
              <Button
                title={buttonLabel(item)}
                busy={busy === item.id}
                disabled={item.action.kind === "approve" && item.action.how.kind === "unlock"}
                onPress={() => void act(item)}
              />
              {item.action.kind === "approve" && (
                <Button
                  title="Decline"
                  variant="secondary"
                  disabled={!declineAllowed(!locked) || busy === item.id}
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
