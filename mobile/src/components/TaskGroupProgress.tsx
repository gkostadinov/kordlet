import React from "react";
import { Text, View } from "react-native";
import { router } from "expo-router";
import type { CreatedTask } from "../lib/types";
import { createdTaskLabel, taskGroupSummary } from "../lib/taskGroup";
import { ContextSection } from "./ContextSection";
import { Button, Note, Pill, s } from "./ui";

export function TaskGroupProgress({ tasks, onOpen }: { tasks: CreatedTask[]; onOpen: () => void }) {
  const summary = taskGroupSummary(tasks);
  return <ContextSection title="Task group" hint={`${summary.completed} of ${summary.total} completed${summary.attention ? ` · ${summary.attention} need attention` : ""}${summary.waiting ? ` · ${summary.waiting} waiting` : ""}`} onOpen={onOpen}
    preview={summary.primary ? <View style={{ gap: 6 }}><Text style={s.body}>{summary.primary.title}</Text><Text style={s.tiny}>{createdTaskLabel(summary.primary)}</Text>{summary.primary.summary && <Text numberOfLines={2} style={s.bodyMuted}>{summary.primary.summary}</Text>}</View> : <Text style={s.bodyMuted}>Recorded task results remain available here.</Text>}>
    <Text style={s.tiny}>These are the existing tasks from your approved plan. Asking here does not start or change their work.</Text>
    {tasks.map(task => <View key={task.id} style={[s.card, { padding: 12, gap: 9 }]}>
      <Text style={s.cardTitle}>{task.title}</Text><Pill status={task.status} label={createdTaskLabel(task)} />
      {task.summary && <Text selectable style={s.bodyMuted}>{task.summary}</Text>}
      {task.dependency_blocked_reason && <Note>{task.dependency_blocked_reason}</Note>}
      {!task.deleted_at && !task.restore_paused && task.recovery?.status !== "recovered" && task.recovery?.summary && <Note>{task.recovery.summary}</Note>}
      {!task.deleted_at && !task.restore_paused && task.ci_recovery?.status !== "recovered" && task.ci_recovery?.summary && <Note>{task.ci_recovery.summary}</Note>}
      {!!task.stages?.length && <View style={[s.row, { flexWrap: "wrap" }]}>{task.stages.map((stage, index) => <Text key={index} style={s.tiny}>{stage.stage} · {stage.status} · attempt {stage.attempt}</Text>)}</View>}
      <Button title="Task details" variant="quiet" disabled={task.status === "unavailable"} onPress={() => router.push({ pathname: "/card/[id]", params: { id: task.id } })} />
    </View>)}
  </ContextSection>;
}
