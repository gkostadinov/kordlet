// The app's config: app.json, plus the Expo project id push tokens need, taken from the build environment so the
// id of the owner's Expo account is never committed (set KORDLET_EXPO_PROJECT_ID when building).
import type { ConfigContext, ExpoConfig } from "expo/config";

export default ({ config }: ConfigContext): ExpoConfig => {
  const projectId = process.env.KORDLET_EXPO_PROJECT_ID?.trim();
  return {
    ...(config as ExpoConfig),
    extra: {
      ...config.extra,
      ...(projectId ? { eas: { ...(config.extra?.eas ?? {}), projectId } } : {}),
    },
  };
};
