import React from "react";
import { Text, View } from "react-native";
import { readablePlan } from "../lib/brainstorm";
import { s, SectionTitle } from "./ui";

export function PlanView({ value, pending = false }: { value?: unknown; pending?: boolean }) {
  const plan = readablePlan(value);
  return <View style={{ gap: 12 }}>
    <SectionTitle>Plan</SectionTitle>
    {!plan ? <Text style={s.bodyMuted}>{pending ? "The main brain is preparing the plan." : "No structured plan has been recorded yet."}</Text> : <>
      {!!plan.summary && <Text selectable style={s.body}>{plan.summary}</Text>}
      {!!plan.contracts?.trim() && <View style={[s.card, { gap: 6 }]}><Text style={s.tiny}>Contracts</Text><Text selectable style={s.bodyMuted}>{plan.contracts}</Text></View>}
      {plan.tasks.map((task, index) => <View key={task.id} style={[s.card, { gap: 8 }]}>
        <Text style={s.cardTitle}>{index + 1}. {task.title}</Text>
        <Text selectable style={s.bodyMuted}>{task.prompt}</Text>
        <Text style={s.tiny}>{task.depends_on.length ? "After: " + task.depends_on.map(id => plan.tasks.find(item => item.id === id)?.title ?? id).join(" · ") : "Can start independently"}</Text>
        {task.acceptance_criteria?.map((item, i) => <Text key={i} style={s.bodyMuted}>• {item}</Text>)}
      </View>)}
    </>}
  </View>;
}
