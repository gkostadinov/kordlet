import React, { useState } from "react";
import { Pressable, Text, View } from "react-native";
import { colors, Icon, s } from "./ui";

/** Secondary context stays discoverable in the same conversation feed. */
export function ContextSection({ title, hint, preview, children, onOpen, initiallyOpen = false }: { title: string; hint?: string; preview?: React.ReactNode; children: React.ReactNode; onOpen?: () => void; initiallyOpen?: boolean }) {
  const [open, setOpen] = useState(initiallyOpen);
  return <View style={[s.card, { gap: 12, padding: 14 }]}>
    <Pressable accessibilityRole="button" accessibilityState={{ expanded: open }} onPress={() => { onOpen?.(); setOpen(value => !value); }} style={[s.spread, { minHeight: 44 }]}>
      <View style={{ flex: 1, gap: 3 }}><Text style={s.cardTitle}>{title}</Text>{hint && <Text style={s.tiny}>{hint}</Text>}</View>
      <Icon name={open ? "close" : "plus"} size={18} color={colors.accent} />
    </Pressable>
    {!open && preview}
    {open && children}
  </View>;
}
