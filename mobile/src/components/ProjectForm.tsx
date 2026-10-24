import React, { useRef, useState } from "react";
import { Pressable, Text, TextInput, View } from "react-native";
import { Button, Choice, colors, Icon, Note, s } from "./ui";
import { useSession } from "../lib/session";
import { errorMessage } from "../lib/security";
import type { Harness, Project, ProjectDraft, ProjectPreview, Worker } from "../lib/types";
import { initialFinishChoice, publicationChange, type FinishChoice } from "../lib/projects";

export function ProjectForm({ busy, error, onSave, initial, workers }: {
  busy: boolean;
  error: string | null;
  onSave: (draft: ProjectDraft) => void;
  initial?: Project;
  workers: Worker[];
}) {
  const { api } = useSession();
  const [repository, setRepository] = useState(initial?.github_repo ?? "");
  const [name, setName] = useState(initial?.name ?? "");
  const [command, setCommand] = useState(initial?.test_command ?? "");
  const [harness, setHarness] = useState<Harness>(initial?.planner_harness ?? "codex");
  const [finish, setFinish] = useState<FinishChoice>(() => initialFinishChoice(initial));
  const [settings, setSettings] = useState(!!initial);
  const [workerIds, setWorkerIds] = useState<string[] | undefined>(initial?.selected_workers);
  const workersEdited = useRef(false);
  const [preview, setPreview] = useState<ProjectPreview | null>(null);
  const [checking, setChecking] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const generation = useRef(0);
  const commandEdited = useRef(!!initial);
  const lastPreview = useRef("");
  async function inspect() {
    const value = repository.trim();
    if (!value || !api || value === lastPreview.current) return;
    const current = ++generation.current;
    setChecking(true); setPreviewError(null);
    try {
      const result = await api.previewProject(value);
      if (generation.current !== current) return;
      lastPreview.current = value;
      setPreview(result);
      if (!commandEdited.current && result.suggested_test_command) setCommand(result.suggested_test_command);
    } catch (cause) {
      if (generation.current === current) setPreviewError(errorMessage(cause));
    } finally {
      if (generation.current === current) setChecking(false);
    }
  }
  function save() {
    if (!repository.trim() || busy) return;
    commandEdited.current = true;
    onSave({ github_repo: repository.trim(), planner_harness: harness,
      ...(name.trim() ? { name: name.trim() } : {}),
      ...(command.trim() || initial ? { test_command: command.trim() } : {}),
      ...(workersEdited.current ? { worker_ids: workerIds ?? [] } : {}),
      ...publicationChange(initial, finish),
    });
  }
  return <>
    <View style={{ gap: 8 }}>
      <Text style={s.body}>GitHub repository</Text>
      <TextInput accessibilityLabel="GitHub repository" value={repository} onChangeText={(value) => {
        generation.current += 1; setRepository(value); setPreview(null); setPreviewError(null); setChecking(false);
        lastPreview.current = "";
        if (!commandEdited.current) setCommand("");
      }} onBlur={() => { void inspect(); }} placeholder="github.com/owner/repository" placeholderTextColor={colors.muted}
        autoCapitalize="none" autoCorrect={false} keyboardType="url" autoFocus={!initial} editable={!busy && !initial} maxLength={500} style={s.input} />
      {checking && <Text accessibilityLiveRegion="polite" style={s.tiny}>Checking the repository…</Text>}
      {preview?.available && <Text style={s.bodyMuted}>{preview.name}{preview.default_branch ? ` · Default branch: ${preview.default_branch}` : " · Default branch unavailable"}</Text>}
      {preview && !preview.available && <Note>{preview.reason || "Repository details are unavailable. You can save the project and finish connecting it later."}</Note>}
      {previewError && <Note>{previewError}</Note>}
    </View>
    <View style={{ gap: 8 }}>
      <Text style={s.body}>Verification commands</Text>
      <TextInput accessibilityLabel="Verification commands" accessibilityHint="One command per line. Commands run in order without shell pipelines." value={command} onChangeText={(value) => { commandEdited.current = true; setCommand(value); }}
        placeholder={"npm run check\nnpm test"} placeholderTextColor={colors.muted} autoCapitalize="none" autoCorrect={false} editable={!busy} multiline numberOfLines={3} textAlignVertical="top" maxLength={12000} style={[s.input, { minHeight: 104, lineHeight: 23 }]} />
      <Text style={s.tiny}>One command per line, run in order before independent review. Quote arguments with spaces; shell pipelines are not supported. Up to 30 commands.</Text>
      {!command.trim() && <Text style={s.tiny}>Optional now. Choose verification commands before starting work.</Text>}
    </View>
    <View style={{ gap: 8 }}>
      <Text style={s.body}>Finish after</Text>
      {initial && !initial.publication && <Choice title="Keep current project policy" selected={finish === "preserve"} onPress={() => { if (!busy) setFinish("preserve"); }} />}
      <Choice title="Verify only" selected={finish === "verify"} onPress={() => { if (!busy) setFinish("verify"); }} />
      <Choice title="Merge into task branch" selected={finish === "auto_merge"} onPress={() => { if (!busy) setFinish("auto_merge"); }} />
      {initial?.publication?.mode === "manual_merge" && <Choice title="Manual merge · current policy" selected={finish === "manual_merge"} onPress={() => { if (!busy) setFinish("manual_merge"); }} />}
      {initial?.publication?.status === "needs_worker" && initial.publication.reason && <Note>{initial.publication.reason}</Note>}
      <Text style={s.tiny}>{finish === "auto_merge" ? "After tests and independent review, merge into the task’s selected target branch when an authorized publisher is ready." : finish === "verify" ? "Record verification and keep the result unmerged." : "Keep the project’s existing completion policy."}</Text>
    </View>
    <Pressable accessibilityRole="button" accessibilityState={{ expanded: settings }} onPress={() => setSettings(!settings)} style={[s.spread, { minHeight: 44 }]}>
      <Text style={s.body}>Project settings</Text><Icon name={settings ? "close" : "plus"} color={colors.muted} size={18} />
    </Pressable>
    {settings && <View style={{ gap: 12 }}>
      <Text style={s.body}>Display name</Text>
      <TextInput accessibilityLabel="Project display name" value={name} onChangeText={setName} placeholder={preview?.name || "Use the repository name"} placeholderTextColor={colors.muted} editable={!busy} maxLength={120} style={s.input} />
      <Text style={s.body}>Lead agent</Text>
      {(["codex", "claude"] as Harness[]).map((value) => <Choice key={value} title={value === "codex" ? "Codex" : "Claude"} selected={harness === value} onPress={() => { if (!busy) setHarness(value); }} />)}
      <Text style={s.body}>Workers</Text>
      {workerIds === undefined && <Text style={s.tiny}>The controller selects available workers unless you choose them here.</Text>}
      {workers.map((worker) => <Pressable key={worker.id} accessibilityRole="checkbox" accessibilityState={{ checked: workerIds?.includes(worker.id) ?? false, disabled: busy }} disabled={busy}
        onPress={() => { workersEdited.current = true; setWorkerIds((prior) => prior?.includes(worker.id) ? prior.filter((id) => id !== worker.id) : [...(prior ?? []), worker.id]); }} style={[s.spread, { paddingVertical: 10 }]}>
        <View style={{ flex: 1, gap: 4 }}><Text style={s.body}>{worker.machine}</Text><Text style={s.tiny}>{worker.harnesses.join(" · ")} · {worker.online ? "Online" : "Offline"}</Text></View>
        <Icon name={workerIds?.includes(worker.id) ? "check" : "plus"} color={workerIds?.includes(worker.id) ? colors.accent : colors.muted} size={18} />
      </Pressable>)}
      {!workers.length && <Note>No workers have been reported. You can save the project and connect a worker later.</Note>}
    </View>}
    <Text style={s.bodyMuted}>Worker and publisher readiness are checked after enrollment. Deployment is configured separately.</Text>
    {error && <Note tone="error">{error}</Note>}
    <Button title={initial ? "Save project" : "Add project"} icon={initial ? "check" : "plus"} onPress={save} busy={busy} disabled={!repository.trim()} />
  </>;
}
