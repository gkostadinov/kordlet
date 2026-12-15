import React, { useCallback, useEffect, useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import { useLocalSearchParams } from "expo-router";
import { Button, colors, Note, s, Screen } from "../../components/ui";
import { useLive } from "../../stream/useLive";
import { useSession } from "../../lib/session";
import { deviceDrafts } from "../../lib/deviceDrafts";
import { draftKey, loadDraft, saveDraft } from "../../lib/drafts";
import { currentStep } from "../../../../web/core/model.js";
import { deliveryWords, lineOf, steerBody, TranscriptModel, type Line, type SteerMode } from "../../screens/live/model";

/** A message sent to the agent: what, how, its idempotency key (kept for a retry) and its delivery. */
interface Sent {
  key: string;
  text: string;
  mode: SteerMode;
  state: string;
}

const newKey = () => `mobile-steer-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;

/** A card live: the running step's transcript as it happens, and steering (BUILD_PLAN P10-05). */
export default function LiveCard() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { live, error: liveError, changes } = useLive();
  const [stepId, setStepId] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  // The lines shown, with the step they belong to: another step shows none of them.
  const [shown, setShown] = useState<{ step: string | null; lines: Line[] }>({ step: null, lines: [] });
  const [error, setError] = useState<string | null>(null);
  const [text, setText] = useState("");
  const [sent, setSent] = useState<Sent[]>([]);
  /** The transcript of the step shown, with the step it belongs to: a response for another step is dropped. */
  const view = useRef<{ step: string | null; model: TranscriptModel }>({ step: null, model: new TranscriptModel({ maxEntries: 400 }) });
  const reading = useRef(false);
  const again = useRef(false);
  const sending = useRef(false);
  const mounted = useRef(true);
  const { connection } = useSession();
  const draft = connection && id ? draftKey(connection.url, `live-${id}`) : null;
  // Guidance typed before a restart is still there; it is never sent by itself.
  useEffect(() => {
    if (!draft) return;
    let gone = false;
    void loadDraft(deviceDrafts, draft).then((d) => {
      if (!gone && d) setText((now) => now || d);
    });
    return () => {
      gone = true;
    };
  }, [draft]);
  useEffect(() => {
    if (draft) void saveDraft(deviceDrafts, draft, text);
  }, [draft, text]);
  useEffect(
    () => () => {
      mounted.current = false;
    },
    [],
  );

  // The card's current step, read again when the stream reports a change.
  useEffect(() => {
    if (!live || !id) return;
    let gone = false;
    live.api
      .cardRuns(id)
      .then((page) => {
        if (gone || !mounted.current) return;
        const step = currentStep(page.items[0]?.steps ?? []);
        setStepId(step?.id ?? null);
        setRunning(step?.status === "running");
      })
      .catch((e: unknown) => !gone && mounted.current && setError(e instanceof Error ? e.message : String(e)));
    return () => {
      gone = true;
    };
  }, [live, id, changes]);

  // A new step starts a new transcript.
  useEffect(() => {
    view.current = { step: stepId, model: new TranscriptModel({ maxEntries: 400 }) };
  }, [stepId]);
  const lines = shown.step === stepId ? shown.lines : [];

  /** Reads the stored entries after the cursor; a read asked for while one runs runs right after it. */
  const read = useCallback(async () => {
    if (!live || !stepId) return;
    if (reading.current) {
      again.current = true;
      return;
    }
    reading.current = true;
    try {
      do {
        again.current = false;
        const mine = view.current;
        if (mine.step !== stepId) break;
        const page = await live.api.call(
          "GET",
          `/api/v1/jobs/${encodeURIComponent(stepId)}/transcript?after=${mine.model.cursor}&limit=500`,
        );
        if (!mounted.current || view.current !== mine) break;
        mine.model.applyPage(Array.isArray(page?.entries) ? page.entries : []);
        setShown({ step: mine.step, lines: mine.model.ordered().map(lineOf) });
        setError(null);
      } while (again.current);
    } catch (e) {
      if (mounted.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      reading.current = false;
    }
  }, [live, stepId]);

  useEffect(() => {
    void read();
  }, [read, changes]);

  // Token deltas grow the text in between; the step's own progress, a delta for a stored entry, or lost deltas
  // read the transcript again.
  useEffect(() => {
    if (!live || !stepId) return undefined;
    const unwatch = live.store.watch(stepId);
    let reread: ReturnType<typeof setTimeout> | null = null;
    const later = () => {
      if (reread) return;
      reread = setTimeout(() => {
        reread = null;
        void read();
      }, 1000);
    };
    const off = live.store.subscribe((what: string, which: string) => {
      if (what === "delta.resync" || (what === "step" && which === stepId)) later();
      if (what !== "delta" || which !== stepId) return;
      const mine = view.current;
      if (mine.step !== stepId) return;
      let stored = false;
      for (const d of live.store.takeDeltas(stepId)) {
        if (mine.model.applyDelta(d.item_id, d.text) === "stored") stored = true;
      }
      if (mounted.current) setShown({ step: mine.step, lines: mine.model.ordered().map(lineOf) });
      if (stored) later();
    });
    return () => {
      off();
      unwatch();
      if (reread) clearTimeout(reread);
    };
  }, [live, stepId, read]);

  /** Sends one message; a retry reuses its key, so it never steers twice. */
  const deliver = useCallback(
    async (m: Sent) => {
      if (!live || !id) return;
      try {
        const answer = await live.api.steer(id, { text: m.text, mode: m.mode }, m.key);
        if (mounted.current) setSent((prior) => prior.map((x) => (x.key === m.key ? { ...x, state: answer.delivery } : x)));
      } catch (e) {
        if (!mounted.current) return;
        setSent((prior) => prior.map((x) => (x.key === m.key ? { ...x, state: "failed" } : x)));
        setError(e instanceof Error ? e.message : String(e));
      }
    },
    [live, id],
  );

  const steer = useCallback(
    async (mode: SteerMode) => {
      if (sending.current) return;
      const body = steerBody(text, mode);
      if ("error" in body) {
        setError(body.error);
        return;
      }
      sending.current = true;
      const m: Sent = { key: newKey(), text: body.text, mode, state: "sending" };
      setSent((prior) => [m, ...prior]);
      setText("");
      try {
        await deliver(m);
      } finally {
        sending.current = false;
      }
    },
    [text, deliver],
  );

  const tone = (t: Line["tone"]) =>
    t === "error" ? colors.red : t === "muted" ? colors.muted : t === "you" ? colors.accent : colors.ink;

  return (
    <Screen title="Live" subtitle={running ? "Working now" : "Not running"} back>
      {liveError && <Note tone="error">{liveError}</Note>}
      {error && <Note tone="error">{error}</Note>}
      <TextInput
        accessibilityLabel="Guidance"
        value={text}
        onChangeText={setText}
        placeholder={running ? "Guide the agent…" : "Nothing is running that can take guidance"}
        placeholderTextColor={colors.muted}
        editable={running}
        multiline
        style={s.input}
      />
      <View style={{ flexDirection: "row", gap: 8 }}>
        <Button title="Send" icon="send" disabled={!running || !text.trim()} onPress={() => void steer("queue")} />
        <Button title="Interrupt" variant="danger" disabled={!running || !text.trim()} onPress={() => void steer("interrupt")} />
      </View>
      {sent.map((m) => (
        <View key={m.key} style={{ flexDirection: "row", gap: 8, alignItems: "center" }}>
          <Text style={[s.tiny, { flex: 1 }]}>
            {m.text.slice(0, 80)} · {m.state === "failed" ? "Failed to send" : deliveryWords(m.state, m.mode)}
          </Text>
          {m.state === "failed" && (
            <Button
              title="Retry"
              variant="quiet"
              onPress={() => {
                setSent((prior) => prior.map((x) => (x.key === m.key ? { ...x, state: "sending" } : x)));
                void deliver(m);
              }}
            />
          )}
        </View>
      ))}
      {!stepId ? (
        <Text style={s.bodyMuted}>Nothing has run on this card yet.</Text>
      ) : (
        lines
          .slice()
          .reverse()
          .map((l) => (
            <View key={l.id} style={{ gap: 2 }}>
              <Text style={[s.tiny, { color: tone(l.tone) }]}>
                {l.label}
                {l.dir ? ` · in ${l.dir}` : ""}
                {l.running ? " · running" : ""}
              </Text>
              {!!l.text && <Text style={[s.body, { color: tone(l.tone) }]}>{l.text}</Text>}
              {!!l.code && <Text style={[s.monospaced, { fontSize: 13, lineHeight: 20, color: tone(l.tone) }]}>{l.code}</Text>}
            </View>
          ))
      )}
    </Screen>
  );
}
