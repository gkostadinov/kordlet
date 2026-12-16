import React, { useRef, useState } from "react";
import { Pressable, Text, TextInput, View } from "react-native";
import type { BrainstormDraft, PlanningPlan, PlanningTask } from "../lib/types";
import { draftEdits, draftMessageRevision, editDraftMessage, editDraftPlan, setDraftAttachments, validateEditablePlan } from "../lib/brainstorm";
import { attachmentsAvailable, attachmentsUploading, attachmentSummary, MAX_ATTACHMENTS, pickAttachments, PICKER_MISSING_MESSAGE, readyAttachmentIds, uploadAttachment } from "../lib/attachments.ts";
import type { AttachmentApi, PendingAttachment, PickedFile } from "../lib/attachments.ts";
import { errorMessage } from "../lib/security";
import { PendingAttachmentList } from "./Attachments";
import { Button, Choice, colors, Icon, Note, s } from "./ui";

let attachmentCounter = 0;
export function BrainstormAnswers({ scope, draft, busy, sending = false, transportBusy = false, section = "all", questionOnly = false, attachApi, onInteract, send }: { scope: object; draft: BrainstormDraft; busy: boolean; sending?: boolean; transportBusy?: boolean; section?: "all" | "questions" | "composer"; questionOnly?: boolean; attachApi?: AttachmentApi; onInteract?: () => void; send: (text: string, answers: Record<string, string | string[]>, revision: number, attachments: string[]) => void }) {
  const local = draftEdits(scope, draft.id);
  const [, redraw] = useState(0);
  const items = local.attachments ?? [], uploads = useRef(new Map<string, AbortController>());
  const [attachNotice, setAttachNotice] = useState<string | null>(null), [picking, setPicking] = useState(false);
  const canAttach = !!attachApi && section === "composer" && !questionOnly;
  const pickerPresent = canAttach && attachmentsAvailable();
  const patch = (key: string, change: Partial<PendingAttachment>) => setDraftAttachments(scope, draft.id, list => list.map(item => item.key === key ? { ...item, ...change } : item));
  function upload(key: string, file: PickedFile) {
    if (!attachApi) return;
    const abort = new AbortController(); uploads.current.set(key, abort);
    patch(key, { status: "uploading", progress: 0, error: undefined });
    uploadAttachment(attachApi, draft.id, file, progress => patch(key, { progress }), { signal: abort.signal })
      .then(receipt => patch(key, { status: "ready", progress: 1, receipt, size: receipt.size, name: receipt.name }), failure => patch(key, { status: "error", error: errorMessage(failure) }))
      .finally(() => { uploads.current.delete(key); });
  }
  async function attach() {
    setAttachNotice(null); setPicking(true);
    try {
      const { files, rejected } = await pickAttachments(items.length);
      if (rejected.length) setAttachNotice(rejected.join("\n"));
      const added = files.map(file => ({ key: `attachment-${Date.now()}-${++attachmentCounter}`, file }));
      setDraftAttachments(scope, draft.id, list => [...list, ...added.map(({ key, file }): PendingAttachment => ({ key, name: file.name, type: file.type, size: file.size, uri: file.uri, status: "uploading", progress: 0 }))]);
      for (const { key, file } of added) upload(key, file);
    } catch (failure) { setAttachNotice(errorMessage(failure)); } finally { setPicking(false); }
  }
  const remove = (key: string) => { uploads.current.get(key)?.abort(); setDraftAttachments(scope, draft.id, list => list.filter(item => item.key !== key)); };
  const retry = (key: string) => { const item = items.find(entry => entry.key === key); if (item?.uri) upload(key, { uri: item.uri, name: item.name, type: item.type, size: item.size }); };
  const attachmentBlocked = attachmentsUploading(items) || items.some(item => item.status === "error");
  const text = local.message?.text ?? "", answers = questionOnly ? {} : local.message?.answers ?? draft.answers;
  function change(nextText: string, nextAnswers: Record<string, string | string[]>, nextMessage = false) {
    editDraftMessage(scope, draft.id, draft.revision, nextText, nextAnswers, nextMessage); redraw(value => value + 1);
  }
  const [showAnswered, setShowAnswered] = useState(false);
  const hasAnswer = (id: string) => Array.isArray(draft.answers[id]) ? !!draft.answers[id].length : !!draft.answers[id]?.trim();
  const answered = draft.questions.filter(question => hasAnswer(question.id)).length;
  return <View style={{ gap: section === "composer" ? 7 : 16 }}>
    {section !== "composer" && <>
    {!!answered && <Button title={showAnswered ? "Hide answered questions" : `Edit answered questions (${answered})`} variant="quiet" onPress={() => { onInteract?.(); setShowAnswered(value => !value); }} />}
    {draft.questions.filter(question => showAnswered || !hasAnswer(question.id)).map(question => <View key={question.id} style={[s.card, { gap: 10 }]}>
      <Text style={s.cardTitle}>{question.prompt}</Text>
      <Text style={s.tiny}>{hasAnswer(question.id) ? "Answered · change if needed" : question.required ? "Required before adding to To do" : "Optional"}</Text>
      {question.type === "text" ? <TextInput accessibilityLabel={question.prompt} value={typeof answers[question.id] === "string" ? answers[question.id] as string : ""} onFocus={onInteract} onChangeText={value => change(text, { ...answers, [question.id]: value })} multiline maxLength={4000} editable={!busy} placeholder="Your answer…" placeholderTextColor={colors.muted} style={[s.input, { minHeight: 80, textAlignVertical: "top" }]} /> : question.options.map(option => {
        const value = answers[question.id];
        const selected = question.type === "multi_choice" ? Array.isArray(value) && value.includes(option.id) : value === option.id;
        const choose = () => {
          if (busy) return;
          onInteract?.();
          change(text, { ...answers, [question.id]: question.type === "multi_choice" ? selected ? (Array.isArray(value) ? value : []).filter(id => id !== option.id) : [...(Array.isArray(value) ? value : []), option.id] : option.id });
        };
        return question.type === "single_choice" ? <View key={option.id}><Choice title={option.label} selected={selected} onPress={choose} />{!!option.description && <Text style={s.tiny}>{option.description}</Text>}</View> : <Pressable key={option.id} accessibilityRole="checkbox" accessibilityState={{ checked: selected, disabled: busy }} aria-checked={selected} disabled={busy} onPress={choose} style={[s.card, { padding: 12, gap: 6 }]}>
          <View style={s.spread}><Text style={[s.body, { flex: 1 }]}>{option.label}</Text><Icon name={selected ? "check" : "plus"} size={18} color={colors.accent} /></View>
          {!!option.description && <Text style={s.tiny}>{option.description}</Text>}
        </Pressable>;
      })}
    </View>)}
    </>}
    {section !== "questions" && <>
      {canAttach && <>
        <PendingAttachmentList items={items} onRemove={remove} onRetry={retry} />
        <View style={[s.row, { flexWrap: "wrap", gap: 8 }]}>
          <Button title="Attach" icon="plus" variant="quiet" busy={picking} disabled={!pickerPresent || transportBusy || items.length >= MAX_ATTACHMENTS} onPress={() => void attach()} style={{ minHeight: 44, paddingVertical: 4 }} />
          {!pickerPresent ? <Text style={[s.tiny, { flex: 1 }]}>{PICKER_MISSING_MESSAGE}</Text> : <Text style={[s.tiny, { flex: 1 }]}>{attachmentSummary(items) ?? "Images (PNG, JPEG, WebP, GIF) or PDF · up to 10 MB each, 8 per message"}</Text>}
        </View>
        {!!attachNotice && <Text style={[s.tiny, { color: colors.red }]}>{attachNotice}</Text>}
        {!!items.length && !text.trim() && !Object.keys(answers).length && <Text style={s.tiny}>Write a message to send these attachments with.</Text>}
      </>}
      <View style={[s.row, { alignItems: "flex-end" }]}>
        <TextInput accessibilityLabel={questionOnly ? "Ask about these tasks" : "Message to the main brain"} value={text} onChangeText={value => change(value, answers, busy)} placeholder={questionOnly ? "Ask about these tasks…" : "Reply to the main brain…"} placeholderTextColor={colors.muted} multiline maxLength={12000} editable={!transportBusy} style={[s.input, { flex: 1, minHeight: 48, maxHeight: 112, textAlignVertical: "top" }]} />
        <Button title={sending ? "Sending…" : questionOnly ? "Ask" : "Send"} icon="send" disabled={busy || attachmentBlocked || !text.trim() && !Object.keys(answers).length} onPress={() => send(text, answers, questionOnly ? draft.revision : draftMessageRevision(local, draft.revision), readyAttachmentIds(items))} style={{ paddingHorizontal: 12 }} />
      </View>
      {busy && !transportBusy && <Text style={s.tiny}>You can draft your next message while this round finishes.</Text>}
    </>}
  </View>;
}

export function BrainstormPlanEditor({ scope, id, revision, initial, busy, error, save }: { scope: object; id: string; revision: number; initial: PlanningPlan | null; busy: boolean; error: string | null; save: (plan: PlanningPlan, revision: number) => void }) {
  const local = draftEdits(scope, id);
  const [plan, setPlanState] = useState<PlanningPlan>(() => local.plan?.plan ?? (initial ? { summary: initial.summary, tasks: initial.tasks.map(task => ({ ...task, depends_on: [...task.depends_on], acceptance_criteria: [...(task.acceptance_criteria ?? [])] })), ...(typeof initial.contracts === "string" ? { contracts: initial.contracts } : {}) } : { summary: "", tasks: [] }));
  const baseRevision = local.plan?.revision ?? revision;
  function setPlan(next: React.SetStateAction<PlanningPlan>) {
    const value = typeof next === "function" ? next(plan) : next;
    editDraftPlan(scope, id, baseRevision, value); setPlanState(value);
  }
  const [validation, setValidation] = useState<string | null>(null);
  function update(id: string, change: Partial<PlanningTask>) { setPlan(prior => ({ ...prior, tasks: prior.tasks.map(task => task.id === id ? { ...task, ...change } : task) })); }
  return <View style={{ gap: 16 }}>
    <Text style={s.bodyMuted}>Saving changes the draft only. Add to To do is a separate action.</Text>
    <TextInput accessibilityLabel="Plan summary" value={plan.summary} onChangeText={summary => setPlan(prior => ({ ...prior, summary }))} editable={!busy} multiline maxLength={2000} placeholder="Plan summary" placeholderTextColor={colors.muted} style={[s.input, { minHeight: 88 }]} />
    {plan.contracts !== undefined && <>
      <Text style={s.tiny}>Contracts: shared formats, interfaces and file owners every task keeps</Text>
      <TextInput accessibilityLabel="Plan contracts" value={plan.contracts} onChangeText={contracts => setPlan(prior => ({ ...prior, contracts }))} editable={!busy} multiline maxLength={8000} placeholder="Contracts" placeholderTextColor={colors.muted} autoCapitalize="none" autoCorrect={false} style={[s.input, { minHeight: 88 }]} />
    </>}
    {plan.tasks.map((task, index) => <View key={task.id} style={[s.card, { gap: 10 }]}>
      <View style={s.spread}><Text style={s.label}>TASK {index + 1}</Text><Button title="Remove task" variant="quiet" disabled={busy} onPress={() => setPlan(prior => ({ ...prior, tasks: prior.tasks.filter(item => item.id !== task.id).map(item => ({ ...item, depends_on: item.depends_on.filter(id => id !== task.id) })) }))} /></View>
      <TextInput accessibilityLabel={`Task ${index + 1} title`} value={task.title} onChangeText={title => update(task.id, { title })} editable={!busy} maxLength={240} placeholder="Task title" placeholderTextColor={colors.muted} style={s.input} />
      <TextInput accessibilityLabel={`Task ${index + 1} description`} value={task.prompt} onChangeText={prompt => update(task.id, { prompt })} editable={!busy} multiline maxLength={12000} placeholder="Expected outcome and scope" placeholderTextColor={colors.muted} style={[s.input, { minHeight: 110, textAlignVertical: "top" }]} />
      <TextInput accessibilityLabel={`Task ${index + 1} acceptance criteria`} value={(task.acceptance_criteria ?? []).join("\n")} onChangeText={text => update(task.id, { acceptance_criteria: text.split("\n") })} editable={!busy} multiline maxLength={4000} placeholder="Acceptance criteria · one per line" placeholderTextColor={colors.muted} style={[s.input, { minHeight: 88 }]} />
      {plan.tasks.length > 1 && <Text style={s.tiny}>Prerequisites</Text>}
      {plan.tasks.filter(other => other.id !== task.id).map(other => <Pressable key={other.id} accessibilityRole="checkbox" accessibilityState={{ checked: task.depends_on.includes(other.id), disabled: busy }} aria-checked={task.depends_on.includes(other.id)} disabled={busy} onPress={() => update(task.id, { depends_on: task.depends_on.includes(other.id) ? task.depends_on.filter(id => id !== other.id) : [...task.depends_on, other.id] })} style={[s.card, { padding: 12 }]}><View style={s.spread}><Text style={[s.body, { flex: 1 }]}>{other.title || "Untitled task"}</Text><Icon name={task.depends_on.includes(other.id) ? "check" : "plus"} size={18} color={colors.accent} /></View></Pressable>)}
    </View>)}
    <Button title="Add task to plan" icon="plus" variant="secondary" disabled={busy || plan.tasks.length >= 12} onPress={() => {
      let n = plan.tasks.length + 1; while (plan.tasks.some(task => task.id === `task-${n}`)) n++;
      setPlan(prior => ({ ...prior, tasks: [...prior.tasks, { id: `task-${n}`, title: "", prompt: "", depends_on: [], acceptance_criteria: [] }] }));
    }} />
    {(validation || error) && <Note tone="error">{validation || error}</Note>}
    <Button title="Save draft plan" icon="check" busy={busy} onPress={() => { try { const clean = validateEditablePlan({ ...plan, tasks: plan.tasks.map(task => ({ ...task, acceptance_criteria: task.acceptance_criteria?.filter(item => item.trim()) })) }); setValidation(null); save(clean, local.plan?.revision ?? baseRevision); } catch (failure) { setValidation(failure instanceof Error ? failure.message : "Review the plan."); } }} />
  </View>;
}
