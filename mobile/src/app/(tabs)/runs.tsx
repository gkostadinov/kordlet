import React, { useMemo, useState } from "react";
import {
  Pressable,
  RefreshControl,
  ScrollView,
  Text,
  TextInput,
  View,
} from "react-native";
import {
  colors,
  Empty,
  Loading,
  Note,
  RunCard,
  s,
  Screen,
} from "../../components/ui";
import { useSession } from "../../lib/session";
import { useResource } from "../../lib/useResource";

const filters = ["All", "In progress", "Complete", "Attention"] as const;
export default function Runs() {
  const { api } = useSession();
  const { data, error, loading, refresh } = useResource(api?.snapshot);
  const [filter, setFilter] = useState<(typeof filters)[number]>("All");
  const [search, setSearch] = useState("");
  const runs = useMemo(
    () =>
      (data?.runs ?? []).filter((run) => {
        const query = search.trim().toLowerCase();
        if (
          query &&
          !`${run.idea} ${run.project} ${run.summary}`
            .toLowerCase()
            .includes(query)
        )
          return false;
        return (
          filter === "All" ||
          (filter === "In progress" &&
            ["planning", "queued", "running"].includes(run.status)) ||
          (filter === "Complete" && run.status === "completed") ||
          (filter === "Attention" && ["failed", "blocked"].includes(run.status))
        );
      }),
    [data, filter, search],
  );
  return (
    <Screen
      title="Runs"
      subtitle="Every idea, every outcome"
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
      <Text style={[s.hero, { fontSize: 36, lineHeight: 42, marginBottom: 5 }]}>
        The work, together.
      </Text>
      <TextInput
        accessibilityLabel="Search runs"
        value={search}
        onChangeText={setSearch}
        placeholder="Search ideas and results"
        placeholderTextColor={colors.muted}
        style={[s.input, { marginTop: 5 }]}
        autoCorrect={false}
        clearButtonMode="while-editing"
      />
      <ScrollView
        horizontal
        showsHorizontalScrollIndicator={false}
        contentContainerStyle={{ gap: 8, paddingVertical: 5 }}
      >
        {filters.map((item) => (
          <Pressable
            key={item}
            accessibilityRole="button"
            accessibilityState={{ selected: item === filter }}
            onPress={() => setFilter(item)}
            style={{
              minHeight: 42,
              paddingHorizontal: 15,
              paddingVertical: 11,
              backgroundColor: item === filter ? colors.dark : colors.soft,
              borderRadius: 9,
            }}
          >
            <Text
              style={{
                color: item === filter ? colors.surface : colors.muted,
                fontSize: 12,
                fontWeight: "500",
              }}
            >
              {item}
            </Text>
          </Pressable>
        ))}
      </ScrollView>
      {error && <Note tone="error">{error}</Note>}
      <View style={s.spread}>
        <Text style={s.label}>
          {runs.length} RUN{runs.length === 1 ? "" : "S"}
        </Text>
        <Text style={s.tiny}>Most recent first</Text>
      </View>
      {!data && loading ? (
        <Loading />
      ) : runs.length ? (
        runs.map((run) => (
          <RunCard
            key={run.id}
            run={run}
            projectName={data?.projects.find((p) => p.id === run.project)?.name}
          />
        ))
      ) : (
        <Empty
          title={search ? "No matching work" : "Nothing here yet"}
          text={
            search
              ? "Try another search or filter."
              : "Start an idea from Work to give your team its next goal."
          }
          icon="runs"
        />
      )}
    </Screen>
  );
}
