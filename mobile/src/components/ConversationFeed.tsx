import React, { forwardRef, useCallback, useEffect, useImperativeHandle, useRef, useState } from "react";
import { KeyboardAvoidingView, Platform, RefreshControl, ScrollView, Text, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { useFocusEffect } from "expo-router";
import { conversationFollower } from "../lib/conversationFollow";
import { Button, colors, s } from "./ui";

export interface ConversationFeedHandle { latest: () => void; pause: () => void; to: (offset: number) => void }

/** One bounded feed; the composer never participates in its content height. */
export const ConversationFeed = forwardRef<ConversationFeedHandle, {
  scope: object; conversationKey: string; header?: React.ReactNode; children: React.ReactNode;
  composer?: React.ReactNode; refreshing?: boolean; refresh?: () => void; ready?: boolean;
}> (function ConversationFeed({ scope, conversationKey, header, children, composer, refreshing = false, refresh, ready = true }, ref) {
  const policy = conversationFollower(scope, conversationKey);
  const scroll = useRef<React.ElementRef<typeof ScrollView>>(null), frame = useRef<number | null>(null), settle = useRef<number | null>(null);
  const measured = useRef({ content: 0, viewport: 0 }), passive = useRef(false), focused = useRef(true);
  const [following, setFollowing] = useState(policy.following);
  const cancel = useCallback(() => {
    if (frame.current !== null) cancelAnimationFrame(frame.current);
    if (settle.current !== null) cancelAnimationFrame(settle.current);
    frame.current = settle.current = null; passive.current = false;
  }, []);
  const position = useCallback((restore = false) => {
    if (!ready || !focused.current || !measured.current.content || !measured.current.viewport) return;
    cancel();
    const target = policy.layout(measured.current.content, measured.current.viewport);
    if (target === null && !restore) return;
    // A second frame covers text/image and keyboard layout without an animation
    // or a timer that could pull someone away from reading an earlier message.
    passive.current = true;
    frame.current = requestAnimationFrame(() => {
      frame.current = null;
      scroll.current?.scrollTo({ y: policy.restore(), animated: false });
      settle.current = requestAnimationFrame(() => { settle.current = null; passive.current = false; });
    });
  }, [cancel, policy, ready]);
  useEffect(() => cancel, [cancel]);
  useFocusEffect(useCallback(() => {
    focused.current = true; setFollowing(policy.following); position(true);
    return () => { focused.current = false; cancel(); };
  }, [cancel, policy, position]));
  const latest = useCallback(() => { policy.resume(); setFollowing(true); position(true); }, [policy, position]);
  const pause = useCallback(() => { cancel(); policy.pause(); setFollowing(false); }, [cancel, policy]);
  const to = useCallback((offset: number) => {
    pause(); policy.scroll(offset, true); passive.current = true;
    scroll.current?.scrollTo({ y: policy.offset, animated: false });
    settle.current = requestAnimationFrame(() => { settle.current = null; passive.current = false; });
  }, [pause, policy]);
  useImperativeHandle(ref, () => ({ latest, pause, to }), [latest, pause, to]);
  return <KeyboardAvoidingView style={{ flex: 1, minHeight: 0 }} behavior={Platform.OS === "ios" ? "padding" : Platform.OS === "android" ? "height" : undefined}>
    {header}
    <View style={{ flex: 1, minHeight: 0 }}>
      <ScrollView ref={scroll} accessibilityLabel="Conversation feed" style={{ flex: 1 }} keyboardShouldPersistTaps="handled" keyboardDismissMode="on-drag"
        refreshControl={refresh ? <RefreshControl refreshing={refreshing} onRefresh={refresh} tintColor={colors.accent} /> : undefined}
        onLayout={event => { measured.current.viewport = event.nativeEvent.layout.height; position(true); }}
        onContentSizeChange={(_width, height) => { measured.current.content = height; position(true); }}
        onScrollBeginDrag={pause}
        onScroll={event => {
          if (!ready) return;
          const offset = event.nativeEvent.contentOffset.y;
          const followed = policy.following;
          policy.scroll(offset, passive.current);
          if (followed && !policy.following) cancel();
          setFollowing(policy.following);
        }} scrollEventThrottle={32} contentContainerStyle={{ paddingHorizontal: 20, paddingTop: 16, paddingBottom: 22, gap: 18 }}>
        {children}
      </ScrollView>
      {!following && <View style={{ position: "absolute", alignSelf: "center", bottom: 8, borderRadius: 10, backgroundColor: colors.surface, borderWidth: 1, borderColor: colors.line }}>
        <Button title="Back to latest" icon="arrow" variant="quiet" onPress={latest} style={{ minHeight: 44, paddingVertical: 9 }} />
      </View>}
    </View>
    {composer && <SafeAreaView edges={["bottom"]} style={{ backgroundColor: colors.surface, borderTopWidth: 1, borderTopColor: colors.line }}>
      <View style={{ paddingHorizontal: 16, paddingTop: 10, paddingBottom: 10, gap: 8 }}>{composer}</View>
    </SafeAreaView>}
  </KeyboardAvoidingView>;
});

export function ConversationContext({ title, children }: { title: string; children?: React.ReactNode }) {
  return <View style={{ paddingHorizontal: 20, paddingVertical: 10, gap: 6, borderBottomWidth: 1, borderBottomColor: colors.line, backgroundColor: colors.paper }}>
    <Text style={[s.cardTitle, { fontSize: 16, lineHeight: 22 }]} numberOfLines={2}>{title}</Text>
    {children}
  </View>;
}
