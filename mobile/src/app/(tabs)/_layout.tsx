import React from "react";
import { Tabs } from "expo-router";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { colors, Icon, type IconName } from "../../components/ui";

export default function TabsLayout() {
  const insets = useSafeAreaInsets();
  const bottom = Math.max(insets.bottom, 12);
  const icon = (name: IconName) =>
    function TabIcon({ color }: { color: unknown }) {
      return (
        <Icon
          name={name}
          color={typeof color === "string" ? color : colors.muted}
          size={22}
        />
      );
    };
  return (
    <Tabs
      screenOptions={{
        headerShown: false,
        tabBarActiveTintColor: colors.accent,
        tabBarInactiveTintColor: colors.muted,
        tabBarStyle: {
          backgroundColor: colors.surface,
          borderTopColor: colors.line,
          height: 61 + bottom,
          paddingTop: 9,
          paddingBottom: bottom,
          elevation: 0,
        },
        tabBarLabelStyle: { fontSize: 10, fontWeight: "600", marginTop: 3 },
      }}
    >
      <Tabs.Screen
        name="index"
        options={{ title: "Board", tabBarIcon: icon("spark") }}
      />
      <Tabs.Screen
        name="inbox"
        options={{ title: "Needs you", tabBarIcon: icon("shield") }}
      />
      <Tabs.Screen
        name="ask"
        options={{ title: "Ask", tabBarIcon: icon("send") }}
      />
      <Tabs.Screen
        name="runs"
        options={{ title: "Runs", tabBarIcon: icon("runs") }}
      />
      <Tabs.Screen
        name="machines"
        options={{ title: "Machines", tabBarIcon: icon("machines") }}
      />
      <Tabs.Screen
        name="usage"
        options={{ title: "Usage", tabBarIcon: icon("usage") }}
      />
    </Tabs>
  );
}
