import React, { useState } from "react";
import {
  Alert,
  Pressable,
  RefreshControl,
  Switch,
  Text,
  TextInput,
  View,
} from "react-native";
import {
  Button,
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
import { ExecutionDefaults } from "../../components/ExecutionSettings";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { errorMessage, safeIdentifier } from "../../lib/security";
import { relativeTime } from "../../lib/format";
import type { Machine } from "../../lib/types";

export default function Machines() {
  const { api } = useSession();
  const resource = useResource(api?.machines);
  const snapshot = useResource(api?.snapshot);
  const execution = useResource(api?.executionDefaults, 15000);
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
                    {harness === "codex" ? "Codex" : "Claude"}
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
                <WorkerPermissions node={node} settings={execution.data} refresh={resource.refresh} />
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
