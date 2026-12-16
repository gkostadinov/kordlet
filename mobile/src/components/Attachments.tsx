import React, { useCallback, useEffect, useMemo, useState } from "react";
import { ActivityIndicator, Image, Pressable, Text, View } from "react-native";
import { attachmentLabel, attachmentNote, canPreviewAttachment, formatBytes, isPDF, loadAttachmentPreview } from "../lib/attachments.ts";
import type { AttachmentApi, AttachmentScope, PendingAttachment } from "../lib/attachments.ts";
import { cardAttachmentSummary, pinLabel, removeAttachmentPrompt, sourceLabel, stepAttachmentReceipt } from "../lib/cardAttachments.ts";
import type { CardAttachment, Job, MessageAttachment } from "../lib/types";
import { errorMessage } from "../lib/security";
import { Button, colors, Icon, Note, s } from "./ui";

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
function AttachmentImage({ api, scope, attachment }: { api: AttachmentApi; scope: AttachmentScope; attachment: MessageAttachment }) {
  // The scope as plain values, so a new object for the same draft or card does not load the bytes again.
  const scopeKind = typeof scope === "string" ? "brainstorm" : scope.kind, scopeId = typeof scope === "string" ? scope : scope.id;
  const [attempt, setAttempt] = useState(0);
  const { id, sha256, name, type, kind, size } = attachment;
  // Polling replaces the attachment object without changing its bytes. A new request identity hides an earlier
  // image immediately, including when the owner switches controller, without resetting state inside the effect.
  const request = useMemo(() => ({ api, scope: { kind: scopeKind, id: scopeId }, attachment: { id, sha256, name, type, kind, size }, attempt }),
    [api, scopeKind, scopeId, id, sha256, name, type, kind, size, attempt]);
  const [loaded, setLoaded] = useState<{ request?: typeof request; uri?: string; error?: string }>({});
  const state = loaded.request === request ? loaded : {};
  useEffect(() => {
    const abort = new AbortController();
    loadAttachmentPreview(request.api, request.scope, request.attachment, abort.signal).then(uri => { if (!abort.signal.aborted) setLoaded({ request, uri }); }, failure => { if (!abort.signal.aborted) setLoaded({ request, error: errorMessage(failure) }); });
    return () => abort.abort();
  }, [request]);
  const retry = useCallback(() => setAttempt(value => value + 1), []);
  if (state.uri) return <Image accessibilityLabel={`Image ${attachment.name}`} source={{ uri: state.uri }} style={{ width: 160, height: 160, borderRadius: 10, backgroundColor: colors.soft }} resizeMode="cover" />;
  return <Pressable accessibilityRole="button" accessibilityLabel={state.error ? `Retry loading ${attachment.name}` : `Loading ${attachment.name}`} disabled={!state.error} onPress={retry} style={[tile, { width: 160, minHeight: 96, padding: 10, gap: 4, justifyContent: "center" }]}>
    {state.error ? <><Text numberOfLines={1} style={s.body}>{attachment.name}</Text><Text style={[s.tiny, { color: colors.red }]}>{state.error}</Text><Text style={[s.tiny, { color: colors.accent }]}>Tap to retry</Text></> : <><ActivityIndicator size="small" color={colors.accent} /><Text numberOfLines={1} style={s.tiny}>{attachment.name}</Text></>}
  </Pressable>;
}

/** Attachments of a sent message: image thumbnails and PDF chips. */
export function MessageAttachmentList({ api, draftId, scope, items }: { api: AttachmentApi; draftId?: string; scope?: AttachmentScope; items?: MessageAttachment[] }) {
  const where = scope ?? draftId;
  if (!items?.length || where === undefined) return null;
  return <View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}><AttachmentTiles api={api} scope={where} items={items} /></View>;
}
function AttachmentTiles({ api, scope, items }: { api: AttachmentApi; scope: AttachmentScope; items: MessageAttachment[] }) {
  return <>{items.map(item => item.kind === "image" && canPreviewAttachment(item) ? <AttachmentImage key={item.id} api={api} scope={scope} attachment={item} /> :
    item.kind === "image" ? <View key={item.id} style={[tile, { padding: 10, flexShrink: 1 }]}><Text numberOfLines={1} style={s.body}>{item.name}</Text><Text style={s.tiny}>{formatBytes(item.size)} · Too large or unsupported to preview here</Text></View> :
    <Chip key={item.id} name={item.name} size={item.size} />)}</>;
}

/** The files on a card: thumbnails and PDF chips, each with its source, pinned state, a pin control and an inline Remove. */
export function CardAttachmentList({ api, cardId, items, disabled, busyId, confirming, onPin, onAskRemove, onRemove, onCancelRemove }: {
  api: AttachmentApi; cardId: string; items: CardAttachment[]; disabled: boolean; busyId: string | null; confirming: string | null;
  onPin: (item: CardAttachment) => void; onAskRemove: (item: CardAttachment) => void; onRemove: (item: CardAttachment) => void; onCancelRemove: () => void;
}) {
  const scope: AttachmentScope = { kind: "card", id: cardId };
  if (!items.length) return <Text style={s.bodyMuted}>{cardAttachmentSummary(items)}</Text>;
  return <View style={{ gap: 10 }}>
    <Text style={s.tiny}>{cardAttachmentSummary(items)}</Text>
    {items.map(item => {
      const busy = busyId === item.id, note = attachmentNote(item);
      return <View key={item.id} style={[s.card, { gap: 8 }]}>
        <View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}><AttachmentTiles api={api} scope={scope} items={[item]} /></View>
        <Text style={s.tiny}>{attachmentLabel(item)}</Text>
        <Text style={s.tiny}>{sourceLabel(item)} · {pinLabel(item)}</Text>
        {!!note && <Text style={s.tiny}>{note}</Text>}
        {confirming === item.id ? <View style={{ gap: 8 }}>
          <Note>{removeAttachmentPrompt(item)}</Note>
          <Button title="Remove" busy={busy} disabled={disabled} onPress={() => onRemove(item)} />
          <Button title="Keep" variant="quiet" disabled={busy} onPress={onCancelRemove} />
        </View> : <View style={s.row}>
          <Button title={item.pinned ? "Unpin" : "Pin"} variant="secondary" busy={busy} disabled={disabled || busy} onPress={() => onPin(item)} style={{ flex: 1 }} />
          <Button title="Remove" variant="quiet" disabled={disabled || busy} onPress={() => onAskRemove(item)} style={{ flex: 1 }} />
        </View>}
      </View>;
    })}
  </View>;
}

/** Which files a run step received and how many it left out. Nothing when it received none. */
export function StepAttachments({ job }: { job: Pick<Job, "attachments" | "attachments_omitted"> }) {
  const receipt = stepAttachmentReceipt(job);
  if (!receipt) return null;
  return <View accessibilityLabel={receipt.summary} style={{ gap: 2 }}>
    <Text style={s.tiny}>{receipt.summary}</Text>
    {receipt.detail.map((line, index) => <Text key={index} numberOfLines={1} style={s.tiny}>{line}</Text>)}
  </View>;
}
