import React, { useState } from "react";
import {
  KeyboardAvoidingView,
  Platform,
  ScrollView,
  Switch,
  Text,
  TextInput,
  View,
} from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { router } from "expo-router";
import { Button, colors, Mark, Note, s } from "../components/ui";
import { useSession } from "../lib/session";
import { errorMessage } from "../lib/security";

export default function Connect() {
  const {
    connection,
    connect,
    disconnect,
    locked,
    unlock,
    storageError,
    biometricsAvailable,
  } = useSession();
  const [url, setUrl] = useState(connection?.url ?? "");
  const [token, setToken] = useState("");
  const [local, setLocal] = useState(
    connection?.allowLocalDevelopment ?? false,
  );
  const [busy, setBusy] = useState(false);
  const [biometrics, setBiometrics] = useState(
    connection?.requireBiometrics ?? false,
  );
  const [error, setError] = useState<string | null>(null);
  async function submit() {
    setBusy(true);
    setError(null);
    try {
      await connect({
        url,
        token,
        allowLocalDevelopment: local,
        requireBiometrics: biometrics,
      });
      setToken("");
      router.replace("/");
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusy(false);
    }
  }
  async function forget() {
    setBusy(true);
    try {
      await disconnect();
      setToken("");
      setUrl("");
      setError(null);
    } catch {
      setError(
        "Could not remove the saved connection. Unlock your device and try again.",
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <SafeAreaView style={s.screen}>
      <KeyboardAvoidingView
        style={{ flex: 1 }}
        behavior={Platform.OS === "ios" ? "padding" : undefined}
      >
        <ScrollView
          keyboardShouldPersistTaps="handled"
          contentContainerStyle={{
            padding: 28,
            paddingTop: 42,
            gap: 23,
            flexGrow: 1,
          }}
        >
          <View style={[s.row, { marginBottom: 22 }]}>
            <Mark size={34} />
            <Text style={[s.brand, { fontSize: 28 }]}>Kordlet</Text>
          </View>
          <Text style={[s.hero, { fontSize: 42, lineHeight: 46 }]}>
            Your ideas.{"\n"}Your whole team.
          </Text>
          <Text style={s.bodyMuted}>
            Connect your private controller to start work, follow every
            decision, and pick up the conversation wherever you are.
          </Text>
          {storageError && <Note tone="error">{storageError}</Note>}
          {locked && (
            <Button
              title="Unlock saved workspace"
              icon="shield"
              variant="secondary"
              onPress={() => {
                void (async () => {
                  setBusy(true);
                  try {
                    if (await unlock()) router.replace("/");
                  } finally {
                    setBusy(false);
                  }
                })();
              }}
              busy={busy}
            />
          )}
          {connection && (
            <Note tone="green">
              Connected to {connection.url}. Changing the connection requires
              its access key.
            </Note>
          )}
          <View>
            <Text style={s.fieldLabel}>CONTROLLER ADDRESS</Text>
            <TextInput
              accessibilityLabel="Controller HTTPS address"
              value={url}
              onChangeText={setUrl}
              placeholder="https://kordlet.your-domain.com"
              placeholderTextColor={colors.muted}
              style={s.input}
              autoCapitalize="none"
              autoCorrect={false}
              keyboardType="url"
              autoComplete="off"
              textContentType="URL"
              maxLength={512}
            />
          </View>
          <View>
            <Text style={s.fieldLabel}>PRIVATE ACCESS KEY</Text>
            <TextInput
              accessibilityLabel="Private controller access key"
              value={token}
              onChangeText={setToken}
              placeholder="Paste your controller key"
              placeholderTextColor={colors.muted}
              style={s.input}
              autoCapitalize="none"
              autoCorrect={false}
              secureTextEntry
              autoComplete="off"
              textContentType="none"
              maxLength={1024}
            />
          </View>
          {biometricsAvailable && (
            <View style={s.spread}>
              <View style={{ flex: 1 }}>
                <Text style={s.body}>Biometric unlock</Text>
                <Text style={s.tiny}>
                  Protect the saved key with Face ID or fingerprint. Requires
                  the native Kordlet build.
                </Text>
              </View>
              <Switch
                accessibilityLabel="Require biometrics for saved workspace"
                value={biometrics}
                onValueChange={setBiometrics}
                trackColor={{ true: colors.green }}
              />
            </View>
          )}
          {__DEV__ && (
            <View style={s.spread}>
              <View style={{ flex: 1 }}>
                <Text style={s.body}>Local development</Text>
                <Text style={s.tiny}>
                  Allow HTTP on localhost in this development build.
                </Text>
              </View>
              <Switch
                accessibilityLabel="Allow local HTTP development"
                value={local}
                onValueChange={setLocal}
                trackColor={{ true: colors.green }}
              />
            </View>
          )}
          {error && <Note tone="error">{error}</Note>}
          <Button
            title={busy ? "Connecting…" : "Connect to Kordlet"}
            icon="arrow"
            onPress={() => {
              void submit();
            }}
            busy={busy}
            disabled={!url.trim() || !token.trim()}
          />
          <View style={[s.row, { alignItems: "flex-start" }]}>
            <View style={{ paddingTop: 2 }}>
              <Mark size={16} color={colors.muted} />
            </View>
            <Text style={[s.tiny, { flex: 1 }]}>
              {Platform.OS === "web"
                ? "This browser preview keeps the connection in memory. The native app uses encrypted device storage."
                : "Your key is kept in encrypted device storage. Ideas, conversations and run logs are never cached to disk by this app."}
            </Text>
          </View>
          {connection && (
            <View style={{ gap: 8 }}>
              <Button
                title="Back to workspace"
                variant="secondary"
                onPress={() => router.replace("/")}
              />
              <Button
                title="Forget this connection"
                variant="danger"
                onPress={() => {
                  void forget();
                }}
                busy={busy}
              />
            </View>
          )}
          <Text style={[s.tiny, { marginTop: "auto", paddingTop: 20 }]}>
            PRIVATE WORKSPACE · NO THIRD-PARTY ANALYTICS
          </Text>
        </ScrollView>
      </KeyboardAvoidingView>
    </SafeAreaView>
  );
}
