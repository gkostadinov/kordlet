import React from "react";
import { Text, View } from "react-native";
import { router } from "expo-router";
import type { PublicationReceipt } from "../lib/types";
import { completionText } from "../lib/followups";
import { Button, s } from "./ui";

/** A server projection of verified merge proof; queued follow-ups never appear here. */
export function PublicationEvidence({ receipt }: { receipt?: PublicationReceipt }) {
  if (receipt?.status !== "merged") return null;
  return <View style={[s.card, { gap: 9 }]}>
    <Text style={s.cardTitle}>{completionText(undefined, receipt)}</Text>
    {receipt.source_head && <Text selectable style={s.monospaced}>Original verified snapshot: {receipt.source_head}</Text>}
    {receipt.integrated_head && <Text selectable style={s.monospaced}>Merged snapshot: {receipt.integrated_head}</Text>}
    {receipt.run_id && <Button title="Open merge evidence" variant="secondary" onPress={() => router.push({ pathname: "/run/[id]", params: { id: receipt.run_id!, view: "details" } })} />}
  </View>;
}
