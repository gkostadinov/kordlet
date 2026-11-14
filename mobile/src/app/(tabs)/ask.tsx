import React, { useCallback, useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import { Markdown } from "../../components/Markdown";
import { Button, Note, s, Screen } from "../../components/ui";
import { answerOf, askPath, MAX_QUESTION, type Answer } from "../../screens/ask/model";
import { useLive } from "../../stream/useLive";

/** Ask about the work, answered at once from live state (BUILD_PLAN P10-05). */
export default function Ask() {
  const { live, error: liveError } = useLive();
  const [question, setQuestion] = useState("");
  const [answers, setAnswers] = useState<{ q: string; a: Answer }[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const asking = useRef(false);

  const ask = useCallback(async () => {
    const path = askPath(question);
    if (!live || !path || asking.current) return;
    asking.current = true;
    setBusy(true);
    try {
      const card = await live.api.call("GET", path);
      setAnswers((prior) => [{ q: question.trim(), a: answerOf(card) }, ...prior].slice(0, 20));
      setQuestion("");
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
        placeholderTextColor="#959B90"
        style={s.input}
        maxLength={MAX_QUESTION}
        onSubmitEditing={() => void ask()}
        returnKeyType="send"
      />
      <Button title="Ask" icon="send" busy={busy} disabled={!askPath(question) || !live} onPress={() => void ask()} />
      {error && <Note tone="error">{error}</Note>}
      {answers.map(({ q, a }, i) => (
        <View key={`${i}-${q}`} style={[s.card, { gap: 8 }]}>
          <Text style={s.cardTitle}>{q}</Text>
          <Markdown text={a.text} />
          <Text style={s.tiny}>{a.source}</Text>
          {a.limit && <Text style={s.tiny}>{a.limit}</Text>}
        </View>
      ))}
    </Screen>
  );
}
