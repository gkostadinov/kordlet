import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Keyboard,
  Pressable,
  RefreshControl,
  ScrollView,
  Switch,
  Text,
  TextInput,
  View,
} from "react-native";
import { router } from "expo-router";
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
} from "../../components/ui";
import { Sheet } from "../../components/Sheet";
import { CardForm } from "../../components/CardForm";
import { advancedChanges, advancedDefaults, cardIdeaLabel, publishModes, type AdvancedChoices } from "../../lib/ideas";
import { ProjectForm } from "../../components/ProjectForm";
import { ExternalSession } from "../../components/ExternalSession";
import { HistorySession } from "../../components/HistorySession";
import { RetryAction } from "../../components/RetryAction";
import { RecoveryStatus } from "../../components/RecoveryStatus";
import { visibleRecovery } from "../../lib/recovery";
import { CIRecoveryStatus } from "../../components/CIRecoveryStatus";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { usePagedBoard } from "../../lib/usePagedBoard";
import { errorMessage } from "../../lib/security";
import { activityLabel, cardDestination, completionLabel, laneDescriptions, laneNames } from "../../lib/board";
import { relativeTime } from "../../lib/format";
import { quickDraft, repositoryDefault } from "../../lib/evidence";
import { draftLabel, draftRequests } from "../../lib/brainstorm";
import type { CardDraft, Harness, Lane, Project, ProjectDraft } from "../../lib/types";

type BoardView = Lane | "all" | "brainstorm";
const viewTitle = (view: BoardView) => view === "brainstorm" ? "Brainstorming" : view === "all" ? "All" : laneNames[view];

export default function BoardScreen() {
  const { api, preferences, remember } = useSession();
  const snapshot = useResource(api?.snapshot);
  const catalog = useResource(api?.projects, 15000);
  const [addedProject, setAddedProject] = useState<Project | null>(null);
  const allProjects = useMemo(() => [...new Map([
    ...(snapshot.data?.projects ?? []), ...(addedProject ? [addedProject] : []), ...(catalog.data?.projects ?? []),
  ].map((item) => [item.id, item])).values()], [snapshot.data?.projects, catalog.data?.projects, addedProject]);
  const [project, setProject] = useState("");
  const selected =
    allProjects.find(
      (item) => item.id === (project || preferences.project),
    ) ?? allProjects[0];
  const selectedId = selected?.id;
  // docs/v2/ideas.md: a controller with ideas says so through the project's publication.
  const brainstormIdeaChoices = !!selected?.publication && ["idea_branch", "auto_merge", "manual_merge", "verify"].includes(selected.publication.mode);
  const setupRequired = !!selected?.history_only || !!selected?.catalog || (!!selected?.managed && selected.readiness?.status !== "ready");
  const branchLoader = useCallback(() => api!.branches(selectedId!), [api, selectedId]);
  const branches = useResource(api && selected ? branchLoader : undefined, 30000);
  const [lane, setLane] = useState<BoardView>("all");
  const [brainstorming, setBrainstorming] = useState(false), [brainstormIdea, setBrainstormIdea] = useState("");
  const [brainstormBrain, setBrainstormBrain] = useState<Harness>("codex");
  const [brainstormAdvanced, setBrainstormAdvanced] = useState<AdvancedChoices>(() => advancedDefaults());
  const [brainstormAdvancedOpen, setBrainstormAdvancedOpen] = useState(false);
  const [brainstormBusy, setBrainstormBusy] = useState(false), [brainstormError, setBrainstormError] = useState<string | null>(null);
  const brainstormSending = useRef(false);
  const [task, setTask] = useState("");
  const [quickCi, setQuickCi] = useState(true);
  const [boardQuery, setBoardQuery] = useState({ project: "", text: "" });
  const [renderLimit, setRenderLimit] = useState({ scope: "", count: 10 });
  const search = boardQuery.project === selectedId ? boardQuery.text : "";
  const setSearch = (text: string) => { setBoardQuery({ project: selectedId || "", text: text.slice(0, 200) }); if (text.trim()) setLane("all"); };
  const [searchApplied, setSearchApplied] = useState({ project: "", text: "" });
  const appliedQuery = searchApplied.project === selectedId ? searchApplied.text : "";
  useEffect(() => {
    const timer = setTimeout(() => setSearchApplied({ project: selectedId || "", text: search.trim() }), 250);
    return () => clearTimeout(timer);
  }, [selectedId, search]);
  const [historyView, setHistoryView] = useState({ project: "", open: false });
  const historyOpen = historyView.project === selectedId && historyView.open;
  const board = usePagedBoard(api, selectedId, appliedQuery, historyOpen);
  const searching = search.trim() !== appliedQuery;
  const [projectPicker, setProjectPicker] = useState(false);
  const [addingProject, setAddingProject] = useState(false);
  const [editingProject, setEditingProject] = useState<Project | null>(null);
  const [projectBusy, setProjectBusy] = useState(false);
  const [projectError, setProjectError] = useState<string | null>(null);
  const projectSubmission = useRef<{ fingerprint: string; key: string; draft: ProjectDraft } | null>(null);
  const projectSaving = useRef(false);
  const [creating, setCreating] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const creatingRef = useRef(false);
  const submission = useRef<{ fingerprint: string; key: string } | null>(null);
  const quickSubmission = useRef<{ signature: string; draft: CardDraft } | null>(null);
  const quickInput = useRef<React.ElementRef<typeof TextInput>>(null);
  const defaults = preferences.projects?.[selectedId ?? ""];
  const defaultTarget = defaults?.target_branch ?? repositoryDefault(branches.data);
  const cards = searching ? [] : board.data?.cards ?? [];
  const visible = cards.filter((card) => lane === "all" || card.lane === lane);
  const draftCards = (searching ? [] : board.data?.brainstorms ?? []).filter(draft => draft.project === selectedId && (!appliedQuery || draft.title.toLocaleLowerCase().includes(appliedQuery.toLocaleLowerCase())));
  const visibleDrafts = lane === "all" || lane === "brainstorm" ? draftCards : [];
  const renderScope = JSON.stringify([selectedId, lane, search, historyOpen]);
  const shownCount = renderLimit.scope === renderScope ? renderLimit.count : lane === "done" && !historyOpen && !search ? 3 : 10;
  const total = Math.max(board.data?.total ?? 0, board.data?.cards.length ?? 0);
  async function startBrainstorm() {
    if (!api || !selected || !brainstormIdea.trim() || brainstormSending.current) return;
    brainstormSending.current = true; setBrainstormBusy(true); setBrainstormError(null);
    const idea = brainstormIdea.trim(), brain = brainstormBrain;
    try {
      const settings = brainstormIdeaChoices ? advancedChanges(advancedDefaults(selected), brainstormAdvanced) : {};
      const draft = await draftRequests.request(api, "create", selected.id, { idea, brain, ...settings }, Crypto.randomUUID, key => api.createBrainstorm(selected.id, idea, brain, key, settings));
      setBrainstorming(false); setTask(current => current.trim() === idea ? "" : current);
      void board.refresh(); router.push({ pathname: "/brainstorm/[id]", params: { id: draft.id } });
    } catch (failure) { setBrainstormError(errorMessage(failure)); }
    finally { brainstormSending.current = false; setBrainstormBusy(false); }
  }
  function addProject() {
    setProjectPicker(false); setEditingProject(null); setProjectError(null); setAddingProject(true);
  }
  function editProject() {
    if (!selected?.managed) return;
    setProjectPicker(false); setEditingProject(selected); setProjectError(null); setAddingProject(true);
  }
  async function saveProject(draft: ProjectDraft) {
    if (!api || projectSaving.current) return;
    projectSaving.current = true; setProjectBusy(true); setProjectError(null);
    try {
      const fingerprint = JSON.stringify([editingProject?.id, draft]);
      if (projectSubmission.current?.fingerprint !== fingerprint) projectSubmission.current = { fingerprint, key: Crypto.randomUUID(), draft };
      const { github_repo: _repository, ...updates } = projectSubmission.current.draft;
      const result = editingProject
        ? await api.updateProject(editingProject.id, updates, projectSubmission.current.key)
        : await api.createProject(projectSubmission.current.draft, projectSubmission.current.key);
      projectSubmission.current = null;
      setBoardQuery({project:result.project.id,text:""}); setHistoryView({project:result.project.id,open:false}); setAddedProject(result.project); setProject(result.project.id); setAddingProject(false);
      setLane("all");
      void remember({ project: result.project.id }).catch(() => setError("Project added. This device could not remember the selection."));
      void snapshot.refresh(); void catalog.refresh();
    } catch (cause) { setProjectError(errorMessage(cause)); }
    finally { projectSaving.current = false; setProjectBusy(false); }
  }
  async function create(
    draft: CardDraft,
    initialLane: "backlog" | "plan" = "backlog",
  ) {
    if (!api || !selected || creatingRef.current) return;
    if (setupRequired && (draft.autopilot !== false || initialLane === "plan")) {
      setError(selected.readiness?.message || "Finish project setup before starting work.");
      return;
    }
    creatingRef.current = true;
    setBusy(true);
    setError(null);
    try {
      const fingerprint = JSON.stringify([selected.id, draft, initialLane]);
      if (submission.current?.fingerprint !== fingerprint)
        submission.current = { fingerprint, key: Crypto.randomUUID() };
      const card = await api.createCard(
        selected.id,
        draft,
        initialLane,
        submission.current.key,
      );
      submission.current = null;
      quickSubmission.current = null;
      setQuickCi(selected.ci_autofix ?? true);
      await remember({
        project: selected.id,
        harness: card.assignee.harness,
        projects: {
          ...preferences.projects,
          [selected.id]: {
            harness: card.assignee.harness,
            target_branch: draft.target_branch,
          },
        },
      });
      setCreating(false);
      setTask("");
      setLane("all");
      Keyboard.dismiss();
      void board.refresh();
      router.push(cardDestination(card));
    } catch (failure) {
      setError(errorMessage(failure));
      void board.refresh();
    } finally {
      creatingRef.current = false;
      setBusy(false);
    }
  }
  function quickStart(manual = false) {
    if (!selected || !task.trim() || (!manual && setupRequired)) return;
    const signature = JSON.stringify([selected.id, task.trim(), manual, quickCi]);
    if (quickSubmission.current?.signature !== signature) quickSubmission.current = {
      signature,
      draft: { ...quickDraft(task, defaultTarget), autopilot: !manual, ci_autofix: quickCi },
    };
    void create(quickSubmission.current.draft, "backlog");
  }
  const advancedInitial = selected
    ? {
        title: task.trim().split(/\r?\n/)[0].slice(0, 180),
        description: task,
        assignee: {
          harness: defaults?.harness ?? selected.planner_harness ?? "codex",
        },
        target_branch: defaultTarget ?? null,
        autopilot: true,
        ci_autofix: quickCi,
      }
    : undefined;
  return (
    <Screen
      title="Kordlet"
      subtitle="Your team’s agent workspace"
      refreshControl={
        <RefreshControl
          refreshing={board.loading && !!board.data}
          onRefresh={() => {
            void board.refresh();
            void snapshot.refresh();
            void catalog.refresh();
          }}
          tintColor={colors.accent}
        />
      }
    >
      <View style={s.spread}>
        <View style={{ flex: 1 }}>
          <Text
            style={[
              s.cardTitle,
              { fontSize: 28, lineHeight: 33, letterSpacing: -1 },
            ]}
          >
            Your team’s work.
          </Text>
          <Text style={[s.tiny, { marginTop: 5 }]}>
            One task. Your agents take it from here.
          </Text>
        </View>
        <Pressable
          accessibilityRole="button"
          accessibilityLabel="New task"
          onPress={() => quickInput.current?.focus()}
          style={s.iconButton}
        >
          <Icon name="plus" color={colors.accent} />
        </Pressable>
      </View>
      <Button title="Brainstorm first" icon="spark" variant="quiet" disabled={!selected} onPress={() => { setBrainstormIdea(task); setBrainstormBrain(selected?.planner_harness ?? "codex"); setBrainstormAdvanced(advancedDefaults(selected)); setBrainstormAdvancedOpen(false); setBrainstormError(null); setBrainstorming(true); }} />
      <Pressable
        accessibilityRole="button"
        accessibilityLabel={`Project: ${selected?.name ?? "Choose a project"}`}
        onPress={() => setProjectPicker(true)}
        style={[
          s.spread,
          {
            backgroundColor: colors.surface,
            borderWidth: 1,
            borderColor: colors.line,
            padding: 13,
            borderRadius: 10,
          },
        ]}
      >
        <View>
          <Text style={s.label}>PROJECT</Text>
          <Text style={[s.body, { marginTop: 3, fontWeight: "500" }]}>
            {selected?.name ?? "Choose a project"}
          </Text>
        </View>
        <Icon name="chevron" size={17} color={colors.muted} />
      </Pressable>
      {selected?.publication?.status === "needs_worker" && selected.publication.reason && <Note>{selected.publication.reason}</Note>}
      {selected?.readiness && !["ready", "fixture"].includes(selected.readiness.status) && (
        <View style={{ gap: 8 }}><Note>{selected.readiness.message}</Note>
          {selected.managed && <Button title="Project setup" variant="quiet" onPress={editProject} />}
          {selected.history_only && <Button title="Connect repository" variant="quiet" onPress={addProject} />}
        </View>
      )}
      {snapshot.data?.history && <Text style={s.tiny}>{snapshot.data.history.scanning ? "Importing session history… · " : ""}{snapshot.data.history.last_success_at ? `History last imported ${relativeTime(snapshot.data.history.last_success_at)}` : "History has not been imported yet"}{snapshot.data.history.availability === "unavailable" ? " · Import unavailable" : ""}. Pull to refresh reads the controller’s latest records.</Text>}
      <View style={[s.card, { padding: 15, gap: 11 }]}>
        <TextInput
          ref={quickInput}
          accessibilityLabel="Give your team a task"
          value={task}
          onChangeText={setTask}
          placeholder="Give your team a task…"
          placeholderTextColor={colors.muted}
          multiline
          returnKeyType="send"
          submitBehavior="submit"
          onSubmitEditing={() => quickStart()}
          maxLength={20000}
          style={{
            color: colors.ink,
            fontSize: 16,
            lineHeight: 24,
            minHeight: 66,
            maxHeight: 150,
            textAlignVertical: "top",
          }}
        />
        <View style={s.spread}>
          <Button
            title="Add to To do"
            variant="secondary"
            disabled={!task.trim() || !selected || busy}
            onPress={() => quickStart(true)}
            style={{
              minHeight: 44,
              paddingVertical: 10,
              paddingHorizontal: 11,
            }}
          />
          <Button
            title="Start swarm"
            icon="arrow"
            busy={busy}
            disabled={!task.trim() || !selected || setupRequired}
            onPress={() => quickStart()}
            style={{
              minHeight: 44,
              paddingVertical: 10,
              paddingHorizontal: 12,
            }}
          />
        </View>
        <View style={s.spread}>
          <Text style={s.tiny}>
            Auto starts now · To do keeps a manual card
          </Text>
          <Pressable
            accessibilityRole="button"
            accessibilityLabel="Advanced task options"
            onPress={() => {
              setError(null);
              setCreating(true);
            }}
            style={{
              minHeight: 44,
              minWidth: 44,
              alignItems: "center",
              justifyContent: "center",
            }}
          >
            <Icon name="settings" size={17} color={colors.muted} />
          </Pressable>
        </View>
        <View style={s.spread}><Text style={[s.tiny, { flex: 1 }]}>Automatically fix failed PR checks</Text><Switch accessibilityLabel="Automatically fix failed PR checks" value={quickCi} onValueChange={setQuickCi} trackColor={{ true: colors.accent }} /></View>
      </View>
      {error && !creating && <Note tone="error">{error}</Note>}
      {selected && <Button title="Trash" variant="quiet" onPress={() => router.push({ pathname: "/trash", params: { project: selected.id } })} />}
      <View style={s.row}><TextInput
        accessibilityLabel="Search board cards"
        value={search}
        onChangeText={setSearch}
        placeholder="Search cards and sessions"
        placeholderTextColor={colors.muted}
        style={[s.input, { flex: 1, minWidth: 0, minHeight: 44, fontSize: 14 }]}
        clearButtonMode="while-editing"
        autoCorrect={false}
        maxLength={200}
      />{!!search && <Pressable accessibilityRole="button" accessibilityLabel="Clear board search" onPress={() => setSearch("")} style={{minWidth:44,minHeight:44,justifyContent:"center",paddingHorizontal:8}}><Text style={s.body}>Clear</Text></Pressable>}</View>
      <Text style={s.bodyMuted}>{searching || (search && board.loading && !board.data) ? "Searching project metadata…" : search ? `${total} matching cards · ${cards.length} loaded` : historyOpen ? `${cards.length} of ${total} cards loaded` : `${cards.length} current cards · ${board.data?.history_total ?? 0} completed sessions collapsed`}. Search covers this project’s card metadata.</Text>
      {!historyOpen && !search && !!board.data?.history_total && <Button title={`Browse completed sessions (${board.data.history_total})`} variant="quiet" onPress={() => { setHistoryView({ project: selectedId || "", open: true }); setLane("done"); }} />}
      {historyOpen && <Button title="Collapse completed sessions" variant="quiet" onPress={() => { setHistoryView({ project: selectedId || "", open: false }); setSearch(""); }} />}
      {(historyOpen || !!search) && !searching && board.data?.next_cursor != null && <Button title={board.loadingMore ? "Loading sessions…" : "Load 10 older sessions"} variant="quiet" disabled={board.loadingMore} onPress={() => void board.loadMore()} />}
      {board.pageError && <Note tone="error">{board.pageError} Loaded cards are still available. Try loading older sessions again.</Note>}
      <ScrollView
        horizontal
        showsHorizontalScrollIndicator={false}
        contentContainerStyle={{ gap: 8, paddingVertical: 4 }}
      >
        {(["all", "brainstorm", ...(board.data?.lanes ?? [])] as BoardView[]).map(
          (item) => (
            <Pressable
              key={item}
              accessibilityRole="tab"
              accessibilityState={{ selected: item === lane }}
              onPress={() => setLane(item)}
              style={{
                minHeight: 44,
                paddingHorizontal: 14,
                paddingVertical: 12,
                borderRadius: 9,
                backgroundColor: item === lane ? colors.dark : colors.soft,
                flexDirection: "row",
                gap: 8,
                alignItems: "center",
              }}
            >
              <Text
                style={{
                  color: item === lane ? colors.surface : colors.muted,
                  fontSize: 12,
                  fontWeight: "600",
                }}
              >
                {viewTitle(item)}
              </Text>
              <Text
                style={{
                  color: item === lane ? colors.soft : colors.muted,
                  fontSize: 10,
                }}
              >
                {
                  item === "brainstorm" ? draftCards.length : cards.filter((card) => item === "all" || card.lane === item).length + (item === "all" ? draftCards.length : 0)
                }
              </Text>
            </Pressable>
          ),
        )}
      </ScrollView>
      {snapshot.data?.paused && (
        <Note>
          New jobs are paused. Existing work can finish; the board still records
          your changes.
        </Note>
      )}
      {(board.error || snapshot.error) && (
        <Note tone="error">{board.error ?? snapshot.error}</Note>
      )}
      <View style={s.spread}>
        <Text style={s.label}>
          {lane === "all" ? "ALL WORK" : viewTitle(lane).toUpperCase()} ·{" "}
          {visible.length + visibleDrafts.length} of {(board.data?.cards.length ?? 0) + draftCards.length}
        </Text>
        <Text style={s.tiny}>
          {relativeTime(board.updatedAt ? board.updatedAt / 1000 : null)}
        </Text>
      </View>
      <Text style={s.bodyMuted}>
        {lane === "all"
          ? "From idea to verified completion, with every step recorded."
          : lane === "brainstorm" ? "Clarify and edit a plan with one main brain before creating To do cards." : laneDescriptions[lane]}
      </Text>
      {searching || (!board.data && board.loading) ? (
        <Loading />
      ) : !selected ? (
        <View style={{ gap: 12 }}><Empty
          title="Add your first project"
          text="Connect a GitHub repository, then give your agents a task."
          icon="runs"
        /><Button title="Add project" icon="plus" onPress={addProject} /></View>
      ) : visible.length || visibleDrafts.length ? (<>
        {visibleDrafts.map(draft => <Pressable key={draft.id} accessibilityRole="button" accessibilityLabel={`${draft.title}. Brainstorming`} onPress={() => router.push({ pathname: "/brainstorm/[id]", params: { id: draft.id } })} style={[s.card, { gap: 10 }]}>
          <View style={s.spread}><Pill status={draft.status === "thinking" ? "running" : draft.status === "blocked" ? "blocked" : "idle"} label={draftLabel(draft)} /><Icon name="spark" color={colors.accent} size={18} /></View>
          <Text style={s.cardTitle}>{draft.title}</Text>
          <Text style={s.tiny}>Brainstorming · {draft.brain_harness === "claude" ? "Claude" : "Codex"} · No implementation</Text>
        </Pressable>)}
        {visible.slice(0, shownCount).map((card) => (
          <Pressable
            key={card.id}
            accessibilityRole="button"
            accessibilityLabel={`${card.title}. ${laneNames[card.lane]}`}
            onPress={() =>
              router.push(cardDestination(card))
            }
            style={({ pressed }) => [s.card, { gap: 12 }, pressed && s.pressed]}
          >
            <View style={s.spread}>
              <Pill status={card.status} label={completionLabel(card) ?? activityLabel(card)} />
              <Icon name="chevron" size={16} color={colors.muted} />
            </View>
            <Text style={[s.cardTitle, { fontSize: 18 }]}>{card.title}</Text>
            {card.status === "waiting_dependencies" && <Text style={s.bodyMuted}>{card.dependency_blocked_reason || card.transition_blocked?.plan || "A prerequisite card must finish before this card can start."}</Text>}
            {!!card.description && card.origin?.source !== "session_history" && (
              <Text style={s.bodyMuted} numberOfLines={2}>
                {card.description}
              </Text>
            )}
            <View style={s.divider} />
            {card.origin?.source === "session_history" ? <HistorySession origin={card.origin} compact /> : card.managed_externally ? <ExternalSession card={card} compact /> : <View style={s.spread}>
              <View style={s.row}>
                <View
                  style={{
                    width: 24,
                    height: 24,
                    borderRadius: 8,
                    backgroundColor: colors.accentSoft,
                    alignItems: "center",
                    justifyContent: "center",
                  }}
                >
                  <Text
                    style={{
                      color: colors.accent,
                      fontSize: 11,
                      fontWeight: "700",
                    }}
                  >
                    {card.assignee.harness === "claude" ? "C" : "O"}
                  </Text>
                </View>
                <Text style={s.tiny}>
                  {card.assignee.harness === "claude" ? "Claude" : "Codex"}
                  {card.autopilot ? " · Auto" : " · Manual"}
                </Text>
              </View>
              <Text style={[s.tiny, { maxWidth: "55%" }]} numberOfLines={1}>
                {laneNames[card.lane]} ·{" "}
                {card.idea_id ? `Idea ${cardIdeaLabel({ idea_id: card.idea_id, idea: card.idea ?? { branch: card.target_branch ?? undefined } })}` : card.completion_action === "verify" ? "Verification only" : card.target_branch ?? "Target pending"}
              </Text>
            </View>}
            {!card.managed_externally && <RecoveryStatus recovery={visibleRecovery(card)} runId={card.run_id} refresh={board.refresh} compact />}
            {!card.managed_externally && !card.deleted_at && !card.restore_paused && <CIRecoveryStatus recovery={card.ci_recovery} runId={card.run_id} compact />}
            <RetryAction recovery={card.recovery} runId={card.run_id} retry={['failed','blocked'].includes(card.status) ? card.retry : undefined} refresh={board.refresh} />
          </Pressable>
        ))}
      </>) : (
        <Empty
          title={
            search
              ? "No matching cards"
              : lane === "done" && !historyOpen && !!board.data?.history_total ? "Completed sessions are collapsed" : lane === "all"
                ? "Your next task starts here"
                : `Nothing in ${viewTitle(lane)}`
          }
          text={
            search
              ? "Try a title, provider, machine or session ID, or clear the search."
              : lane === "done" && !historyOpen && !!board.data?.history_total ? "Browse completed sessions above, or search this project’s metadata." : lane === "backlog" || lane === "all"
                ? "Give the team a task above, or use Options for manual control."
                : lane === "brainstorm" ? "Use Brainstorm first to clarify an idea with one main brain." : "Cards appear here when their recorded workflow reaches this lane."
          }
          icon="runs"
        />
      )}
      {visible.length > shownCount && <Button title={`Show ${Math.min(10, visible.length - shownCount)} more cards (${shownCount} of ${visible.length} shown)`} variant="quiet" onPress={() => setRenderLimit({ scope: renderScope, count: shownCount + 10 })} />}
      <Sheet
        visible={projectPicker}
        title="Choose a project"
        onClose={() => setProjectPicker(false)}
      >
        {allProjects.map((item) => (
          <Choice
            key={item.id}
            title={item.name}
            selected={selected?.id === item.id}
            onPress={() => {
              setProject(item.id);
              setBoardQuery({project:item.id,text:""});
              setHistoryView({project:item.id,open:false});
              void remember({ project: item.id });
              setProjectPicker(false);
            }}
          />
        ))}
        {selected?.managed && <Button title="Edit current project" icon="settings" variant="quiet" onPress={editProject} />}
        {selected?.history_only && <Note>History is ready for this project. Connect its repository and verification checks before starting new work. Saved To do cards do not start agents.</Note>}
        <Button title="Add project" icon="plus" variant="secondary" onPress={addProject} />
      </Sheet>
      <Sheet visible={addingProject} title={editingProject ? "Edit project" : "Add project"} onClose={() => { if (!projectBusy) setAddingProject(false); }}>
        {addingProject && <ProjectForm initial={editingProject ?? undefined} workers={snapshot.data?.workers ?? []} busy={projectBusy} error={projectError} onSave={(draft) => { void saveProject(draft); }} />}
      </Sheet>
      <Sheet visible={brainstorming} title="Brainstorm first" onClose={() => { if (!brainstormBusy) setBrainstorming(false); }}>
        <Text style={s.bodyMuted}>Choose one main brain to clarify this idea. Implementation stays paused until you add an approved plan to To do.</Text>
        <TextInput accessibilityLabel="Brainstorm idea" value={brainstormIdea} onChangeText={setBrainstormIdea} multiline maxLength={12000} editable={!brainstormBusy} placeholder="What would you like to explore?" placeholderTextColor={colors.muted} style={[s.input, { minHeight: 120, textAlignVertical: "top" }]} />
        {(selected?.allowed_harnesses ?? ["codex", "claude"]).map(brain => <Choice key={brain} title={brain === "claude" ? "Claude" : "Codex"} selected={brainstormBrain === brain} onPress={() => { if (!brainstormBusy) setBrainstormBrain(brain); }} />)}
        {brainstormIdeaChoices && <>
          <Button title={brainstormAdvancedOpen ? "Hide advanced" : `Advanced · ${publishModes.find(mode => mode.id === brainstormAdvanced.publish_mode)?.title ?? ""}`} variant="quiet" onPress={() => setBrainstormAdvancedOpen(open => !open)} />
          {brainstormAdvancedOpen && <>
            {publishModes.map(mode => <Choice key={mode.id} title={mode.title} subtitle={mode.note} selected={brainstormAdvanced.publish_mode === mode.id} onPress={() => { if (!brainstormBusy) setBrainstormAdvanced(current => ({ ...current, publish_mode: mode.id })); }} />)}
            {brainstormAdvanced.publish_mode === "idea_branch" && <View style={s.spread}><Text style={[s.body, { flex: 1 }]}>Auto-merge the plan’s pull request</Text><Switch accessibilityLabel="Auto-merge the plan's pull request" value={brainstormAdvanced.pr_auto_merge} disabled={brainstormBusy} onValueChange={value => setBrainstormAdvanced(current => ({ ...current, pr_auto_merge: value }))} trackColor={{ true: colors.accent }} /></View>}
            <View style={s.spread}><Text style={[s.body, { flex: 1 }]}>Use subagents</Text><Switch accessibilityLabel="Use subagents" value={brainstormAdvanced.subagents} disabled={brainstormBusy} onValueChange={value => setBrainstormAdvanced(current => ({ ...current, subagents: value }))} trackColor={{ true: colors.accent }} /></View>
          </>}
        </>}
        {brainstormError && <Note tone="error">{brainstormError}</Note>}
        <Button title="Start brainstorming" icon="spark" busy={brainstormBusy} disabled={!brainstormIdea.trim()} onPress={() => void startBrainstorm()} />
      </Sheet>
      <Sheet
        visible={creating}
        title="Task options"
        onClose={() => {
          if (!busy) setCreating(false);
        }}
      >
        {creating && selected && (
          <CardForm
            project={selected.id}
            projectName={selected.name}
            completionAction={selected.completion_action}
            projectSettings={selected}
            startBlocked={setupRequired ? selected.readiness?.message || "Finish project setup before starting work." : undefined}
            workers={snapshot.data?.workers ?? []}
            defaults={advancedInitial}
            busy={busy}
            error={error}
            onSave={(draft, initialLane) => {
              void create(draft, initialLane);
            }}
          />
        )}
      </Sheet>
    </Screen>
  );
}
