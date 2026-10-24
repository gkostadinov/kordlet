import React, { useRef, useState } from "react";
import { Switch, Text, View } from "react-native";
import * as Crypto from "expo-crypto";
import { Button, Note, s } from "./ui";
import { Sheet } from "./Sheet";
import { ProfileFields, type ProfileValues } from "./ExecutionSettings";
import { useSession } from "../lib/session";
import type { ExecutionSettings, Machine, PermissionModes } from "../lib/types";
import { permissionStatus } from "../lib/permissions";
import { errorMessage } from "../lib/security";

export function WorkerPermissions({ node, settings, refresh }: { node: Machine; settings: ExecutionSettings | null; refresh: () => Promise<unknown> }) {
  const { api } = useSession();
  const [open, setOpen] = useState(false), [draft, setDraft] = useState<ProfileValues | null>(null), [inheritDraft, setInheritDraft] = useState<boolean | null>(null);
  const [busy, setBusy] = useState(false), [error, setError] = useState<string | null>(null), [saved, setSaved] = useState(false);
  const pending = useRef<{ signature: string; key: string } | null>(null), saving = useRef(false);
  const inherited = !Object.values(node.execution_profiles ?? {}).some((profile) => profile && Object.keys(profile).length);
  const inherit = inheritDraft ?? inherited;
  const profiles = draft ?? { codex: { ...node.execution_profiles?.codex }, claude: { ...node.execution_profiles?.claude } };
  async function save() {
    if (!api || saving.current) return;
    saving.current = true; setBusy(true); setError(null); setSaved(false);
    const modes = inherit ? { codex: null, claude: null } : { codex: profiles.codex.permission_mode as PermissionModes["codex"] ?? null, claude: profiles.claude.permission_mode as PermissionModes["claude"] ?? null };
    const choose = (profile: ProfileValues["codex"]) => { const result: Partial<ProfileValues["codex"]> = {}; for(const key of ["model","reasoning_effort"] as const) if(Object.hasOwn(profile,key)) result[key]=profile[key]; return Object.keys(result).length ? result : null; };
    if (!inherit && Object.values(profiles).some(profile=>typeof profile.model==="string"&&!profile.model.trim())) { setError("Enter a model ID or choose Worker default."); saving.current=false;setBusy(false);return; }
    const overrides = inherit ? { codex: null, claude: null } : { codex: choose(profiles.codex), claude: choose(profiles.claude) };
    const signature = JSON.stringify({ modes, profiles: overrides });
    if (pending.current?.signature !== signature) pending.current = { signature, key: Crypto.randomUUID() };
    try {
      await api.setPermissions(node.id, modes, pending.current.key, overrides);
      pending.current = null; setSaved(true); setOpen(false); setDraft(null); setInheritDraft(null);
      await refresh();
    } catch (cause) { setError(errorMessage(cause)); }
    finally { saving.current = false; setBusy(false); }
  }
  return <View style={{ gap: 8 }}>
    <Text style={s.tiny}>{inherited ? "Inherits workspace agent defaults" : "Custom worker settings"}</Text>
    <Text style={s.tiny}>{saved ? "Saved for the next coding job. Active jobs are unchanged." : permissionStatus(node)}</Text>
    <Button title="Agent settings" variant="quiet" onPress={() => setOpen(true)} />
    <Sheet visible={open} title={`Agent settings · ${node.machine}`} onClose={() => { if (!busy) setOpen(false); }}>
      <View style={s.spread}><Text style={[s.body, { flex: 1 }]}>Use workspace defaults</Text><Switch accessibilityLabel="Use workspace defaults" value={inherit} disabled={busy} onValueChange={setInheritDraft} /></View>
      <Text style={s.bodyMuted}>Permission changes apply to implementation jobs. Planning and review stay read-only; private history stays tool-free. Active jobs are unchanged.</Text>
      {!inherit && <ProfileFields value={profiles} onChange={setDraft} options={settings?.options} disabled={busy} inheritance />}
      {error && <Note tone="error">{error} Your settings are kept. Retry uses the same request identity.</Note>}
      <Button title="Save worker settings" busy={busy} disabled={busy || !api} onPress={() => void save()} />
    </Sheet>
  </View>;
}
