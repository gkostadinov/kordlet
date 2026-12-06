import React, { useCallback, useEffect, useRef, useState } from "react";
import { ActivityIndicator, Image, Pressable, Text, View } from "react-native";
import { attachmentLabel, attachmentNote, canPreviewAttachment, formatBytes, isPDF, loadAttachmentPreview } from "../lib/attachments.ts";
import type { AttachmentApi, PendingAttachment } from "../lib/attachments.ts";
import type { MessageAttachment } from "../lib/types";
import { errorMessage } from "../lib/security";
import { colors, Icon, s } from "./ui";

const tile = { borderWidth: 1, borderColor: colors.line, borderRadius: 10, backgroundColor: colors.soft } as const;

function Chip({ name, size, detail, tone }: { name: string; size: number; detail?: string | null; tone?: "error" }) {
  return <View accessibilityLabel={`PDF ${attachmentLabel({ name, size })}`} style={[tile, { flexDirection: "row", alignItems: "center", gap: 8, padding: 10, flexShrink: 1 }, tone === "error" && { borderColor: colors.red }]}>
    <Text style={[s.label, { color: colors.accent }]}>PDF</Text>
    <View style={{ flexShrink: 1, gap: 2 }}>
      <Text numberOfLines={1} style={s.body}>{name}</Text>
      <Text style={s.tiny}>{formatBytes(size)}{detail ? ` · ${detail}` : ""}</Text>
    </View>
  </View>;
}

/** The attachments waiting in the reply composer: thumbnails and PDF chips with upload state and a remove button. */
export function PendingAttachmentList({ items, onRemove, onRetry }: { items: PendingAttachment[]; onRemove: (key: string) => void; onRetry: (key: string) => void }) {
  if (!items.length) return null;
  return <View style={{ gap: 6 }}>
    {items.map(item => {
      const pdf = isPDF(item), note = attachmentNote(item, item.receipt);
      return <View key={item.key} style={{ gap: 3 }}>
        <View style={[s.row, { alignItems: "center" }]}>
          <View style={{ flex: 1 }}>
            {pdf ? <Chip name={item.name} size={item.size} tone={item.status === "error" ? "error" : undefined} detail={item.status === "uploading" ? "Uploading…" : item.status === "ready" ? "Ready" : "Failed"} /> :
              <View style={[tile, { flexDirection: "row", alignItems: "center", gap: 10, padding: 6 }, item.status === "error" && { borderColor: colors.red }]}>
                {item.uri ? <Image accessibilityLabel={`Image ${item.name}`} source={{ uri: item.uri }} style={{ width: 52, height: 52, borderRadius: 6, backgroundColor: colors.line }} resizeMode="cover" /> : <View style={{ width: 52, height: 52 }} />}
                <View style={{ flex: 1, gap: 2 }}>
                  <Text numberOfLines={1} style={s.body}>{item.name}</Text>
                  <Text style={s.tiny}>{formatBytes(item.size)} · {item.status === "uploading" ? "Uploading…" : item.status === "ready" ? "Ready" : "Failed"}</Text>
                </View>
              </View>}
          </View>
          {item.status === "uploading" && <ActivityIndicator size="small" color={colors.accent} />}
          {item.status === "error" && <Pressable accessibilityRole="button" accessibilityLabel={`Retry uploading ${item.name}`} onPress={() => onRetry(item.key)} hitSlop={8} style={{ minHeight: 44, minWidth: 44, alignItems: "center", justifyContent: "center" }}><Text style={[s.tiny, { color: colors.accent }]}>Retry</Text></Pressable>}
          <Pressable accessibilityRole="button" accessibilityLabel={`Remove ${item.name}`} onPress={() => onRemove(item.key)} hitSlop={8} style={{ minHeight: 44, minWidth: 44, alignItems: "center", justifyContent: "center" }}><Icon name="close" size={18} color={colors.ink} /></Pressable>
        </View>
        {item.status === "error" && !!item.error && <Text style={[s.tiny, { color: colors.red }]}>{item.error}</Text>}
        {!!note && item.status !== "error" && <Text style={s.tiny}>{note}</Text>}
      </View>;
    })}
  </View>;
}

/** An image attachment of a sent message: fetched with the bearer credential, shown only if its bytes match the recorded type. */
function AttachmentImage({ api, draftId, attachment }: { api: AttachmentApi; draftId: string; attachment: MessageAttachment }) {
  const [state, setState] = useState<{ uri?: string; error?: string }>({}), [attempt, setAttempt] = useState(0);
  // The draft is polled, so the object changes every few seconds; the bytes only change with the recorded checksum.
  const latest = useRef(attachment); latest.current = attachment;
  useEffect(() => {
    const abort = new AbortController();
    setState({});
    loadAttachmentPreview(api, draftId, latest.current, abort.signal).then(uri => { if (!abort.signal.aborted) setState({ uri }); }, failure => { if (!abort.signal.aborted) setState({ error: errorMessage(failure) }); });
    return () => abort.abort();
  }, [api, draftId, attachment.id, attachment.sha256, attempt]);
  const retry = useCallback(() => setAttempt(value => value + 1), []);
  if (state.uri) return <Image accessibilityLabel={`Image ${attachment.name}`} source={{ uri: state.uri }} style={{ width: 160, height: 160, borderRadius: 10, backgroundColor: colors.soft }} resizeMode="cover" />;
  return <Pressable accessibilityRole="button" accessibilityLabel={state.error ? `Retry loading ${attachment.name}` : `Loading ${attachment.name}`} disabled={!state.error} onPress={retry} style={[tile, { width: 160, minHeight: 96, padding: 10, gap: 4, justifyContent: "center" }]}>
    {state.error ? <><Text numberOfLines={1} style={s.body}>{attachment.name}</Text><Text style={[s.tiny, { color: colors.red }]}>{state.error}</Text><Text style={[s.tiny, { color: colors.accent }]}>Tap to retry</Text></> : <><ActivityIndicator size="small" color={colors.accent} /><Text numberOfLines={1} style={s.tiny}>{attachment.name}</Text></>}
  </Pressable>;
}

/** Attachments of a sent message: image thumbnails and PDF chips. */
export function MessageAttachmentList({ api, draftId, items }: { api: AttachmentApi; draftId: string; items?: MessageAttachment[] }) {
  if (!items?.length) return null;
  return <View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}>
    {items.map(item => item.kind === "image" && canPreviewAttachment(item) ? <AttachmentImage key={item.id} api={api} draftId={draftId} attachment={item} /> :
      item.kind === "image" ? <View key={item.id} style={[tile, { padding: 10, flexShrink: 1 }]}><Text numberOfLines={1} style={s.body}>{item.name}</Text><Text style={s.tiny}>{formatBytes(item.size)} · Too large or unsupported to preview here</Text></View> :
      <Chip key={item.id} name={item.name} size={item.size} />)}
  </View>;
}
