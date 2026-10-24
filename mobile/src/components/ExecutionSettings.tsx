import React, { useRef, useState } from "react";
import { Pressable, Text, TextInput, View } from "react-native";
import * as Crypto from "expo-crypto";
import { Button, Choice, Note, s, colors } from "./ui";
import { Sheet } from "./Sheet";
import { permissionOptions } from "../lib/permissions";
import type { ExecutionSettings as Settings, ExecutionProfile, Harness } from "../lib/types";
import { useSession } from "../lib/session";
import { errorMessage } from "../lib/security";
export const fallbackProfiles: Settings["defaults"] = { codex: { permission_mode: "full_access", model: null, reasoning_effort: null }, claude: { permission_mode: "bypass_permissions", model: null, reasoning_effort: null } };

export type ProfileValues = Record<Harness, Partial<ExecutionProfile>>;
export function ProfileFields({ value, onChange, options, disabled = false, inheritance = false }: { value: ProfileValues; onChange: (next: ProfileValues) => void; options?: Settings["options"]; disabled?: boolean; inheritance?: boolean }) {
  return <View style={{ gap: 24 }}>{(["codex", "claude"] as const).map((provider) => {
    const profile = value[provider];
    const update = (fields: Partial<typeof profile>) => { if (disabled) return; const next = { ...profile, ...fields }; for (const key of Object.keys(next) as (keyof ExecutionProfile)[]) if (next[key] === undefined) delete next[key]; onChange({ ...value, [provider]: next }); };
    const reported = options?.[provider]?.models?.find((model)=>typeof model!=="string" && model.id===profile.model);
    const efforts = (typeof reported!=="string" ? reported?.reasoning_efforts : undefined) ?? options?.[provider]?.reasoning_efforts ?? (provider === "codex" ? ["low", "medium", "high", "xhigh"] : ["low", "medium", "high", "max"]);
    const models = (options?.[provider]?.models ?? []).filter(model=>typeof model==="string"||model.visibility!=="hide");
    const name = provider === "codex" ? "Codex" : "Claude";
    return <View key={provider} style={{ gap: 10 }}><Text style={s.cardTitle}>{name}</Text>
      <Text style={s.tiny}>Permissions</Text>{inheritance && <Choice title="Inherit workspace" selected={!Object.hasOwn(profile,"permission_mode")} onPress={() => update({permission_mode:undefined})} />}{permissionOptions[provider].map(([id, label]) => <Choice key={id} title={label} selected={profile.permission_mode === id} onPress={() => update({ permission_mode: id })} />)}
      <Text style={s.tiny}>Model</Text><View style={{flexDirection:"row",flexWrap:"wrap",gap:8}}>{[...(inheritance ? [["inherit","Inherit workspace"]] : []),["default","Worker default"],["custom","Custom model"]].map(([id,label]) => <Pressable key={id} accessibilityRole="radio" accessibilityLabel={`${name} model: ${label}`} accessibilityState={{checked:id==="inherit"?!Object.hasOwn(profile,"model"):id==="default"?Object.hasOwn(profile,"model")&&profile.model===null:typeof profile.model==="string",disabled}} disabled={disabled} onPress={()=>update({model:id==="inherit"?undefined:id==="default"?null:""})} style={{minHeight:44,padding:10,borderWidth:1,borderColor:colors.line,borderRadius:5}}><Text style={s.body}>{label}</Text></Pressable>)}</View>{typeof profile.model==="string" && <TextInput accessibilityLabel={`${name} model`} value={profile.model} onChangeText={(text) => update({ model: text.trim() })} editable={!disabled} autoCapitalize="none" autoCorrect={false} maxLength={120} placeholder="Enter model ID" placeholderTextColor={colors.muted} style={s.input} />}
      {!!models.length && <View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}>{models.slice(0, 12).map((model) => { const id = typeof model === "string" ? model : model.id; return <Pressable key={id} accessibilityRole="button" disabled={disabled} onPress={() => update({ model: id })} style={{ minHeight: 44, padding: 10, backgroundColor: colors.soft, borderRadius: 5 }}><Text style={s.body}>{typeof model === "string" ? model : model.name || model.label || model.id}</Text></Pressable>; })}</View>}
      <Text style={s.tiny}>{models.length ? "Suggestions come from reported model metadata. You can enter another model ID." : "No model catalog reported. Enter a model ID only when needed."}</Text>
      <Text style={s.tiny}>Reasoning effort</Text><View style={{ flexDirection: "row", flexWrap: "wrap", gap: 8 }}>{[...(inheritance ? [["inherit", "Inherit workspace"]] : []), ["", "Provider default"], ...efforts.map((effort) => [effort, effort])].map(([id, label]) => <Pressable key={id} accessibilityRole="radio" accessibilityLabel={`${name} reasoning: ${label}`} accessibilityState={{ checked: (Object.hasOwn(profile,"reasoning_effort") ? profile.reasoning_effort ?? "" : inheritance ? "inherit" : "") === id, disabled }} disabled={disabled} onPress={() => update({ reasoning_effort: id === "inherit" ? undefined : id || null })} style={{ minHeight: 44, padding: 10, borderRadius: 5, borderWidth: 1, borderColor: (Object.hasOwn(profile,"reasoning_effort") ? profile.reasoning_effort ?? "" : inheritance ? "inherit" : "") === id ? colors.accent : colors.line, backgroundColor: colors.soft }}><Text style={s.body}>{label}</Text></Pressable>)}</View>
    </View>;
  })}</View>;
}
export function ExecutionDefaults({ settings, error: readError, refresh }: { settings: Settings | null; error?: string | null; refresh: () => Promise<unknown> }) {
  const { api } = useSession();
  const [open, setOpen] = useState(false), [draft, setDraft] = useState<Settings["defaults"] | null>(null), [busy, setBusy] = useState(false), [error, setError] = useState<string | null>(null), [saved, setSaved] = useState(false);
  const pending = useRef<{ signature: string; key: string; defaults: Settings["defaults"] } | null>(null), saving = useRef(false);
  const value = draft ?? settings?.defaults ?? fallbackProfiles;
  async function save() {
    if (!api || !settings || saving.current) return;
    saving.current = true; setBusy(true); setError(null);
    if (Object.values(value).some(profile=>profile.model!==null&&!profile.model?.trim())) { setError("Enter a model ID or choose Worker default."); saving.current=false;setBusy(false);return; }
    const signature = JSON.stringify(value);
    if (pending.current?.signature !== signature) pending.current = { signature, key: Crypto.randomUUID(), defaults: value };
    try { await api.setExecutionDefaults(pending.current.defaults, pending.current.key); pending.current = null; setSaved(true); setDraft(null); setOpen(false); await refresh(); }
    catch (cause) { setError(errorMessage(cause)); }
    finally { saving.current = false; setBusy(false); }
  }
  return <View style={[s.card, { gap: 12 }]}><Text style={s.cardTitle}>Workspace agent defaults</Text><Text style={s.bodyMuted}>Choose permissions, model and reasoning once. Workers inherit these settings unless you customize them.</Text>{settings && <Text style={s.tiny}>{(["codex", "claude"] as const).map((provider) => `${provider === "codex" ? "Codex" : "Claude"} · ${settings.defaults[provider].model || "worker model default"} · ${settings.defaults[provider].reasoning_effort || "provider reasoning default"}`).join("\n")}</Text>}{readError && <Note tone="error">{readError}</Note>}{saved && <Note>Defaults saved for new jobs. Active jobs are unchanged.</Note>}<Button title="Edit workspace defaults" variant="secondary" disabled={!settings} onPress={() => setOpen(true)} />
    <Sheet visible={open} title="Workspace agent defaults" onClose={() => { if (!busy) setOpen(false); }}><Text style={s.bodyMuted}>Changes apply to the next job. Historical questions can use the selected model and reasoning, but their tools remain isolated.</Text><ProfileFields value={value} onChange={(next)=>setDraft(next as Settings["defaults"])} options={settings?.options} disabled={busy} />{error && <Note tone="error">{error} Settings are kept; retry uses the same request.</Note>}<Button title="Save defaults" busy={busy} disabled={busy} onPress={() => void save()} /></Sheet>
  </View>;
}
