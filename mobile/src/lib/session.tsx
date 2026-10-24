import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { AppState, Platform } from "react-native";
import * as SecureStore from "expo-secure-store";
import type { Connection, WorkspacePreferences } from "./types";
import { ApiClient } from "./api";
import { normalizeController, validateToken } from "./security";

const STORAGE_KEY = "kordlet.connection.v1";
const PROTECTED_KEY = "kordlet.connection.biometric.v1";
const MODE_KEY = "kordlet.connection.mode.v1";
const PREFERENCES_KEY = "kordlet.preferences.v1";
interface Session {
  connection: Connection | null;
  api: ApiClient | null;
  ready: boolean;
  active: boolean;
  locked: boolean;
  storageError: string | null;
  biometricsAvailable: boolean;
  unlock: () => Promise<boolean>;
  connect: (connection: Connection) => Promise<void>;
  disconnect: () => Promise<void>;
  preferences: WorkspacePreferences;
  remember: (preferences: WorkspacePreferences) => Promise<void>;
}
const Context = createContext<Session | null>(null);

export function SessionProvider({ children }: { children: React.ReactNode }) {
  const [connection, setConnection] = useState<Connection | null>(null);
  const [ready, setReady] = useState(false);
  const [active, setActive] = useState(AppState.currentState === "active");
  const [locked, setLocked] = useState(false);
  const [storageError, setStorageError] = useState<string | null>(null);
  const [preferences, setPreferences] = useState<WorkspacePreferences>({});
  const preferencesRef = useRef<WorkspacePreferences>({});
  const remember = useCallback(async (patch: WorkspacePreferences) => {
    const next = { ...preferencesRef.current, ...patch };
    preferencesRef.current = next;
    setPreferences(next);
    if (Platform.OS !== "web") {
      try {
        await SecureStore.setItemAsync(PREFERENCES_KEY, JSON.stringify(next), {
          keychainAccessible: SecureStore.WHEN_UNLOCKED_THIS_DEVICE_ONLY,
        });
      } catch {
        /* Keep non-secret workspace defaults in memory if device storage is locked. */
      }
    }
  }, []);
  const [biometricsAvailable] = useState(() => {
    try {
      return (
        Platform.OS !== "web" && SecureStore.canUseBiometricAuthentication()
      );
    } catch {
      return false;
    }
  });
  useEffect(() => {
    const sub = AppState.addEventListener("change", (state) =>
      setActive(state === "active"),
    );
    return () => sub.remove();
  }, []);
  const unlock = useCallback(async () => {
    setStorageError(null);
    try {
      if (Platform.OS === "web" || !(await SecureStore.isAvailableAsync()))
        return false;
      const savedPreferences = await SecureStore.getItemAsync(PREFERENCES_KEY);
      if (savedPreferences) {
        try {
          const value = JSON.parse(savedPreferences) as WorkspacePreferences;
          preferencesRef.current = value;
          setPreferences(value);
        } catch {
          /* Invalid defaults never prevent credential recovery. */
        }
      }
      const biometric =
        (await SecureStore.getItemAsync(MODE_KEY)) === "biometric";
      if (biometric) setLocked(true);
      const saved = await SecureStore.getItemAsync(
        biometric ? PROTECTED_KEY : STORAGE_KEY,
        {
          requireAuthentication: biometric,
          authenticationPrompt: "Unlock your Kordlet workspace",
        },
      );
      if (saved) {
        const value = JSON.parse(saved) as Connection;
        const restored = {
          ...value,
          url: normalizeController(
            value.url,
            value.allowLocalDevelopment,
            __DEV__,
          ),
          token: validateToken(value.token),
        };
        setConnection(restored);
      } else if (biometric) {
        setStorageError(
          "The protected key is unavailable. If device biometrics changed, reconnect once with your controller key.",
        );
      }
      setLocked(false);
      return !!saved;
    } catch {
      // Cancellation/lockout is an unlock outcome, never a reason to delete keys.
      setStorageError(
        "Your saved workspace is locked. Try unlocking again, or reconnect with your controller key.",
      );
      return false;
    } finally {
      setReady(true);
    }
  }, []);
  useEffect(() => {
    const timer = setTimeout(() => {
      void unlock();
    }, 0);
    return () => clearTimeout(timer);
  }, [unlock]);
  const connect = useCallback(
    async (value: Connection) => {
      const validated = {
        ...value,
        url: normalizeController(
          value.url,
          value.allowLocalDevelopment,
          __DEV__,
        ),
        token: validateToken(value.token),
      };
      const client = new ApiClient(validated);
      await client.snapshot(); // Save credentials only after an authenticated round trip.
      if (Platform.OS !== "web") {
        if (!(await SecureStore.isAvailableAsync()))
          throw new Error(
            "Secure device storage is unavailable. Unlock the device and try again.",
          );
        if (validated.requireBiometrics && !biometricsAvailable)
          throw new Error(
            "Biometric protection is unavailable. Use device-secured storage or enable biometrics in device settings.",
          );
        const target = validated.requireBiometrics
          ? PROTECTED_KEY
          : STORAGE_KEY;
        await SecureStore.setItemAsync(target, JSON.stringify(validated), {
          keychainAccessible: SecureStore.WHEN_UNLOCKED_THIS_DEVICE_ONLY,
          requireAuthentication: !!validated.requireBiometrics,
          authenticationPrompt: "Protect your Kordlet workspace",
        });
        await SecureStore.setItemAsync(
          MODE_KEY,
          validated.requireBiometrics ? "biometric" : "device",
        );
        await SecureStore.deleteItemAsync(
          validated.requireBiometrics ? STORAGE_KEY : PROTECTED_KEY,
        );
      }
      setLocked(false);
      setStorageError(null);
      setConnection(validated);
    },
    [biometricsAvailable],
  );
  const disconnect = useCallback(async () => {
    if (Platform.OS !== "web") {
      const deleted = await Promise.allSettled([
        SecureStore.deleteItemAsync(STORAGE_KEY),
        SecureStore.deleteItemAsync(PROTECTED_KEY),
        SecureStore.deleteItemAsync(MODE_KEY),
        SecureStore.deleteItemAsync(PREFERENCES_KEY),
      ]);
      if (deleted.some((result) => result.status === "rejected"))
        throw new Error(
          "Device storage could not be cleared. Unlock the device and try again.",
        );
    }
    setLocked(false);
    setStorageError(null);
    preferencesRef.current = {};
    setPreferences({});
    setConnection(null);
  }, []);
  const api = useMemo(
    () => (connection ? new ApiClient(connection) : null),
    [connection],
  );
  return (
    <Context.Provider
      value={{
        connection,
        api,
        ready,
        active,
        locked,
        storageError,
        biometricsAvailable,
        unlock,
        connect,
        disconnect,
        preferences,
        remember,
      }}
    >
      {children}
    </Context.Provider>
  );
}

export function useSession(): Session {
  const value = useContext(Context);
  if (!value) throw new Error("Session provider unavailable");
  return value;
}
