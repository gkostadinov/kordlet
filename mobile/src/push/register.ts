// Handing this phone's Expo push token to the controller (BUILD_PLAN P10-05). The controller keeps one subscription
// per token and sends through Expo's push service a fixed sentence and an id only, never the work's text.

/** The one call this needs from the live client. */
export type DeviceApi = { call(method: string, path: string, options: { body: unknown }): Promise<unknown> };

/** What the owner is told. `ok` is true only when the controller took the token. */
export type Registration = { ok: boolean; message: string };

/**
 * Registers `token` with the controller over `api`. With no connection nothing is sent and the owner is told so,
 * rather than being told notifications are on.
 */
export async function registerDevice(api: DeviceApi | null | undefined, token: string): Promise<Registration> {
  if (!api) {
    return { ok: false, message: "This phone has a push token, but it is not connected to a controller yet. Connect, then try again." };
  }
  try {
    await api.call("POST", "/api/v2/push/devices", { body: { token } });
    return { ok: true, message: "Notifications are on for this phone. They say only that something needs you, never what." };
  } catch (e) {
    return {
      ok: false,
      message: `This phone has a push token, but the controller did not take it: ${e instanceof Error ? e.message : String(e)}`,
    };
  }
}
