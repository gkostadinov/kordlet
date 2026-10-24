import React, { useEffect, useState } from "react";
import { RefreshControl, Text, View } from "react-native";
import {
  colors,
  Empty,
  Icon,
  Loading,
  Note,
  s,
  Screen,
  SectionTitle,
} from "../../components/ui";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";
import { quotaRemaining } from "../../lib/security";
import { number, relativeTime } from "../../lib/format";
import { providerAvailabilityReason } from "../../lib/conversation";

function resetTime(value?: number | string): string {
  if (!value) return "Reset time unavailable";
  const date = new Date(typeof value === "number" ? value * 1000 : value);
  return Number.isFinite(date.getTime())
    ? `Resets ${date.toLocaleString(undefined, { weekday: "short", hour: "numeric", minute: "2-digit" })}`
    : "Reset time unavailable";
}

export default function UsageScreen() {
  const { api } = useSession();
  const { data, error, loading, refresh } = useResource(api?.usage, 15000);
  const [clock, setClock] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setClock(Date.now()), 30000);
    return () => clearInterval(timer);
  }, []);
  return (
    <Screen
      title="Usage"
      subtitle="Evidence, without guesswork"
      refreshControl={
        <RefreshControl
          refreshing={loading && !!data}
          onRefresh={() => {
            void refresh();
          }}
          tintColor={colors.accent}
        />
      }
    >
      <Text style={[s.hero, { fontSize: 36, lineHeight: 42 }]}>
        Know your capacity.
      </Text>
      <Text style={s.bodyMuted}>
        Provider limits and recorded task usage help the team route work.
        Missing account limits do not mean an agent cannot run tasks.
      </Text>
      {error && <Note tone="error">{error}</Note>}
      {!data && loading ? (
        <Loading />
      ) : (
        <>
          <SectionTitle aside={relativeTime(data?.observed_at)}>
            Account usage
          </SectionTitle>
          {data?.accounts.length ? (
            data.accounts.map((account, index) => {
              const fresh = account.observed_at
                ? clock - Date.parse(account.observed_at) < 10 * 60 * 1000
                : false;
              const available = account.availability === "available" && fresh && account.limits.length > 0;
              return (
                <View
                  key={`${account.provider}-${account.worker_id}-${index}`}
                  style={s.card}
                >
                  <View style={s.spread}>
                    <View style={s.row}>
                      <View
                        style={{
                          backgroundColor: colors.soft,
                          padding: 10,
                          borderRadius: 11,
                        }}
                      >
                        <Icon name="usage" color={colors.muted} size={21} />
                      </View>
                      <View>
                        <Text style={s.cardTitle}>
                          {account.provider === "codex" ? "Codex" : "Claude"}
                        </Text>
                        <Text style={s.tiny}>{account.worker_id}</Text>
                      </View>
                    </View>
                    <Text
                      style={{
                        color: available ? colors.green : colors.muted,
                        fontSize: 11,
                      }}
                    >
                      {available ? "Limits reported" : "Limits unavailable"}
                    </Text>
                  </View>
                  {available && account.limits.length ? (
                    account.limits.map((limit, i) => {
                      const remaining = quotaRemaining(limit.used_percent);
                      return (
                        <View key={`${limit.name}-${i}`} style={{ gap: 8 }}>
                          <View style={s.spread}>
                            <Text style={s.body}>{limit.name}</Text>
                            <Text
                              style={{
                                fontSize: 17,
                                fontWeight: "600",
                                color:
                                  remaining !== null && remaining <= 10
                                    ? colors.red
                                    : colors.green,
                              }}
                            >
                              {remaining === null
                                ? "Unknown"
                                : `${Math.round(remaining)}% left`}
                            </Text>
                          </View>
                          {remaining !== null && (
                            <View
                              accessibilityRole="progressbar"
                              accessibilityLabel={`${limit.name} remaining capacity`}
                              accessibilityValue={{
                                min: 0,
                                max: 100,
                                now: remaining,
                              }}
                              style={{
                                height: 5,
                                borderRadius: 3,
                                backgroundColor: colors.soft,
                                overflow: "hidden",
                              }}
                            >
                              <View
                                style={{
                                  height: 5,
                                  borderRadius: 3,
                                  width: `${remaining}%`,
                                  backgroundColor:
                                    remaining <= 10 ? colors.red : colors.green,
                                }}
                              />
                            </View>
                          )}
                          <Text style={s.tiny}>
                            {resetTime(limit.reset_at)}
                          </Text>
                        </View>
                      );
                    })
                  ) : (
                    <Note>
                      {account.reason === "login_required"
                        ? providerAvailabilityReason(account.provider, account.worker_id, account.reason)
                        : !fresh && account.observed_at
                          ? "This limits observation is stale. Refresh requires a connected worker with supported account-limit reporting."
                          : account.reason === "no_supported_account_reader_configured"
                            ? `Signed in; this CLI does not expose supported account limits. ${account.provider === "claude" ? "Claude" : "Codex"} can still run tasks.`
                            : providerAvailabilityReason(account.provider, account.worker_id, account.reason)}
                    </Note>
                  )}
                  <Text style={s.tiny}>
                    Last observation: {relativeTime(account.observed_at)}
                  </Text>
                </View>
              );
            })
          ) : (
            <Empty
              title="Waiting for observations"
              text="Connected workers report supported provider limits. Missing values stay unknown."
              icon="usage"
            />
          )}
          <SectionTitle>Recorded task usage</SectionTitle>
          {data?.totals.map((total) => (
            <View key={total.harness} style={s.card}>
              <View style={s.spread}>
                <Text style={s.cardTitle}>
                  {total.harness === "codex" ? "Codex" : "Claude"}
                </Text>
                <Text style={s.tiny}>{total.jobs} completed attempts</Text>
              </View>
              <View style={s.row}>
                {[
                  ["Input tokens", total.input_tokens],
                  ["Output tokens", total.output_tokens],
                ].map(([label, value]) => (
                  <View key={String(label)} style={{ flex: 1, gap: 5 }}>
                    <Text
                      style={{
                        color: colors.ink,
                        fontSize: 29,
                        letterSpacing: -1,
                      }}
                    >
                      {total.observed_jobs ? number(Number(value)) : "—"}
                    </Text>
                    <Text style={s.tiny}>{label}</Text>
                  </View>
                ))}
              </View>
              <Text style={s.tiny}>
                Token usage observed for {total.observed_jobs} of {total.jobs}{" "}
                attempts.
              </Text>
              {typeof total.cost_usd === "number" && (
                <Text style={s.body}>
                  Provider-reported cost: ${total.cost_usd.toFixed(4)}
                </Text>
              )}
            </View>
          ))}
          <Note>
            {data?.note ??
              "Task tokens and provider-reported costs are observations, not subscription remaining limits."}
          </Note>
        </>
      )}
    </Screen>
  );
}
