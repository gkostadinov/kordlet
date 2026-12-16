import React, { useCallback, useEffect, useRef, useState } from "react";
import { Text, TextInput, View } from "react-native";
import { useLocalSearchParams } from "expo-router";
import { Button, colors, Note, s, Screen } from "../../components/ui";
import { useLive } from "../../stream/useLive";
import { useSession } from "../../lib/session";
import { deviceDrafts } from "../../lib/deviceDrafts";
import { draftKey, loadDraft, saveDraft } from "../../lib/drafts";
import { currentStep } from "../../../../web/core/model.js";
import { addSteerFiles, deliveryWords, filesWords, lineOf, sendSteer, steerBody, TranscriptModel, type Line, type SteerMode } from "../../screens/live/model";
import * as Crypto from "expo-crypto";
import { cardScope, formatBytes, uploadAttachment } from "../../lib/attachments.ts";
import type { PickedFile } from "../../lib/attachments.ts";
import { pickForCard, uploadKeys } from "../../lib/cardAttachments.ts";
import { MessageAttachmentList } from "../../components/Attachments";

/** A message sent to the agent: what, how, its idempotency key (kept for a retry) and its delivery. */
interface Sent {
  key: string;
  text: string;
  mode: SteerMode;
  state: string;
  /** The ids of the files it carries, kept for a retry. */
  attachments?: string[];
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
  // Files picked for the next steer: they are uploaded (unpinned) and sent in one action.
  const [files, setFiles] = useState<PickedFile[]>([]);
  const [fileNote, setFileNote] = useState<string | null>(null);
  const [uploading, setUploading] = useState(false);
  const keys = useRef(uploadKeys(() => Crypto.randomUUID()));
  const uploaded = useRef(new Map<string, string>());
  /** The transcript of the step shown, with the step it belongs to: a response for another step is dropped. */
  const view = useRef<{ step: string | null; model: TranscriptModel }>({ step: null, model: new TranscriptModel({ maxEntries: 400 }) });
  const reading = useRef(false);
  const again = useRef(false);
  const sending = useRef(false);
  const mounted = useRef(true);
  const { connection, api } = useSession();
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
        const answer = await live.api.steer(id, steerBody(m.text, m.mode, m.attachments), m.key);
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
      if (files.length && (!api || !id)) {
        setError("Not connected to a controller.");
        return;
      }
      sending.current = true;
      setUploading(files.length > 0);
      setError(null);
      try {
        // Upload each file (unpinned), then post the steer with their ids; a failed upload sends nothing.
        const result = await sendSteer({
          text,
          mode,
          files,
          uploaded: uploaded.current,
          upload: async (file) => {
            const receipt = await uploadAttachment(api!, cardScope(id!), file, undefined, { key: keys.current.keyFor(file), pinned: false });
            keys.current.confirmed(file);
            return receipt;
          },
          send: async (body) => body,
        });
        if (!result.ok) {
          if (mounted.current) setError(result.error);
          return;
        }
        const m: Sent = { key: newKey(), text: result.body.text, mode, state: "sending", attachments: result.body.attachments };
        if (!mounted.current) return;
        setSent((prior) => [m, ...prior]);
        setText("");
        setFiles([]);
        setFileNote(null);
        uploaded.current = new Map();
        await deliver(m);
      } finally {
        sending.current = false;
        if (mounted.current) setUploading(false);
      }
    },
    [text, files, api, id, deliver],
  );

  async function attach() {
    if (sending.current) return;
    setError(null);
    setFileNote(null);
    const picked = await pickForCard();
    if (picked.error) {
      setError(picked.error);
      return;
    }
    const added = addSteerFiles(files, picked.files);
    const notes = [...picked.rejected, ...added.rejected];
    setFiles(added.files);
    if (notes.length) setFileNote(notes.join("\n"));
  }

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
      {files.map((f) => (
        <View key={`${f.uri}|${f.name}|${f.size}`} style={{ flexDirection: "row", gap: 8, alignItems: "center" }}>
          <Text accessibilityLabel={`Attached ${f.name}`} numberOfLines={1} style={[s.tiny, { flex: 1 }]}>
            {f.type === "application/pdf" ? "PDF" : "Image"} · {f.name} · {formatBytes(f.size)}
          </Text>
          <Button title="Remove" variant="quiet" disabled={uploading} onPress={() => setFiles((prior) => prior.filter((x) => x !== f))} />
        </View>
      ))}
      {!!fileNote && <Note>{fileNote}</Note>}
      <View style={{ flexDirection: "row", gap: 8 }}>
        <Button title={files.length ? `Attach (${files.length}/4)` : "Attach"} icon="plus" variant="secondary" disabled={!running || uploading || files.length >= 4} onPress={() => void attach()} />
        <Button title="Send" icon="send" busy={uploading} disabled={!running || !text.trim() || uploading} onPress={() => void steer("queue")} />
        <Button title="Interrupt" variant="danger" disabled={!running || !text.trim() || uploading} onPress={() => void steer("interrupt")} />
      </View>
      {sent.map((m) => (
        <View key={m.key} style={{ flexDirection: "row", gap: 8, alignItems: "center" }}>
          <Text style={[s.tiny, { flex: 1 }]}>
            {m.text.slice(0, 80)}{m.attachments?.length ? ` · ${filesWords(m.attachments.length)}` : ""} · {m.state === "failed" ? "Failed to send" : deliveryWords(m.state, m.mode)}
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
              {!!l.note && <Text style={[s.tiny, { color: colors.red }]}>{l.note}</Text>}
              {!!l.attachments && !!api && !!id && <MessageAttachmentList api={api} scope={cardScope(id)} items={l.attachments} />}
            </View>
          ))
      )}
    </Screen>
  );
}
