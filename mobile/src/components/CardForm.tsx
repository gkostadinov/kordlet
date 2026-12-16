import React, { useCallback, useState } from "react";
import {
  Pressable,
  ScrollView,
  Switch,
  Text,
  TextInput,
  View,
} from "react-native";
import { Button, Choice, colors, Icon, Loading, Note, s } from "./ui";
import { useSession } from "../lib/session";
import { useResource } from "../lib/useResource";
import type { BoardCard, CardDraft, Harness, Project, PublishMode, Worker } from "../lib/types";
import { advancedChanges, advancedDefaults, publishModes } from "../lib/ideas";

export function CardForm({
  project,
  projectName,
  workers,
  initial,
  defaults,
  busy,
  error,
  onSave,
  completionAction,
  startBlocked,
  projectSettings,
}: {
  project: string;
  projectName: string;
  workers: Worker[];
  initial?: BoardCard;
  defaults?: CardDraft;
  busy: boolean;
  error: string | null;
  onSave: (draft: CardDraft, lane?: "backlog" | "plan") => void;
  completionAction?: "verify" | "merge" | "deploy";
  startBlocked?: string;
  /** The project, for a new card's publish choices (docs/v2/ideas.md); its idea fields go only when changed. */
  projectSettings?: Pick<Project, "publication" | "completion_action" | "ci_autofix">;
}) {
  const { api } = useSession();
  const loader = useCallback(() => api!.branches(project), [api, project]);
  const branches = useResource(api ? loader : undefined, 30000);
  const seed = initial ?? defaults;
  const verificationOnly = (initial?.completion_action ?? completionAction) === "verify";
  const [title, setTitle] = useState(seed?.title ?? "");
  const [description, setDescription] = useState(seed?.description ?? "");
  const [harness, setHarness] = useState<Harness>(
    seed?.assignee?.harness ?? "codex",
  );
  const [worker, setWorker] = useState(seed?.assignee?.worker_id ?? "");
  const [assignmentExplicit, setAssignmentExplicit] = useState(initial?.assignment_explicit ?? false);
  const [target, setTarget] = useState(seed?.target_branch ?? "");
  const [autopilot, setAutopilot] = useState(seed?.autopilot ?? true);
  const [ciAutofix, setCiAutofix] = useState(seed?.ci_autofix ?? true);
  // A controller with ideas says so through the project's publication; without it the card form is as before.
  const ideaChoices = !initial && !!projectSettings?.publication && ["idea_branch", "auto_merge", "manual_merge", "verify"].includes(projectSettings.publication.mode);
  const [ideaDefaults] = useState(() => advancedDefaults(projectSettings));
  const [publishMode, setPublishMode] = useState<PublishMode>(ideaDefaults.publish_mode);
  const [prAutoMerge, setPrAutoMerge] = useState(ideaDefaults.pr_auto_merge);
  const [subagents, setSubagents] = useState(ideaDefaults.subagents);
  const [picker, setPicker] = useState<"machine" | "branch" | null>(null);
  const eligible = workers.filter(
    (item) =>
      item.projects.includes(project) && item.harnesses.includes(harness),
  );
  const draft = (): CardDraft => ({
    title: title.trim(),
    description: description.trim(),
    ...(assignmentExplicit ? { assignee: { harness, ...(worker ? { worker_id: worker } : {}) } } : {}),
    target_branch: target || null,
    autopilot,
    ci_autofix: ciAutofix,
    ...(ideaChoices ? advancedChanges(ideaDefaults, { publish_mode: publishMode, pr_auto_merge: prAutoMerge, subagents }) : {}),
  });
  const changeHarness = (value: Harness) => {
    setHarness(value);
    setWorker("");
    setAssignmentExplicit(true);
  };
  return (
    <View style={{ gap: 18 }}>
      <Text style={s.tiny}>{projectName}</Text>
      <View>
        <Text style={s.fieldLabel}>CARD TITLE</Text>
        <TextInput
          accessibilityLabel="Card title"
          value={title}
          onChangeText={setTitle}
          placeholder="What should the team work on?"
          placeholderTextColor={colors.muted}
          style={s.input}
          maxLength={240}
        />
      </View>
      <View>
        <Text style={s.fieldLabel}>OUTCOME AND REQUIREMENTS</Text>
        <TextInput
          accessibilityLabel="Card description and requirements"
          value={description}
          onChangeText={setDescription}
          placeholder="Describe the outcome, requirements and acceptance checks…"
          placeholderTextColor={colors.muted}
          style={[
            s.input,
            { minHeight: 125, textAlignVertical: "top", lineHeight: 22 },
          ]}
          multiline
          maxLength={20000}
        />
      </View>
      <View>
        <Text style={s.fieldLabel}>AGENT ASSIGNMENT</Text>
        <View style={s.row}>
          {!initial?.assignment_explicit && <Choice title="Swarm decides" selected={!assignmentExplicit} onPress={() => { setAssignmentExplicit(false); setWorker(""); }} />}
          <Choice
            title="Codex"
            selected={assignmentExplicit && harness === "codex"}
            onPress={() => changeHarness("codex")}
          />
          <Choice
            title="Claude"
            selected={assignmentExplicit && harness === "claude"}
            onPress={() => changeHarness("claude")}
          />
        </View>
      </View>
      <Pressable
        accessibilityRole="button"
        accessibilityState={{ expanded: picker === "machine" }}
        onPress={() => setPicker(picker === "machine" ? null : "machine")}
        style={s.spread}
      >
        <View style={{ flex: 1 }}>
          <Text style={s.fieldLabel}>MACHINE</Text>
          <Text style={s.body}>{worker || "Automatic routing"}</Text>
        </View>
        <Icon name="chevron" size={17} color={colors.muted} />
      </Pressable>
      {picker === "machine" && (
        <ScrollView
          nestedScrollEnabled
          style={{ maxHeight: 210 }}
          contentContainerStyle={{ gap: 8 }}
        >
          <Choice
            title="Automatic routing"
            subtitle="Use an available eligible machine"
            selected={!worker}
            onPress={() => {
              setWorker("");
              setPicker(null);
            }}
          />
          {eligible.map((item) => (
            <Choice
              key={item.id}
              title={item.machine}
              subtitle={`${item.id} · ${item.online ? "Online" : "Offline — work will wait"}`}
              selected={worker === item.id}
              onPress={() => {
                setWorker(item.id);
                setAssignmentExplicit(true);
                setPicker(null);
              }}
            />
          ))}
        </ScrollView>
      )}
      <Pressable
        accessibilityRole="button"
        accessibilityState={{ expanded: picker === "branch" }}
        onPress={() => setPicker(picker === "branch" ? null : "branch")}
        style={s.spread}
      >
        <View style={{ flex: 1 }}>
          <Text style={s.fieldLabel}>{verificationOnly ? "TARGET BRANCH · OPTIONAL" : "TARGET BRANCH"}</Text>
          <Text style={s.body}>{target || (verificationOnly ? "Not needed for verification" : "Choose before merging")}</Text>
        </View>
        <Icon name="chevron" size={17} color={colors.muted} />
      </Pressable>
      {picker === "branch" && (
        <View style={{ gap: 8 }}>
          {branches.loading && !branches.data ? (
            <Loading />
          ) : branches.data?.available ? (
            <ScrollView
              nestedScrollEnabled
              style={{ maxHeight: 220 }}
              contentContainerStyle={{ gap: 8 }}
            >
              <Choice
                title="Not selected yet"
                subtitle="The project’s completion policy decides whether a merge target is required"
                selected={!target}
                onPress={() => {
                  setTarget("");
                  setPicker(null);
                }}
              />
              {branches.data.branches.map((branch) => (
                <Choice
                  key={branch.name}
                  title={branch.name}
                  subtitle={
                    branch.protected ? "Protected branch" : "Repository branch"
                  }
                  selected={target === branch.name}
                  onPress={() => {
                    setTarget(branch.name);
                    setPicker(null);
                  }}
                />
              ))}
            </ScrollView>
          ) : (
            <View style={{ gap: 8 }}><Note>
              {branches.data?.reason ??
                branches.error ??
                "Repository branches are unavailable. Check the project’s repository connection."}
            </Note><Button title="Refresh branches" variant="quiet" onPress={() => { void branches.refresh(); }} busy={branches.loading} /></View>
          )}
        </View>
      )}
      {verificationOnly && <Text style={s.tiny}>This project verifies changes without merging or deploying.</Text>}
      <View style={s.spread}>
        <View style={{ flex: 1 }}>
          <Text style={s.body}>
            Agent mode: {autopilot ? "Auto" : "Manual"}
          </Text>
          <Text style={s.tiny}>
            {autopilot
              ? "Agents advance through every configured verification gate."
              : "Process only the current lane, then wait for your move."}
          </Text>
        </View>
        <Switch
          accessibilityLabel="Card autopilot"
          value={autopilot}
          onValueChange={setAutopilot}
          trackColor={{ true: colors.green }}
        />
      </View>
      {error && <Note tone="error">{error}</Note>}
      {ideaChoices && <View style={{ gap: 8 }}>
        <Text style={s.fieldLabel}>PUBLISH</Text>
        {publishModes.map(mode => <Choice key={mode.id} title={mode.title} subtitle={mode.id === "idea_branch" ? "A plan of one: its own branch and one pull request." : mode.note} selected={publishMode === mode.id} onPress={() => setPublishMode(mode.id)} />)}
        {publishMode === "idea_branch" && <View style={s.spread}><Text style={[s.body, { flex: 1 }]}>Auto-merge: Kordlet merges the pull request once its required checks pass</Text><Switch accessibilityLabel="Auto-merge the pull request" value={prAutoMerge} onValueChange={setPrAutoMerge} trackColor={{ true: colors.accent }} /></View>}
      </View>}
      {(!ideaChoices || publishMode !== "verify") && <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Automatically fix failed PR checks</Text><Text style={s.tiny}>Bounded code repair reuses the same verified task and PR.</Text></View><Switch accessibilityLabel="Automatically fix failed PR checks" value={ciAutofix} onValueChange={setCiAutofix} trackColor={{ true: colors.accent }} /></View>}
      {ideaChoices && <View style={s.spread}><View style={{ flex: 1 }}><Text style={s.body}>Use subagents</Text><Text style={s.tiny}>Each step may split work across its agent’s own subagents.</Text></View><Switch accessibilityLabel="Use subagents" value={subagents} onValueChange={setSubagents} trackColor={{ true: colors.accent }} /></View>}
      {!initial && startBlocked && <Note>{startBlocked}</Note>}
      {initial ? (
        <Button
          title="Save card changes"
          busy={busy}
          disabled={!title.trim()}
          icon="check"
          onPress={() => onSave(draft())}
        />
      ) : (
        <>
          <Button
            title={autopilot ? "Start swarm" : "Plan this lane"}
            busy={busy}
            disabled={!title.trim() || !!startBlocked}
            icon="arrow"
            onPress={() => onSave(draft(), autopilot ? "backlog" : "plan")}
          />
          <Button
            title="Add to To do"
            variant="secondary"
            busy={busy}
            disabled={!title.trim()}
            onPress={() => onSave({ ...draft(), autopilot: false }, "backlog")}
          />
        </>
      )}
      <Text style={s.tiny}>
        Plan prepares the work. Implement runs it. Tests and independent review
        precede the project’s configured completion action; the controller enforces every transition.
      </Text>
    </View>
  );
}
