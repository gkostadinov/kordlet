import React, { useCallback, useEffect, useRef, useState } from "react";
import { RefreshControl, Text, View } from "react-native";
import { Button, colors, Empty, Loading, Note, s, Screen } from "../../components/ui";
import { useSession } from "../../lib/session";
import { useLive } from "../../stream/useLive";
import { actionKey, buttonLabel, digestHeading, inboxItems, needsUnlock, type InboxItem } from "../../screens/inbox/model";
import { confirmFailure, PREFERENCES_TITLE } from "../../../../web/core/preferences.js";
import { approveAction, declineAllowed } from "../../screens/approvals/policy";
import { openApprovalSheet } from "../../screens/approvals/sheet";
import { appDecision } from "../../screens/computerUse/model";
import { enablePush } from "../../push/notifications";
import { registerDevice } from "../../push/register";

/** Everything waiting for the owner, each with one action (BUILD_PLAN P10-05). */
export default function Inbox() {
  const { connection, locked } = useSession();
  const { live, error: liveError, changes } = useLive();
  const [items, setItems] = useState<InboxItem[] | null>(null);
  /** The daily digest's heading and when the last one went, while the inbox lists its stops. */
  const [digest, setDigest] = useState<{ title: string; last: string } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [prefError, setPrefError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [push, setPush] = useState<string | null>(null);
  /** The newest load: an older one that finishes later is dropped. */
  const generation = useRef(0);
  const mounted = useRef(true);
  /** The last answers read, so the time left to a stop's default is redrawn each minute without reading them again. */
  const answers = useRef<[unknown, unknown, unknown, unknown] | null>(null);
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
      // The rules waiting for the owner's OK are read too; a controller without memory simply has none, and any
      // other failure is said, so a missing list never reads as "nothing waiting".
      // The daily digest is read too; one that cannot be read (an older controller) leaves its stops with the rest.
      const [stops, approvals, preferences, digestAnswer] = await Promise.all([
        live.api.call("GET", "/api/v2/stops"),
        live.api.call("GET", "/api/v2/approvals"),
        live.api.preferences().then(
          (answer: unknown) => ({ answer, failed: null as string | null }),
          (e: unknown) => ({
            answer: null,
            failed:
              (e as { code?: unknown })?.code === "memory_unavailable"
                ? null
                : `Could not read the rules waiting for your OK: ${e instanceof Error ? e.message : String(e)}`,
          }),
        ),
        live.api.call("GET", "/api/v2/stops/digest").catch(() => null),
      ]);
      if (!mounted.current || mine !== generation.current) return;
      answers.current = [stops, approvals, preferences.answer, digestAnswer];
      const now = Date.now();
      setItems(inboxItems(stops, approvals, !locked, connection.url, preferences.answer, now, digestAnswer));
      setDigest(digestHeading(digestAnswer, stops, now));
      setPrefError(preferences.failed);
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

  // The time left to a stop's default counts down while the inbox is open, and how long a digest stop has been open
  // and since when the last digest went grow with it.
  useEffect(() => {
    if (!connection || !items?.some((i) => i.next || i.digest)) return;
    const t = setInterval(() => {
      const a = answers.current;
      if (!a || !mounted.current) return;
      const now = Date.now();
      setItems(inboxItems(a[0], a[1], !locked, connection.url, a[2], now, a[3]));
      setDigest(digestHeading(a[3], a[0], now));
    }, 60_000);
    return () => clearInterval(t);
  }, [items, locked, connection]);

  const act = useCallback(
    async (item: InboxItem, decline = false, other?: string) => {
      if (!live || !connection || acting.current) return;
      acting.current = true;
      setBusy(item.id);
      // The same tap retried is the same request; the same run waiting again later is a new one. A stop's other
      // button (`other`: Retry or Cancel beside the primary one) is a request of its own.
      const key = actionKey(item, decline, other);
      try {
        const a = item.action;
        if (a.kind === "stop") {
          await live.api.call("POST", `/api/v2/stops/${encodeURIComponent(a.stopId)}/act`, {
            body: { action: other ?? a.actionId },
            key,
          });
        } else if (a.kind === "confirm") {
          // Only this tap confirms, and only on an unlocked device, checked now rather than at the last read.
          if (locked) throw new Error("Unlock this device first.");
          try {
            await live.api.confirmPreference(a.preferenceId, key);
          } catch (e) {
            throw new Error(confirmFailure(e).text);
          }
        } else if (a.kind === "app") {
          // Approve once, Approve and allow on the machine, or Decline (COMPUTER-USE-REQUEST-01): only on an unlocked
          // device, checked now.
          if (locked) throw new Error("Unlock this device first.");
          const choice = other === "allow" || other === "decline" ? other : "once";
          const r = appDecision(a.workerId, a.approvalId, choice);
          await live.api.call(r.method, r.path, { body: r.body, key });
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
            // The page signs in with its own passkey. On iOS this returns when the sheet closes and `load()` below
            // shows what is left; on Android it returns at once, and the stream brings the decision when it lands.
            await openApprovalSheet(how.url);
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
            setPush((await registerDevice(live?.api, r.token)).message);
          })()
        }
      />
      {push && <Note>{push}</Note>}
      {liveError && <Note tone="error">{liveError}</Note>}
      {error && <Note tone="error">{error}</Note>}
      {prefError && <Note tone="error">{prefError}</Note>}
      {!items ? (
        liveError || error ? null : <Loading />
      ) : items.length ? (
        items.map((item, i) => (
          <View key={item.id} style={{ gap: 8 }}>
            {item.digest && i === 0 && digest && (
              <View style={{ gap: 4 }}>
                <Text style={s.sectionHeading}>{digest.title}</Text>
                <Text style={s.bodyMuted}>{digest.last}</Text>
              </View>
            )}
            {!item.digest && items[i - 1]?.digest && item.action.kind !== "confirm" && (
              <Text style={s.sectionHeading}>Also needs you</Text>
            )}
            {item.action.kind === "confirm" && items[i - 1]?.action.kind !== "confirm" && (
              <Text style={s.sectionHeading}>{PREFERENCES_TITLE}</Text>
            )}
            <View style={[s.card, { gap: 8 }, item.digest ? { borderColor: colors.amber } : null]}>
              <Text style={s.cardTitle}>{item.title}</Text>
              {!!item.facts && <Text style={s.body}>{item.facts}</Text>}
              {!!item.why && <Text style={s.bodyMuted}>{item.why}</Text>}
              {item.scope && (
                <View style={{ gap: 4 }}>
                  <Text style={s.body}>Level: {item.scope.level}</Text>
                  <Text style={s.label}>APPS</Text>
                  {item.scope.apps.length ? item.scope.apps.map((app) => <Text key={app} style={s.body}>• {app}</Text>) : <Text style={s.bodyMuted}>None</Text>}
                  <Text style={s.label}>SITES</Text>
                  {item.scope.sites.length ? item.scope.sites.map((site) => <Text key={site} style={s.body}>• {site}</Text>) : <Text style={s.bodyMuted}>None</Text>}
                </View>
              )}
              {!!item.next && <Text style={s.body}>{item.next}</Text>}
              <View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}>
                <Button
                  title={buttonLabel(item)}
                  busy={busy === item.id}
                  disabled={busy !== null || needsUnlock(item)}
                  onPress={() => void act(item)}
                />
                {(item.more ?? []).map((m) => (
                  <Button
                    key={m.actionId}
                    title={m.label}
                    variant="secondary"
                    disabled={busy !== null || (item.action.kind === "app" && needsUnlock(item))}
                    onPress={() => void act(item, false, m.actionId)}
                  />
                ))}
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
          </View>
        ))
      ) : prefError ? null : (
        <Empty title="Nothing needs you" text="Kordlet will tell you when something does." icon="check" />
      )}
    </Screen>
  );
}
