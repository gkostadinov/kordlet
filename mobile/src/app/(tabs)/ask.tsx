import React, { useCallback, useEffect, useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import { Markdown } from "../../components/Markdown";
import { Button, colors, Note, s, Screen } from "../../components/ui";
import { answerOf, askPath, MAX_QUESTION, type Answer } from "../../screens/ask/model";
import { useLive } from "../../stream/useLive";
import { useSession } from "../../lib/session";
import { deviceDrafts } from "../../lib/deviceDrafts";
import { draftKey, loadDraft, saveDraft } from "../../lib/drafts";

/** Ask about the work, answered at once from live state (BUILD_PLAN P10-05). */
export default function Ask() {
  const { live, error: liveError } = useLive();
  const [question, setQuestion] = useState("");
  // Answers are kept with the controller they came from: another controller shows none of them.
  const [kept, setKept] = useState<{ from: unknown; items: { id: number; q: string; a: Answer }[] }>({ from: null, items: [] });
  const answers = kept.from === live ? kept.items : [];
  const nextId = useRef(0);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const asking = useRef(false);
  const { connection } = useSession();
  const key = connection ? draftKey(connection.url, "ask") : null;
  // A question typed before a restart is still there; it is never sent by itself.
  useEffect(() => {
    if (!key) return;
    let gone = false;
    void loadDraft(deviceDrafts, key).then((d) => {
      if (!gone && d) setQuestion((now) => now || d);
    });
    return () => {
      gone = true;
    };
  }, [key]);
  useEffect(() => {
    if (key) void saveDraft(deviceDrafts, key, question);
  }, [key, question]);
  const liveRef = useRef(live);
  useEffect(() => {
    liveRef.current = live;
  }, [live]);

  const ask = useCallback(async () => {
    const asked = question;
    const path = askPath(asked);
    const from = live;
    if (!from || !path || asking.current) return;
    asking.current = true;
    setBusy(true);
    try {
      const card = await from.api.call("GET", path);
      // An answer from a controller the screen has left is dropped.
      if (from !== liveRef.current) return;
      const id = nextId.current++;
      setKept((prior) => ({
        from: from,
        items: [{ id, q: asked.trim(), a: answerOf(card) }, ...(prior.from === from ? prior.items : [])].slice(0, 20),
      }));
      // A follow-up typed while this one was answered stays.
      setQuestion((now) => (now === asked ? "" : now));
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      asking.current = false;
      setBusy(false);
    }
  }, [live, question]);

  return (
    <Screen title="Ask" subtitle="Answered from what is happening now">
      {liveError && <Note tone="error">{liveError}</Note>}
      <TextInput
        accessibilityLabel="Question"
        value={question}
        onChangeText={setQuestion}
        placeholder="How is it going? What needs me?"
        placeholderTextColor={colors.muted}
        style={s.input}
        maxLength={MAX_QUESTION}
        onSubmitEditing={() => void ask()}
        returnKeyType="send"
      />
      <Button title="Ask" icon="send" busy={busy} disabled={!askPath(question) || !live} onPress={() => void ask()} />
      {error && <Note tone="error">{error}</Note>}
      {answers.map(({ id, q, a }) => (
        <View key={id} style={[s.card, { gap: 8 }]}>
          <Text style={s.cardTitle}>{q}</Text>
          <Markdown text={a.text} />
          <Text style={s.tiny}>{a.source}</Text>
          {a.limit && <Text style={s.tiny}>{a.limit}</Text>}
        </View>
      ))}
    </Screen>
  );
}
