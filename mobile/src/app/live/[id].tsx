import React, { useCallback, useEffect, useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import { useLocalSearchParams } from "expo-router";
import { Button, colors, Note, s, Screen } from "../../components/ui";
import { useLive } from "../../stream/useLive";
import { currentStep } from "../../../../web/core/model.js";
import { deliveryWords, lineOf, steerBody, TranscriptModel, type Line, type SteerMode } from "../../screens/live/model";

/** A card live: the running step's transcript as it happens, and steering (BUILD_PLAN P10-05). */
export default function LiveCard() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { live, error: liveError, changes } = useLive();
  const [stepId, setStepId] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const [lines, setLines] = useState<Line[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [text, setText] = useState("");
  const [sent, setSent] = useState<{ key: string; text: string; mode: SteerMode; state: string }[]>([]);
  const model = useRef(new TranscriptModel({ maxEntries: 400 }));
  const reading = useRef(false);

  // The card's current step, read again when the stream reports a change.
  useEffect(() => {
    if (!live || !id) return;
    let gone = false;
    live.api
      .cardRuns(id)
      .then((page: { items: { steps: { id: string; status: string }[] }[] }) => {
        if (gone) return;
        const step = currentStep(page.items[0]?.steps ?? []);
        setStepId(step?.id ?? null);
        setRunning(step?.status === "running");
      })
      .catch((e: unknown) => !gone && setError(e instanceof Error ? e.message : String(e)));
    return () => {
      gone = true;
    };
  }, [live, id, changes]);

  // A new step starts a new transcript.
  useEffect(() => {
    model.current = new TranscriptModel({ maxEntries: 400 });
    setLines([]);
  }, [stepId]);

  /** Reads the stored entries after the cursor. */
  const read = useCallback(async () => {
    if (!live || !stepId || reading.current) return;
    reading.current = true;
    try {
      const page = await live.api.call(
        "GET",
        `/api/v1/jobs/${encodeURIComponent(stepId)}/transcript?after=${model.current.cursor}&limit=500`,
      );
      model.current.applyPage(Array.isArray(page?.entries) ? page.entries : []);
      setLines(model.current.ordered().map(lineOf));
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      reading.current = false;
    }
  }, [live, stepId]);

  useEffect(() => {
    void read();
  }, [read, changes]);

  // Token deltas grow the text in between; a delta for a stored entry, or lost deltas, read the transcript again.
  useEffect(() => {
    if (!live || !stepId) return undefined;
    const unwatch = live.store.watch(stepId);
    let reread: ReturnType<typeof setTimeout> | null = null;
    const off = live.store.subscribe((what: string, which: string) => {
      if (what === "delta.resync") void read();
      if (what !== "delta" || which !== stepId) return;
      let stored = false;
      for (const d of live.store.takeDeltas(stepId)) {
        if (model.current.applyDelta(d.item_id, d.text) === "stored") stored = true;
      }
      setLines(model.current.ordered().map(lineOf));
      if (stored && !reread) {
        reread = setTimeout(() => {
          reread = null;
          void read();
        }, 1000);
      }
    });
    return () => {
      off();
      unwatch();
      if (reread) clearTimeout(reread);
    };
  }, [live, stepId, read]);

  const steer = useCallback(
    async (mode: SteerMode) => {
      if (!live || !id) return;
      const body = steerBody(text, mode);
      if ("error" in body) {
        setError(body.error);
        return;
      }
      const key = `mobile-steer-${Date.now().toString(36)}`;
      setSent((prior) => [{ key, text: body.text, mode, state: "sending" }, ...prior]);
      setText("");
      try {
        const view = await live.api.steer(id, body, key);
        setSent((prior) => prior.map((m) => (m.key === key ? { ...m, state: view.delivery } : m)));
      } catch (e) {
        setSent((prior) => prior.map((m) => (m.key === key ? { ...m, state: "failed" } : m)));
        setError(e instanceof Error ? e.message : String(e));
      }
    },
    [live, id, text],
  );

  const tone = (t: Line["tone"]) =>
    t === "error" ? colors.red : t === "muted" ? colors.muted : t === "you" ? colors.accent : colors.ink;

  return (
    <Screen title="Live" subtitle={running ? "Working now" : "Not running"} back>
      {liveError && <Note tone="error">{liveError}</Note>}
      {error && <Note tone="error">{error}</Note>}
      {!stepId ? (
        <Text style={s.bodyMuted}>Nothing has run on this card yet.</Text>
      ) : (
        lines.map((l) => (
          <View key={l.id} style={{ gap: 2 }}>
            <Text style={[s.tiny, { color: tone(l.tone) }]}>
              {l.label}
              {l.running ? " · running" : ""}
            </Text>
            {!!l.text && <Text style={[s.body, { color: tone(l.tone) }]}>{l.text}</Text>}
          </View>
        ))
      )}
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
        <Text key={m.key} style={s.tiny}>
          {m.text.slice(0, 80)} · {m.state === "failed" ? "Failed to send" : deliveryWords(m.state, m.mode)}
        </Text>
      ))}
    </Screen>
  );
}
