import React, { useCallback, useMemo, useRef, useState } from "react";
import {
  Alert,
  Pressable,
  RefreshControl,
  Switch,
  Text,
  TextInput,
  View,
} from "react-native";
import * as Crypto from "expo-crypto";
import {
  Button,
  Choice,
  colors,
  Empty,
  Icon,
  Loading,
  Note,
  Pill,
  s,
  Screen,
  SectionTitle,
} from "../../components/ui";
import { Sheet } from "../../components/Sheet";
import { WorkerPermissions } from "../../components/WorkerPermissions";
import { MachineApps } from "../../components/MachineApps";
import { ExecutionDefaults } from "../../components/ExecutionSettings";
import { useSession } from "../../lib/session";
import { useLive } from "../../stream/useLive";
import { computerUseView, machinesById, newCheckKeys, requestCheck } from "../../screens/machines/computerUse";
import { useResource } from "../../lib/useResource";
import { errorMessage, safeIdentifier } from "../../lib/security";
import { relativeTime } from "../../lib/format";
import type { Machine } from "../../lib/types";
import { authHeaders, usableBase } from "../../stream/client";
import { createClient } from "../../../../web/core/protocol.js";
import {
  LEND_CHOICES,
  LOCKED_HINT,
  createScreenSender,
  nextClockTime,
  screenStatus,
  type ScreenChange,
} from "../../../../web/core/screen.js";

/** The Pill status that colours each screen state: free green, in use as running work, unknown neutral, else amber. */
const SCREEN_PILL: Record<string, string> = { free: "available", in_use: "running", unknown: "idle" };

/**
 * The screens of the machines (SCREEN-GUARD-01), from `GET /api/v2/machines` by worker id, and the sender of the
 * owner's lend and take back (`POST /api/v2/machines/<id>/screen`, with an `Idempotency-Key` kept until the
 * controller confirms the change). A controller that answers no `screen` (an older one) leaves the screen out, as
 * does one not read yet; a later read that fails keeps the screens last read.
 */
function useScreens() {
  const { connection } = useSession();
  const client = useMemo(() => {
    const base = connection ? usableBase(connection.url) : null;
    return connection && base ? createClient({ base, headers: authHeaders(connection) }) : null;
  }, [connection]);
  const sender = useMemo(
    () =>
      client
        ? createScreenSender(
            (method: string, path: string, o: { body: unknown; key: string }) => client.call(method, path, o),
            () => Crypto.randomUUID(),
          )
        : null,
    [client],
  );
  // Read with the other resources of this screen, in the foreground only; a failed read keeps the last screens.
  const loader = useMemo(
    () =>
      client
        ? async () => {
            const answer: any = await client.call("GET", "/api/v2/machines");
            const byId: Record<string, any> = {};
            for (const m of answer?.items ?? []) {
              if (m && typeof m.id === "string") {
                sender?.observe(m);
                byId[m.id] = m;
              }
            }
            return byId;
          }
        : undefined,
    [client, sender],
  );
  const resource = useResource(loader, 10000);
  const screens = resource.data ?? {};
  const refresh = resource.refresh;
  return { screens, sender, refresh };
}

/**
 * A machine's screen: its state (Free, In use by <card>, Owner active, Locked, Lent until <time>, Unknown), the lend
 * while a card uses the lent screen, and the owner's Lend screen and Take back. Nothing when the controller answers no
 * screen for it.
 */
function MachineScreen({
  node,
  machine,
  send,
}: {
  node: Machine;
  machine: any;
  send: ((id: string, change: ScreenChange) => Promise<void>) | null;
}) {
  const status = screenStatus(machine);
  const [open, setOpen] = useState(false);
  const [choice, setChoice] = useState("hour");
  const [time, setTime] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** A change in flight, so a fast second tap sends nothing. */
  const acting = useRef(false);
  if (!status) return null;
  async function act(change: () => ScreenChange, close: boolean) {
    if (!send || acting.current) return;
    acting.current = true;
    setBusy(true);
    setError(null);
    try {
      await send(node.id, change());
      if (close) setOpen(false);
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      acting.current = false;
      setBusy(false);
    }
  }
  const lend = () =>
    act(
      () =>
        choice === "time"
          ? { action: "lend", choice: "time", until: nextClockTime(time) }
          : { action: "lend", choice: choice === "taken_back" ? "taken_back" : "hour" },
      true,
    );
  return (
    <View style={{ gap: 6 }}>
      <View style={s.spread}>
        <Text style={s.body}>Screen</Text>
        <Pill status={SCREEN_PILL[status.state] ?? "attention"} label={status.label} />
      </View>
      {status.lend && <Text style={s.tiny}>{status.lend}</Text>}
      {status.hint && <Text style={s.tiny}>{status.hint}</Text>}
      {status.idle && <Text style={s.tiny}>{status.idle}</Text>}
      {send && (
        <View style={s.row}>
          <Button
            title="Lend screen"
            variant="quiet"
            disabled={busy}
            onPress={() => {
              setError(null);
              setOpen(true);
            }}
            style={{ minHeight: 34, paddingVertical: 5 }}
          />
          {status.lent && (
            <Button
              title="Take back"
              variant="quiet"
              busy={busy && !open}
              disabled={busy}
              onPress={() => void act(() => ({ action: "take_back" }), false)}
              style={{ minHeight: 34, paddingVertical: 5 }}
            />
          )}
        </View>
      )}
      {error && !open && <Note tone="error">{error}</Note>}
      <Sheet visible={open} title={`Lend screen · ${node.machine}`} onClose={() => { if (!busy) setOpen(false); }}>
        <Text style={s.bodyMuted}>
          A card that may use the screen can start on it without waiting for you to be idle. Real input from you stops
          it at once.
        </Text>
        {LEND_CHOICES.map((c) => (
          <Choice key={c.value} title={c.label} selected={choice === c.value} onPress={() => setChoice(c.value)} />
        ))}
        {choice === "time" && (
          <View>
            <Text style={s.fieldLabel}>LEND UNTIL (24-HOUR TIME)</Text>
            <TextInput
              accessibilityLabel={`Lend the screen of ${node.machine} until`}
              value={time}
              onChangeText={setTime}
              placeholder="18:00"
              placeholderTextColor={colors.muted}
              style={s.input}
              autoCapitalize="none"
              autoCorrect={false}
              keyboardType="numbers-and-punctuation"
              maxLength={5}
            />
            <Text style={s.tiny}>Today, or tomorrow when that time has passed.</Text>
          </View>
        )}
        <Text style={s.tiny}>{LOCKED_HINT}</Text>
        {error && <Note tone="error">{error}</Note>}
        <Button title="Lend screen" icon="check" busy={busy} disabled={busy} onPress={() => void lend()} />
      </Sheet>
    </View>
  );
}

/** Per agent: Desktop, Browser only or Not available with why, when it was last checked; then the owner's Check again. */
function ComputerUse({ view, error, onCheck, busy }: { view: ReturnType<typeof computerUseView>; error: string | null; onCheck: () => void; busy: boolean }) {
  return (
    <View style={{ gap: 8 }}>
      <Text style={s.label}>COMPUTER USE</Text>
      {view.lines.length === 0 && <Text style={s.tiny}>Not available: nothing is reported for this machine yet.</Text>}
      {view.lines.map((line) => (
        <View key={line.harness} style={{ gap: 2 }} accessible accessibilityLabel={`${line.harness}: ${line.label}${line.reason ? `. ${line.reason}` : ""}. ${line.checked}`}>
          <View style={[s.row, { flexWrap: "wrap" }]}>
            <Text style={[s.body, { fontWeight: "600" }]}>{line.harness === "codex" ? "Codex" : line.harness === "claude" ? "Claude" : line.harness}</Text>
            <View style={{ backgroundColor: line.level === "desktop" ? colors.greenSoft : colors.soft, borderRadius: 5, paddingVertical: 3, paddingHorizontal: 8 }}>
              <Text style={{ color: line.level === "desktop" ? colors.green : line.level === "none" ? colors.red : colors.ink, fontSize: 12, fontWeight: "600" }}>{line.label}</Text>
            </View>
            <Text style={s.tiny}>{line.checked}</Text>
          </View>
          {!!line.reason && <Text style={s.tiny}>{line.reason}</Text>}
        </View>
      ))}
      {view.check && (
        <Button
          title={view.check.label}
          accessibilityLabel={view.check.accessibilityLabel}
          variant="quiet"
          disabled={view.check.disabled}
          busy={busy}
          onPress={onCheck}
          style={{ minHeight: 34, alignSelf: "flex-start", paddingVertical: 5 }}
        />
      )}
      {!!error && <Note tone="error">{error}</Note>}
    </View>
  );
}

export default function Machines() {
  const { api } = useSession();
  const resource = useResource(api?.machines);
  const snapshot = useResource(api?.snapshot);
  const execution = useResource(api?.executionDefaults, 15000);
  const screens = useScreens();
  /** Lends a machine's screen or takes it back, then reads the screens again. */
  const sendScreen = screens.sender
    ? async (id: string, change: ScreenChange) => {
        await screens.sender?.request(id, change);
        await screens.refresh();
      }
    : null;
  // COMPUTER-USE-01: what each agent can do on the screen. The route is the owner's, so a list that loaded is theirs.
  const { live } = useLive();
  const loadCu = useCallback(() => live!.api.call("GET", "/api/v2/machines"), [live]);
  const computerUse = useResource(live ? loadCu : undefined, 15000);
  const cuMachines = machinesById(computerUse.data, computerUse.error);
  const checkKeys = useRef(newCheckKeys());
  const [checking, setChecking] = useState<string | null>(null);
  const [checkError, setCheckError] = useState<{ id: string; text: string } | null>(null);
  async function checkAgain(id: string) {
    if (!live || checking) return;
    setChecking(id);
    setCheckError(null);
    try {
      await requestCheck(live.api, id, checkKeys.current, () => `k-${Crypto.randomUUID()}`);
      await computerUse.refresh();
    } catch (failure) {
      setCheckError({ id, text: errorMessage(failure) });
    } finally {
      setChecking(null);
    }
  }
  const [showEnroll, setShowEnroll] = useState(false);
  const [nodeId, setNodeId] = useState("");
  const [machine, setMachine] = useState("");
  const [projects, setProjects] = useState<string[]>([]);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [enrollment, setEnrollment] = useState<{
    credential_path: string;
    instructions: string;
  } | null>(null);
  async function toggle(node: Machine) {
    if (!api || busyId) return;
    setBusyId(node.id);
    setError(null);
    try {
      await api.setMachine(node.id, !node.enabled);
      await resource.refresh();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusyId(null);
    }
  }
  async function pause(paused: boolean) {
    if (!api || busyId) return;
    setBusyId("controller");
    setError(null);
    try {
      await api.control(paused);
      await snapshot.refresh();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setBusyId(null);
    }
  }
  function revoke(node: Machine) {
    Alert.alert(
      `Remove ${node.machine}?`,
      "This revokes its worker credential. Reconnecting this machine will require a fresh enrollment.",
      [
        { text: "Keep machine", style: "cancel" },
        {
          text: "Revoke access",
          style: "destructive",
          onPress: () => {
            void (async () => {
              if (!api) return;
              setBusyId(node.id);
              try {
                await api.revokeMachine(node.id);
                await resource.refresh();
              } catch (failure) {
                setError(errorMessage(failure));
              } finally {
                setBusyId(null);
              }
            })();
          },
        },
      ],
    );
  }
  async function enroll() {
    if (!api || busyId) return;
    setBusyId("enroll");
    setError(null);
    try {
      setEnrollment(
        await api.enroll(
          safeIdentifier(nodeId.trim()),
          safeIdentifier(machine.trim()),
          projects,
        ),
      );
      await resource.refresh();
    } catch (failure) {
      setError(errorMessage(failure));
      void resource.refresh();
    } finally {
      setBusyId(null);
    }
  }
  const nodes = resource.data?.nodes ?? [];
  return (
    <Screen
      title="Machines"
      subtitle="Your team, across your machines"
      refreshControl={
        <RefreshControl
          refreshing={resource.loading && !!resource.data}
          onRefresh={() => {
            void resource.refresh();
            void snapshot.refresh();
            void screens.refresh();
            void computerUse.refresh();
          }}
          tintColor={colors.accent}
        />
      }
    >
      <View style={s.spread}>
        <Text style={[s.hero, { fontSize: 36, lineHeight: 42 }]}>
          Connected capacity.
        </Text>
      </View>
      <Text style={s.bodyMuted}>
        Give each machine the work it can do. Draining a machine lets its
        current job finish and stops new assignments.
      </Text>
      <View style={[s.card, { padding: 17 }]}>
        <View style={s.spread}>
          <View style={{ flex: 1 }}>
            <Text style={s.cardTitle}>New work</Text>
            <Text style={[s.tiny, { marginTop: 4 }]}>
              {snapshot.data?.paused
                ? "Dispatch is paused for the whole team."
                : "Available machines can accept new jobs."}
            </Text>
          </View>
          <Switch
            accessibilityLabel="Allow new work across all machines"
            value={snapshot.data ? !snapshot.data.paused : false}
            disabled={!snapshot.data || !!busyId}
            onValueChange={(value) => {
              void pause(!value);
            }}
            trackColor={{ true: colors.green }}
          />
        </View>
      </View>
      {(error || resource.error || snapshot.error) && !showEnroll && (
        <Note tone="error">{error ?? resource.error ?? snapshot.error}</Note>
      )}
      <ExecutionDefaults settings={execution.data} error={execution.error} refresh={execution.refresh} />
      <SectionTitle
        aside={`${nodes.filter((node) => node.online).length} online`}
      >
        Your machines
      </SectionTitle>
      {!resource.data && resource.loading ? (
        <Loading />
      ) : !nodes.length ? (
        <Empty
          title="Bring your team online"
          text="Enroll a machine, install its private worker configuration, and it will appear here."
          icon="machines"
        />
      ) : (
        nodes.map((node) => (
          <View key={node.id} style={s.card}>
            <View style={s.spread}>
              <View style={[s.row, { flex: 1 }]}>
                <View
                  style={{
                    height: 42,
                    width: 42,
                    borderRadius: 13,
                    backgroundColor: node.online
                      ? colors.greenSoft
                      : colors.soft,
                    justifyContent: "center",
                    alignItems: "center",
                  }}
                >
                  <Icon
                    name="machines"
                    color={node.online ? colors.green : colors.muted}
                    size={23}
                  />
                </View>
                <View style={{ flex: 1 }}>
                  <Text style={s.cardTitle}>{node.machine}</Text>
                  <Text style={s.tiny}>
                    {node.online ? "Online" : "Offline"} ·{" "}
                    {relativeTime(node.last_seen)}
                  </Text>
                </View>
              </View>
              <Pill status={node.status} />
            </View>
            <Text selectable style={s.tiny}>
              {node.id}
            </Text>
            <View style={s.row}>
              {node.harnesses.map((harness) => (
                <View
                  key={harness}
                  style={{
                    backgroundColor: colors.soft,
                    borderRadius: 5,
                    paddingVertical: 5,
                    paddingHorizontal: 8,
                  }}
                >
                  <Text style={{ color: colors.ink, fontSize: 11 }}>
                    {harness === "codex" ? "Codex" : harness === "claude" ? "Claude" : harness}
                  </Text>
                </View>
              ))}
              <Text style={s.tiny}>
                {node.active_jobs} active job{node.active_jobs === 1 ? "" : "s"}
              </Text>
            </View>
            <Text style={s.tiny}>
              {node.projects.length
                ? node.projects.join(" · ")
                : "No projects enrolled"}
            </Text>
            {node.status !== "revoked" && (
              <>
                <View style={s.divider} />
                <ComputerUse
                  view={computerUseView(node, cuMachines?.get(node.id), checking === node.id)}
                  error={checkError?.id === node.id ? checkError.text : computerUse.error ? `Cannot refresh computer use: ${computerUse.error}` : null}
                  onCheck={() => void checkAgain(node.id)}
                  busy={checking === node.id}
                />
                <MachineApps id={node.id} name={node.machine} machine={cuMachines.get(node.id)} refresh={computerUse.refresh} />
                <View style={s.divider} />
                <WorkerPermissions node={node} settings={execution.data} refresh={resource.refresh} />
                <MachineScreen node={node} machine={screens.screens[node.id]} send={sendScreen} />
                <View style={s.spread}>
                  <View style={{ flex: 1 }}>
                    <Text style={s.body}>
                      {node.enabled
                        ? "Accepting work"
                        : node.active_jobs
                          ? "Draining current work"
                          : "New work disabled"}
                    </Text>
                    <Text style={s.tiny}>This machine only</Text>
                  </View>
                  <Switch
                    accessibilityLabel={`Allow new work on ${node.machine}`}
                    value={node.enabled}
                    disabled={!!busyId}
                    onValueChange={() => {
                      void toggle(node);
                    }}
                    trackColor={{ true: colors.green }}
                  />
                </View>
                <Button
                  title="Revoke machine access"
                  variant="quiet"
                  disabled={node.active_jobs > 0 || !!busyId}
                  onPress={() => revoke(node)}
                  style={{
                    minHeight: 34,
                    alignSelf: "flex-start",
                    paddingVertical: 5,
                  }}
                />
                {node.active_jobs > 0 && (
                  <Text style={s.tiny}>
                    Drain and finish active jobs before revoking access.
                  </Text>
                )}
              </>
            )}
          </View>
        ))
      )}
      <Button
        title="Enroll a machine"
        icon="plus"
        variant="secondary"
        onPress={() => {
          setShowEnroll(true);
          setEnrollment(null);
          setError(null);
        }}
      />
      <Note>
        Enrollment creates a scoped credential on your controller. A worker
        still needs to be installed and started on the machine; this app never
        takes over an existing chat.
      </Note>
      <Sheet
        visible={showEnroll}
        title={enrollment ? "Machine enrolled" : "Bring a machine online"}
        onClose={() => setShowEnroll(false)}
      >
        {enrollment ? (
          <>
            <Note tone="green">
              Enrollment is ready. The machine will appear online when its
              worker connects.
            </Note>
            <Text style={s.body}>{enrollment.instructions}</Text>
            <Text style={s.fieldLabel}>PRIVATE FILE ON CONTROLLER</Text>
            <Text selectable style={s.monospaced}>
              {enrollment.credential_path}
            </Text>
            <Text style={s.tiny}>
              Transfer this file privately to the machine. Its credential
              contents are never returned to this app.
            </Text>
            <Button
              title="Done"
              icon="check"
              onPress={() => setShowEnroll(false)}
            />
          </>
        ) : (
          <>
            <Text style={s.bodyMuted}>
              Use a unique worker ID, then choose the projects this machine may
              work on.
            </Text>
            <View>
              <Text style={s.fieldLabel}>WORKER ID</Text>
              <TextInput
                accessibilityLabel="New worker ID"
                value={nodeId}
                onChangeText={setNodeId}
                placeholder="ubuntu-build-02"
                placeholderTextColor={colors.muted}
                style={s.input}
                autoCapitalize="none"
                autoCorrect={false}
                maxLength={96}
              />
            </View>
            <View>
              <Text style={s.fieldLabel}>MACHINE ID</Text>
              <TextInput
                accessibilityLabel="Machine ID"
                value={machine}
                onChangeText={setMachine}
                placeholder="ubuntu-vm"
                placeholderTextColor={colors.muted}
                style={s.input}
                autoCapitalize="none"
                autoCorrect={false}
                maxLength={96}
              />
            </View>
            <Text style={s.fieldLabel}>AUTHORIZED PROJECTS</Text>
            {snapshot.data?.projects.map((project) => (
              <Pressable
                key={project.id}
                accessibilityRole="checkbox"
                accessibilityState={{ checked: projects.includes(project.id) }}
                onPress={() =>
                  setProjects((prior) =>
                    prior.includes(project.id)
                      ? prior.filter((id) => id !== project.id)
                      : [...prior, project.id],
                  )
                }
                style={[
                  s.choice,
                  { flex: undefined },
                  projects.includes(project.id) && s.choiceSelected,
                ]}
              >
                <View
                  style={{
                    width: 20,
                    height: 20,
                    borderWidth: 1,
                    borderColor: projects.includes(project.id)
                      ? colors.accent
                      : colors.line,
                    backgroundColor: projects.includes(project.id)
                      ? colors.accent
                      : colors.surface,
                    borderRadius: 5,
                    alignItems: "center",
                    justifyContent: "center",
                  }}
                >
                  {projects.includes(project.id) && (
                    <Icon name="check" size={14} color={colors.surface} />
                  )}
                </View>
                <Text style={s.body}>{project.name}</Text>
              </Pressable>
            ))}
            {error && <Note tone="error">{error}</Note>}
            <Button
              title="Create enrollment"
              icon="arrow"
              busy={busyId === "enroll"}
              disabled={!nodeId.trim() || !machine.trim() || !projects.length}
              onPress={() => {
                void enroll();
              }}
            />
          </>
        )}
      </Sheet>
    </Screen>
  );
}
