import React, { useEffect } from "react";
import { ActivityIndicator, StyleSheet, Text, View } from "react-native";
import { Stack, router, useSegments } from "expo-router";
import { StatusBar } from "expo-status-bar";
import { SafeAreaProvider } from "react-native-safe-area-context";
import { SessionProvider, useSession } from "../lib/session";
import { colors, Mark } from "../components/ui";
import { configureNotifications, onNotificationTap } from "../push/notifications";

configureNotifications();

function Navigation() {
  const { ready, connection, active } = useSession();
  const segments = useSegments();
  useEffect(() => {
    if (ready && !connection && segments[0] !== "connect")
      router.replace("/connect");
  }, [ready, connection, segments]);
  // A tapped notification opens what it names; the screen reads the rest from the controller.
  useEffect(() => {
    if (!ready || !connection) return undefined;
    return onNotificationTap((target) => {
      if (target.screen === "card") router.push({ pathname: "/live/[id]", params: { id: target.id } });
      else if (target.screen === "run") router.push({ pathname: "/run/[id]", params: { id: target.id } });
      else router.push("/(tabs)/inbox");
    });
  }, [ready, connection]);
  if (!ready)
    return (
      <View style={styles.cover}>
        <Mark size={50} />
        <Text style={styles.title}>Kordlet</Text>
        <ActivityIndicator color={colors.accent} />
      </View>
    );
  return (
    <View style={{ flex: 1 }}>
      <StatusBar style="auto" />
      <Stack
        screenOptions={{
          headerShown: false,
          contentStyle: { backgroundColor: colors.paper },
        }}
      >
        <Stack.Screen name="(tabs)" />
        <Stack.Screen
          name="connect"
          options={{ presentation: "fullScreenModal" }}
        />
        <Stack.Screen name="run/[id]" />
        <Stack.Screen name="card/[id]" />
        <Stack.Screen name="brainstorm/[id]" />
        <Stack.Screen name="trash" />
      </Stack>
      {!active && (
        <View
          style={[StyleSheet.absoluteFill, styles.cover]}
          accessibilityViewIsModal
        >
          <Mark size={50} />
          <Text style={styles.title}>Kordlet</Text>
        </View>
      )}
    </View>
  );
}
export default function RootLayout() {
  return (
    <SafeAreaProvider>
      <SessionProvider>
        <Navigation />
      </SessionProvider>
    </SafeAreaProvider>
  );
}
const styles = StyleSheet.create({
  cover: {
    flex: 1,
    alignItems: "center",
    justifyContent: "center",
    backgroundColor: colors.paper,
    gap: 22,
  },
  title: {
    fontSize: 32,
    letterSpacing: -1.3,
    color: colors.ink,
    fontWeight: "600",
  },
});
