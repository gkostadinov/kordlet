// Notifications on the phone (BUILD_PLAN P10-05): how a notification is shown, the Android channel, turning push on
// at the owner's request, and opening the screen a tapped notification names. Payloads carry no content
// (`./payload.ts`): the app shows a fixed sentence and reads the rest from the controller once opened.

import { Platform } from "react-native";
import Constants from "expo-constants";
import * as Notifications from "expo-notifications";
import { AndroidImportance, IosAuthorizationStatus } from "expo-notifications";
import { pushTarget, type PushTarget } from "./payload";

/** Shows a notification that arrives while the app is open. */
export function configureNotifications() {
  if (Platform.OS === "web") return;
  Notifications.setNotificationHandler({
    handleNotification: async () => ({
      shouldShowBanner: true,
      shouldShowList: true,
      shouldPlaySound: true,
      shouldSetBadge: false,
    }),
  });
}

/** The Expo project id push tokens need, if the app was built with one. */
export function projectId(): string | null {
  const fromEas = (Constants as { easConfig?: { projectId?: string } }).easConfig?.projectId;
  const fromExtra = (Constants.expoConfig?.extra as { eas?: { projectId?: string } } | undefined)?.eas?.projectId;
  const id = fromEas ?? fromExtra;
  return typeof id === "string" && id ? id : null;
}

/** What turning notifications on came to. */
export type PushSetup = { ok: true; token: string } | { ok: false; reason: string };

/** Asks for permission and this device's push token; says plainly what is missing when it cannot. */
export async function enablePush(): Promise<PushSetup> {
  if (Platform.OS === "web") return { ok: false, reason: "Notifications on the web build come from the web client." };
  if (Platform.OS === "android") {
    // A channel must exist before Android asks for permission or gives a token.
    await Notifications.setNotificationChannelAsync("needs-you", {
      name: "Needs you",
      importance: AndroidImportance.HIGH,
    });
  }
  const current = await Notifications.getPermissionsAsync();
  const granted = (s: Notifications.NotificationPermissionsStatus) =>
    s.granted || s.ios?.status === IosAuthorizationStatus.PROVISIONAL;
  const settings = granted(current) ? current : await Notifications.requestPermissionsAsync();
  if (!granted(settings)) return { ok: false, reason: "Notifications are off for Kordlet in this device's settings." };
  const id = projectId();
  if (!id) {
    return {
      ok: false,
      reason:
        "This build has no Expo project id, which push needs: build with KORDLET_EXPO_PROJECT_ID set. Notifications stay off.",
    };
  }
  try {
    const token = await Notifications.getExpoPushTokenAsync({ projectId: id });
    return { ok: true, token: token.data };
  } catch (e) {
    return { ok: false, reason: `Could not get a push token: ${e instanceof Error ? e.message : String(e)}` };
  }
}

/**
 * Calls `open` with the screen of every notification the owner taps, the one that opened the app included.
 * Answers the function that stops listening.
 */
export function onNotificationTap(open: (target: PushTarget) => void): () => void {
  // Expo Notifications is native-only. The web build uses its web client's notification lifecycle.
  if (Platform.OS === "web") return () => {};
  const handle = (response: Notifications.NotificationResponse | null | undefined) => {
    if (!response || response.actionIdentifier !== Notifications.DEFAULT_ACTION_IDENTIFIER) return;
    open(pushTarget(response.notification.request.content.data));
  };
  const last = Notifications.getLastNotificationResponse();
  if (last) {
    handle(last);
    void Notifications.clearLastNotificationResponseAsync();
  }
  const sub = Notifications.addNotificationResponseReceivedListener(handle);
  return () => sub.remove();
}
