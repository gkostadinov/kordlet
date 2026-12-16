import React from "react";
import {
  ActivityIndicator,
  Appearance,
  Platform,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  View,
  type ViewStyle,
} from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import Svg, { Circle, Path, Rect } from "react-native-svg";
import { router } from "expo-router";
import { humanStatus, relativeTime } from "../lib/format";
import type { Run } from "../lib/types";
import { runDestination } from "../lib/conversation";
import { palette, schemeOf } from "../theme";

const decorativeSvg =
  Platform.OS === "web"
    ? { "aria-hidden": true, focusable: false }
    : {
        accessibilityElementsHidden: true,
        importantForAccessibility: "no-hide-descendants" as const,
      };

// The colours of the device's scheme at launch, from the token source web and mobile share (`../theme`).
export const colors = palette(schemeOf(Appearance.getColorScheme()));
export type IconName =
  | "spark"
  | "runs"
  | "machines"
  | "usage"
  | "arrow"
  | "back"
  | "check"
  | "pause"
  | "play"
  | "settings"
  | "refresh"
  | "send"
  | "close"
  | "plus"
  | "shield"
  | "chevron"
  | "stop";
const paths: Record<IconName, string> = {
  spark:
    "M12 3v5M12 16v5M3 12h5M16 12h5M5.6 5.6l3.5 3.5M14.9 14.9l3.5 3.5M5.6 18.4l3.5-3.5M14.9 9.1l3.5-3.5",
  runs: "M8 5h12M8 12h12M8 19h12M3 5h.1M3 12h.1M3 19h.1",
  machines: "M12 7v5M5 16v-4h14v4M4 16h3v4H4zM10.5 3h3v4h-3zM17 16h3v4h-3z",
  usage: "M4 20V4M4 20h17M8 15v-3M13 15V8M18 15V5",
  arrow: "M5 12h14M14 7l5 5-5 5",
  back: "M19 12H5M10 7l-5 5 5 5",
  check: "M5 12l4 4L19 6",
  pause: "M8 5v14M16 5v14",
  play: "M8 5l11 7-11 7z",
  settings:
    "M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8M12 2v3M12 19v3M2 12h3M19 12h3M5 5l2 2M17 17l2 2M5 19l2-2M17 7l2-2",
  refresh: "M20 8a8 8 0 1 0 0 8M20 3v5h-5",
  send: "M4 4l17 8-17 8 4-8zM8 12h13",
  close: "M6 6l12 12M18 6L6 18",
  plus: "M12 5v14M5 12h14",
  shield: "M12 3l8 3v6c0 5-8 9-8 9S4 17 4 12V6zM8 12l3 3 5-6",
  chevron: "M9 5l7 7-7 7",
  stop: "M6 6h12v12H6z",
};
export function Icon({
  name,
  color = colors.ink,
  size = 22,
}: {
  name: IconName;
  color?: string;
  size?: number;
}) {
  return (
    <Svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      {...decorativeSvg}
    >
      <Path
        d={paths[name]}
        stroke={color}
        strokeWidth={1.7}
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </Svg>
  );
}
export function Mark({
  size = 32,
  color = colors.accent,
}: {
  size?: number;
  color?: string;
}) {
  return (
    <Svg width={size} height={size} viewBox="0 0 32 32" {...decorativeSvg}>
      <Path
        d="M16 5 27 16 16 27 5 16Z"
        fill="none"
        stroke={color}
        strokeWidth={1}
        opacity={0.35}
      />
      {[
        [16, 5],
        [27, 16],
        [16, 27],
        [5, 16],
      ].map(([x, y]) => (
        <Rect
          key={`${x}-${y}`}
          x={x - 3.5}
          y={y - 3.5}
          width={7}
          height={7}
          rx={1.5}
          transform={`rotate(45 ${x} ${y})`}
          fill={color}
        />
      ))}
      <Circle cx={16} cy={16} r={2.5} fill={color} />
    </Svg>
  );
}
export function Header({
  title,
  subtitle,
  back = false,
  action,
}: {
  title: string;
  subtitle?: string;
  back?: boolean;
  action?: React.ReactNode;
}) {
  return (
    <View style={s.header}>
      <View style={s.row}>
        {back ? (
          <Pressable
            accessibilityRole="button"
            accessibilityLabel="Go back"
            hitSlop={12}
            onPress={() => router.back()}
            style={s.back}
          >
            <Icon name="back" />
          </Pressable>
        ) : (
          <Mark size={25} />
        )}
        <View style={s.headerWords}>
          <Text style={s.brand}>{title}</Text>
          {subtitle && <Text style={s.tiny}>{subtitle}</Text>}
        </View>
      </View>
      {action ?? (
        <Pressable
          accessibilityRole="button"
          accessibilityLabel="Controller connection"
          onPress={() => router.push("/connect")}
          style={s.iconButton}
        >
          <Icon name="settings" size={21} color={colors.muted} />
        </Pressable>
      )}
    </View>
  );
}
export function Screen({
  children,
  title,
  subtitle,
  action,
  back,
  scroll = true,
  refreshControl,
}: {
  children: React.ReactNode;
  title: string;
  subtitle?: string;
  action?: React.ReactNode;
  back?: boolean;
  scroll?: boolean;
  refreshControl?: React.ReactElement;
}) {
  return (
    <SafeAreaView edges={["top", "left", "right"]} style={s.screen}>
      <Header title={title} subtitle={subtitle} action={action} back={back} />
      {scroll ? (
        <ScrollView
          keyboardShouldPersistTaps="handled"
          contentContainerStyle={s.content}
          refreshControl={refreshControl}
        >
          {children}
        </ScrollView>
      ) : (
        children
      )}
    </SafeAreaView>
  );
}
export function Button({
  title,
  onPress,
  icon,
  variant = "primary",
  disabled = false,
  busy = false,
  style,
  accessibilityLabel,
}: {
  accessibilityLabel?: string;
  title: string;
  onPress: () => void;
  icon?: IconName;
  variant?: "primary" | "secondary" | "quiet" | "danger";
  disabled?: boolean;
  busy?: boolean;
  style?: ViewStyle;
}) {
  const dark = variant === "primary";
  const color = dark
    ? colors.surface
    : variant === "danger"
      ? colors.red
      : colors.ink;
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={accessibilityLabel}
      accessibilityState={{ disabled: disabled || busy, busy }}
      disabled={disabled || busy}
      onPress={onPress}
      style={({ pressed }) => [
        s.button,
        dark ? s.primary : variant === "quiet" ? s.quiet : s.secondary,
        (disabled || busy) && s.disabled,
        pressed && s.pressed,
        style,
      ]}
    >
      {busy ? (
        <ActivityIndicator size="small" color={color} />
      ) : icon ? (
        <Icon name={icon} color={color} size={19} />
      ) : null}
      <Text style={[s.buttonText, { color }]}>{title}</Text>
    </Pressable>
  );
}
export function SectionTitle({
  children,
  aside,
}: {
  children: string;
  aside?: string;
}) {
  return (
    <View style={s.sectionHeading}>
      <Text style={s.label}>{children.toUpperCase()}</Text>
      {aside && <Text style={s.tiny}>{aside}</Text>}
    </View>
  );
}
export function Note({
  children,
  tone = "neutral",
}: {
  children: React.ReactNode;
  tone?: "neutral" | "error" | "green";
}) {
  return (
    <View
      style={[
        s.note,
        tone === "error" && { backgroundColor: colors.redSoft },
        tone === "green" && { backgroundColor: colors.greenSoft },
      ]}
    >
      <Text style={[s.noteText, tone === "error" && { color: colors.red }]}>
        {children}
      </Text>
    </View>
  );
}
export function Empty({
  title,
  text,
  icon = "spark",
}: {
  title: string;
  text: string;
  icon?: IconName;
}) {
  return (
    <View style={s.empty}>
      <View style={s.emptyIcon}>
        <Icon name={icon} size={27} color={colors.muted} />
      </View>
      <Text style={s.emptyTitle}>{title}</Text>
      <Text style={s.bodyMuted}>{text}</Text>
    </View>
  );
}
export function Pill({ status, label }: { status: string; label?: string }) {
  const good = [
    "completed",
    "succeeded",
    "enabled",
    "available",
    "planned",
    "implemented",
    "tested",
    "verified",
  ].includes(status);
  const bad = ["failed", "blocked", "revoked"].includes(status);
  const executing = label !== "Waiting for worker" && label !== "Starting agent" && [
    "running",
    "planning",
    "implementing",
    "testing",
    "reviewing",
    "merging",
    "deploying",
  ].includes(status);
  const neutral = ["idle", "disabled", "cancelled"].includes(status);
  const fg = executing
    ? colors.execution
    : good
      ? colors.green
      : bad
        ? colors.red
        : neutral
          ? colors.muted
          : colors.amber;
  return (
    <View
      style={[
        s.pill,
        {
          backgroundColor: executing
            ? colors.redSoft
            : neutral
              ? colors.soft
              : good
                ? colors.greenSoft
                : bad
                  ? colors.redSoft
                  : colors.amberSoft,
        },
      ]}
    >
      <View style={[s.dot, { backgroundColor: fg }]} />
      <Text style={[s.pillText, { color: fg }]}>{label ?? humanStatus(status)}</Text>
    </View>
  );
}
export function RunCard({
  run,
  projectName,
}: {
  run: Run;
  projectName?: string;
}) {
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={`${run.idea}. ${run.kind === "session_history" ? "Imported history, unverified" : humanStatus(run.status)}`}
      onPress={() =>
        router.push(runDestination(run))
      }
      style={({ pressed }) => [s.runCard, pressed && s.pressed]}
    >
      <View style={s.spread}>
        <Text style={s.tiny}>
          {projectName ?? run.project} · {relativeTime(run.updated_at)}
        </Text>
        <Icon name="chevron" color={colors.muted} size={17} />
      </View>
      <Text style={s.cardTitle} numberOfLines={2}>
        {run.idea}
      </Text>
      <View style={s.spread}>
        <Pill status={run.kind === "session_history" ? "idle" : run.status} label={run.kind === "session_history" ? "Imported history · unverified" : undefined} />
        <Text style={s.tiny}>
          {run.kind === "session_history" ? "Session questions" : run.kind === "brainstorm" ? "Brainstorming conversation" : `${run.brain_harness === "claude" ? "Claude" : "Codex"} brain`}
        </Text>
      </View>
    </Pressable>
  );
}
export function Choice({
  title,
  selected,
  onPress,
  subtitle,
}: {
  title: string;
  selected: boolean;
  onPress: () => void;
  subtitle?: string;
}) {
  return (
    <Pressable
      accessibilityRole="radio"
      accessibilityState={{ checked: selected }}
      aria-checked={selected}
      onPress={onPress}
      style={({ pressed }) => [
        s.choice,
        selected && s.choiceSelected,
        pressed && s.pressed,
      ]}
    >
      <View style={[s.radio, selected && { borderColor: colors.accent }]}>
        {selected && <View style={s.radioInside} />}
      </View>
      <View style={{ flex: 1 }}>
        <Text style={s.choiceText}>{title}</Text>
        {subtitle && <Text style={s.tiny}>{subtitle}</Text>}
      </View>
    </Pressable>
  );
}
export function Loading() {
  return (
    <View style={{ padding: 32 }}>
      <ActivityIndicator
        color={colors.accent}
        accessibilityLabel="Loading controller evidence"
      />
    </View>
  );
}

export const s = StyleSheet.create({
  screen: { flex: 1, backgroundColor: colors.paper },
  content: {
    paddingHorizontal: 23,
    paddingTop: 12,
    paddingBottom: 36,
    gap: 16,
  },
  header: {
    paddingHorizontal: 23,
    paddingTop: 14,
    paddingBottom: 18,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    borderBottomWidth: 1,
    borderBottomColor: colors.line,
    gap: 12,
  },
  row: { flexDirection: "row", alignItems: "center", gap: 10 },
  spread: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 12,
    flexWrap: "wrap",
  },
  headerWords: { gap: 3 },
  brand: {
    color: colors.ink,
    fontSize: 20,
    letterSpacing: -0.7,
    fontWeight: "600",
  },
  tiny: { color: colors.muted, fontSize: 12, lineHeight: 18 },
  back: { minWidth: 32, minHeight: 42, justifyContent: "center" },
  iconButton: {
    minWidth: 44,
    minHeight: 44,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: 22,
    backgroundColor: colors.soft,
  },
  hero: {
    fontSize: 46,
    letterSpacing: -2.2,
    lineHeight: 49,
    fontWeight: "500",
    color: colors.ink,
    marginTop: 7,
  },
  body: { fontSize: 14, lineHeight: 23, color: colors.ink },
  bodyMuted: { fontSize: 13, lineHeight: 22, color: colors.muted },
  eyebrow: {
    color: colors.accent,
    fontSize: 10,
    fontWeight: "700",
    letterSpacing: 1.4,
    marginTop: 11,
  },
  button: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "center",
    gap: 9,
    paddingHorizontal: 18,
    paddingVertical: 14,
    minHeight: 49,
    borderRadius: 10,
  },
  buttonText: { fontSize: 13, fontWeight: "600", lineHeight: 19 },
  primary: { backgroundColor: colors.accent },
  secondary: {
    backgroundColor: colors.surface,
    borderWidth: 1,
    borderColor: colors.line,
  },
  quiet: { backgroundColor: "transparent", paddingHorizontal: 8 },
  disabled: { opacity: 0.45 },
  pressed: { opacity: 0.7 },
  card: {
    backgroundColor: colors.surface,
    borderWidth: 1,
    borderColor: colors.line,
    borderRadius: 14,
    padding: 18,
    gap: 14,
  },
  sectionHeading: {
    flexDirection: "row",
    justifyContent: "space-between",
    alignItems: "center",
    gap: 12,
    marginTop: 14,
    marginBottom: 0,
  },
  label: {
    fontSize: 10,
    letterSpacing: 1.2,
    color: colors.muted,
    fontWeight: "600",
  },
  note: { backgroundColor: colors.soft, padding: 14, borderRadius: 9 },
  noteText: { fontSize: 12, lineHeight: 20, color: colors.muted },
  empty: {
    paddingHorizontal: 24,
    paddingVertical: 35,
    alignItems: "center",
    gap: 10,
  },
  emptyIcon: {
    width: 57,
    height: 57,
    borderRadius: 20,
    backgroundColor: colors.soft,
    alignItems: "center",
    justifyContent: "center",
    marginBottom: 3,
  },
  emptyTitle: { color: colors.ink, fontSize: 17, fontWeight: "500" },
  pill: {
    alignSelf: "flex-start",
    flexDirection: "row",
    alignItems: "center",
    gap: 5,
    paddingHorizontal: 8,
    paddingVertical: 5,
    borderRadius: 6,
  },
  pillText: { fontSize: 10, fontWeight: "500" },
  dot: { height: 5, width: 5, borderRadius: 3 },
  runCard: {
    borderBottomWidth: 1,
    borderBottomColor: colors.line,
    paddingVertical: 19,
    gap: 12,
  },
  cardTitle: {
    fontSize: 17,
    fontWeight: "500",
    letterSpacing: -0.35,
    lineHeight: 24,
    color: colors.ink,
  },
  fieldLabel: {
    fontSize: 11,
    color: colors.muted,
    fontWeight: "600",
    marginBottom: 8,
  },
  input: {
    minHeight: 50,
    backgroundColor: colors.surface,
    color: colors.ink,
    borderWidth: 1,
    borderColor: colors.line,
    borderRadius: 10,
    padding: 14,
    fontSize: 15,
  },
  choice: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
    borderWidth: 1,
    borderColor: colors.line,
    borderRadius: 10,
    padding: 13,
    minHeight: 56,
  },
  choiceSelected: {
    backgroundColor: colors.accentSoft,
    borderColor: colors.lineStrong,
  },
  choiceText: { fontSize: 13, fontWeight: "500", color: colors.ink },
  radio: {
    width: 16,
    height: 16,
    borderWidth: 1.3,
    borderColor: colors.lineStrong,
    borderRadius: 8,
    alignItems: "center",
    justifyContent: "center",
  },
  radioInside: {
    width: 8,
    height: 8,
    borderRadius: 4,
    backgroundColor: colors.accent,
  },
  divider: {
    borderBottomWidth: 1,
    borderBottomColor: colors.line,
    marginVertical: 2,
  },
  monospaced: {
    fontFamily: "monospace",
    fontSize: 11,
    lineHeight: 18,
    color: colors.muted,
  },
});
