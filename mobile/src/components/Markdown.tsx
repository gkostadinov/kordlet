import React, { useMemo, useState } from "react";
import { Pressable, ScrollView, Text, View } from "react-native";
import * as Clipboard from "expo-clipboard";
import * as Linking from "expo-linking";
import { linkDestination, parseMarkdown, safeHref, summaryText, type Block, type Inline } from "../lib/markdown";
import { colors, s } from "./ui";

function InlineText({ parts }: { parts: Inline[] }) {
  return <>{parts.map((part, index) => {
    if (part.type === "text") return part.text;
    if (part.type === "code") return <Text key={index} style={[s.monospaced, { fontSize: 13, backgroundColor: colors.soft }]}>{part.text}</Text>;
    if (part.type === "link") return <SafeLink key={index} href={part.href}><InlineText parts={part.children} /></SafeLink>;
    return <Text key={index} style={part.type === "strong" ? { fontWeight: "600" } : { fontStyle: "italic" }}><InlineText parts={part.children} /></Text>;
  })}</>;
}
function SafeLink({ href, children }: { href: string; children: React.ReactNode }) {
  const [failed, setFailed] = useState(false);
  const safe = safeHref(href);
  if (!safe) return <Text>{children}</Text>;
  // The destination is always shown: a label can say anything.
  return <Text accessibilityRole="link" accessibilityHint={safe} style={{ color: colors.accent, textDecorationLine: "underline" }} onPress={() => { void Linking.openURL(safe).catch(() => setFailed(true)); }}>{children}<Text style={{ color: colors.muted, textDecorationLine: "none" }}>{` (${linkDestination(safe)})`}</Text>{failed ? " (link unavailable)" : ""}</Text>;
}
function CodeBlock({ text, language }: { text: string; language: string }) {
  const [copy, setCopy] = useState("Copy");
  return <View style={{ borderWidth: 1, borderColor: colors.line, borderRadius: 6, backgroundColor: colors.soft, overflow: "hidden" }}>
    <View style={[s.spread, { paddingHorizontal: 12, borderBottomWidth: 1, borderBottomColor: colors.line }]}><Text style={s.tiny}>{language || "Code"}</Text><Pressable accessibilityRole="button" accessibilityLabel="Copy code" onPress={() => { void Clipboard.setStringAsync(text).then((ok) => setCopy(ok ? "Copied" : "Select code to copy")).catch(() => setCopy("Select code to copy")); }} style={{ minHeight: 44, minWidth: 44, justifyContent: "center", alignItems: "flex-end" }}><Text style={[s.body, { fontSize: 13 }]}>{copy}</Text></Pressable></View>
    <ScrollView horizontal contentContainerStyle={{ padding: 12 }}><Text selectable style={[s.monospaced, { fontSize: 13, lineHeight: 21 }]}>{text}</Text></ScrollView>
  </View>;
}
function Blocks({ blocks }: { blocks: Block[] }) {
  return <View style={{ gap: 12, minWidth: 0 }}>{blocks.map((block, index) => {
    if (block.type === "paragraph" || block.type === "heading") return <Text key={index} selectable style={[s.body, { lineHeight: 25 }, block.type === "heading" && { fontWeight: "600", fontSize: block.level === 1 ? 20 : block.level === 2 ? 18 : 16, lineHeight: 27, marginTop: index ? 6 : 0 }]}><InlineText parts={block.children} /></Text>;
    if (block.type === "code") return <CodeBlock key={index} text={block.text} language={block.language} />;
    if (block.type === "rule") return <View key={index} style={[s.divider, { marginVertical: 4 }]} />;
    if (block.type === "quote") return <View key={index} style={{ paddingLeft: 14, borderLeftWidth: 3, borderLeftColor: colors.line }}><Blocks blocks={block.blocks} /></View>;
    if (block.type === "list") return <View key={index} style={{ gap: 8 }}>{block.items.map((item, itemIndex) => <View key={itemIndex} style={{ flexDirection: "row", gap: 8, alignItems: "flex-start" }}><Text style={[s.body, { width: 25, lineHeight: 25, textAlign: "right" }]}>{block.ordered ? `${block.start + itemIndex}.` : "•"}</Text><View style={{ flex: 1, minWidth: 0 }}><Blocks blocks={item} /></View></View>)}</View>;
    return <ScrollView key={index} horizontal accessibilityLabel="Response table" style={{ borderWidth: 1, borderColor: colors.line, borderRadius: 5 }}><View>{[block.headers, ...block.rows].map((row, rowIndex) => <View key={rowIndex} style={{ flexDirection: "row", backgroundColor: rowIndex ? colors.surface : colors.soft }}>{row.map((cell, cellIndex) => <View key={cellIndex} style={{ width: 170, padding: 10, borderBottomWidth: rowIndex < block.rows.length ? 1 : 0, borderBottomColor: colors.line }}><Text selectable style={[s.body, { fontSize: 14, lineHeight: 22, fontWeight: rowIndex ? "400" : "600" }]}><InlineText parts={cell} /></Text></View>)}</View>)}</View></ScrollView>;
  })}</View>;
}
export function RawResponse({ text, label = "Structured response details" }: { text: string; label?: string }) {
  const [open, setOpen] = useState(false);
  return <View style={{ gap: 10, paddingTop: 4 }}><Pressable accessibilityRole="button" accessibilityState={{ expanded: open }} onPress={() => setOpen(!open)} style={{ minHeight: 44, justifyContent: "center" }}><Text style={[s.bodyMuted, { fontSize: 13 }]}>{open ? "−" : "+"} {label}</Text></Pressable>{open && <ScrollView horizontal style={{ backgroundColor: colors.soft, borderWidth: 1, borderColor: colors.line, borderRadius: 5 }} contentContainerStyle={{ padding: 12 }}><Text selectable style={[s.monospaced, { fontSize: 12, lineHeight: 20 }]}>{text}</Text></ScrollView>}</View>;
}
export function Markdown({ text }: { text: string }) {
  const content = useMemo(() => summaryText(text), [text]);
  const blocks = useMemo(() => parseMarkdown(content.text), [content.text]);
  return <View style={{ gap: 8, minWidth: 0 }}><Blocks blocks={blocks} />{content.raw && <RawResponse text={content.raw} />}</View>;
}
