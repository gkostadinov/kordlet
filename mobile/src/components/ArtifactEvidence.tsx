import React, { useCallback, useEffect, useState } from "react";
import { AppState, Image, Modal, ScrollView, Text, View, useWindowDimensions } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { useFocusEffect } from "expo-router";
import * as Crypto from "expo-crypto";
import { useSession } from "../lib/session";
import { imageDataURI, MAX_ARTIFACT_PREVIEW_BYTES } from "../lib/images";
import { missingScreenshotsText, sessionScreenshotEvidence, screenshotReceiptText } from "../lib/evidence";
import type { Artifact, RunDetail } from "../lib/types";
import { Button, colors, Loading, Note, s, SectionTitle } from "./ui";

function ImagePreview({ artifact, runId }: { artifact: Artifact; runId: string }) {
  const { api } = useSession();
  const viewport = useWindowDimensions();
  const [uri, setURI] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [retry, setRetry] = useState(0);
  const [expanded, setExpanded] = useState(false);
  const [size, setSize] = useState({ width: 0, height: 0 });
  useEffect(() => {
    const abort = new AbortController();
    let current = true;
    void (async () => {
      try {
        if (!api) throw new Error("Connect to the controller to view evidence.");
        const bytes = await api.artifactImage(runId, { id: artifact.id, name: artifact.name, kind: artifact.kind, mime: artifact.mime, size: artifact.size, sha256: artifact.sha256, run_id: artifact.run_id, job_id: artifact.job_id }, abort.signal);
        const digest = await Crypto.digest(Crypto.CryptoDigestAlgorithm.SHA256, Uint8Array.from(bytes).buffer);
        const observed = Array.from(new Uint8Array(digest), value => value.toString(16).padStart(2, "0")).join("");
        if (observed !== artifact.sha256) throw new Error("The image checksum does not match the recorded evidence.");
        if (current) setURI(imageDataURI(bytes, artifact.mime, MAX_ARTIFACT_PREVIEW_BYTES));
      } catch (cause) {
        if (current) setError(cause instanceof Error ? cause.message.slice(0, 200) : "The image could not be verified on this device.");
      }
    })();
    return () => { current = false; abort.abort(); };
  }, [api, artifact.id, artifact.name, artifact.kind, artifact.mime, artifact.run_id, artifact.job_id, artifact.sha256, artifact.size, retry, runId]);
  if (error) return <View style={{ gap: 10 }}><Note tone="error">{error}</Note><Button title="Retry image" variant="secondary" onPress={() => { setURI(null); setError(null); setRetry(value => value + 1); }} /></View>;
  if (!uri) return <Loading />;
  const width = size.width || viewport.width;
  const height = size.height || viewport.height;
  return (
    <View style={{ gap: 10 }}>
      <Image source={{ uri, cache: "reload" }} accessibilityLabel={`Recorded evidence: ${artifact.name}`} resizeMode="contain" style={{ width: "100%", height: 220, backgroundColor: colors.soft }} onLoad={event => { const source = event.nativeEvent.source; if (source) setSize({ width: source.width, height: source.height }); }} onError={() => { setURI(null); setError("This image format could not be displayed on this device."); }} />
      <Text style={s.tiny}>Image checksum verified. Loaded only for this view.</Text>
      <Button title="Open full size" variant="secondary" onPress={() => setExpanded(true)} />
      <Modal visible={expanded} animationType="slide" onRequestClose={() => setExpanded(false)}>
        <SafeAreaView style={{ flex: 1, backgroundColor: colors.surface }}>
          <View style={{ padding: 16, gap: 10 }}><Text style={s.cardTitle}>{artifact.name}</Text><Text style={s.tiny}>Swipe to inspect the full-size capture.</Text><Button title="Close image" variant="secondary" onPress={() => setExpanded(false)} /></View>
          <ScrollView horizontal style={{ flex: 1 }}><ScrollView><Image source={{ uri, cache: "reload" }} accessibilityLabel={`Full-size evidence: ${artifact.name}`} style={{ width, height }} resizeMode="contain" /></ScrollView></ScrollView>
        </SafeAreaView>
      </Modal>
    </View>
  );
}

export function ArtifactEvidence({ run }: { run: RunDetail }) {
  const [receiptOpen, setReceiptOpen] = useState<string | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  useFocusEffect(useCallback(() => () => setSelected(null), []));
  useEffect(() => {
    const listener = AppState.addEventListener("change", state => { if (state !== "active") setSelected(null); });
    return () => listener.remove();
  }, []);
  const collections = sessionScreenshotEvidence(run);
  const sessionIds = new Set(collections.flatMap(collection => collection.images.map(image => image.artifact.id)));
  const artifacts = (run.artifacts ?? []).filter(artifact => !sessionIds.has(artifact.id));
  return (
    <View style={{ gap: 14 }}>
      <SectionTitle>Session screenshots · advisory</SectionTitle>
      <Text style={s.bodyMuted}>Returned by the agent’s own tools during its session. These are not independent captures and do not prove checks passed.</Text>
      {!collections.length && <Text style={s.bodyMuted}>No session screenshots recorded. Screenshots are optional.</Text>}
      {collections.map(collection => <View key={`${collection.job.id}-${collection.job.attempt}`} style={{ gap: 12 }}>
        <Text style={s.cardTitle}>{collection.job.stage} · attempt {collection.job.attempt}</Text>
        <Text style={s.body}>{collection.seen} seen · {collection.kept} kept · {collection.skipped} skipped</Text>
        {collection.missing > 0 ? <Text style={s.bodyMuted}>{missingScreenshotsText(collection.missing)}</Text>
          : !collection.images.length && <Text style={s.bodyMuted}>No session screenshots kept. Screenshots are optional.</Text>}
        {collection.images.map(({ artifact, receipt, stale }) => <View key={`${receipt.id}-${artifact.id}`} style={[s.card, { gap: 10 }]}>
          <Text style={s.cardTitle}>{artifact.name}</Text>
          <Text style={s.bodyMuted}>{screenshotReceiptText(receipt)}</Text>
          <Text style={[s.tiny, { color: stale ? colors.red : colors.ink }]}>{stale ? "Stale · source head has changed" : "Recorded for this source head"}</Text>
          <Text selectable style={s.monospaced}>Source: {String(receipt.scope?.commit ?? "Unavailable")}</Text>
          <Text selectable style={[s.monospaced, { fontSize: 10 }]}>Receipt: {receipt.id.match(/.{1,16}/g)?.join(" ")}</Text>
          <Text style={s.tiny}>{receipt.kind} · {receipt.status} · live_capture</Text>
          <Text style={s.tiny}>{receipt.not_established}</Text>
          <Button title={receiptOpen === receipt.id ? "Hide receipt" : "Receipt details"} variant="quiet" onPress={() => setReceiptOpen(value => value === receipt.id ? null : receipt.id)} />
          {receiptOpen === receipt.id && <Text selectable style={[s.monospaced, { fontSize: 10 }]}>{JSON.stringify(receipt, null, 2)}</Text>}
          <Button title={selected === artifact.id ? "Hide image" : "View image"} variant="secondary" onPress={() => setSelected(value => value === artifact.id ? null : artifact.id)} />
          {selected === artifact.id && <ImagePreview artifact={artifact} runId={run.id} />}
        </View>)}
      </View>)}
      <SectionTitle>{`Other captured evidence · ${artifacts.length}`}</SectionTitle>
      {!artifacts.length && <Text style={s.bodyMuted}>No captures or receipts have been recorded for this run.</Text>}
      {artifacts.map(artifact => {
        const job = run.jobs.find(item => item.id === artifact.job_id);
        const head = job?.result?.data?.git?.head;
        const image = artifact.kind === "image" && ["image/png", "image/jpeg", "image/webp"].includes(artifact.mime);
        return (
          <View key={artifact.id} style={[s.card, { gap: 10 }]}>
            <Text style={s.cardTitle}>{artifact.name}</Text>
            <Text style={s.tiny}>{artifact.machine ?? artifact.worker_id ?? "Machine unavailable"} · {Number.isFinite(artifact.size) ? `${Math.ceil(artifact.size / 1024)} KB` : "Size unavailable"}</Text>
            <Text selectable style={s.monospaced}>Source: {head ?? "Commit unavailable"}</Text>
            <Text selectable style={[s.monospaced, { fontSize: 10 }]}>SHA256: {artifact.sha256?.match(/.{1,16}/g)?.join(" ") ?? "Unavailable"}</Text>
            {image ? <Button title={selected === artifact.id ? "Hide image" : "View image"} variant="secondary" onPress={() => setSelected(value => value === artifact.id ? null : artifact.id)} /> : <Text style={s.tiny}>Recorded {artifact.mime === "application/json" ? "JSON receipt" : artifact.kind}. Image preview is not available for this file.</Text>}
            {image && selected === artifact.id && <ImagePreview artifact={artifact} runId={run.id} />}
          </View>
        );
      })}
    </View>
  );
}
