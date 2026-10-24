export function relativeTime(value?: string | number | null): string {
  if (!value) return "Not observed";
  const ms = typeof value === "number" ? value * 1000 : Date.parse(value);
  if (!Number.isFinite(ms)) return "Not observed";
  const seconds = Math.max(0, (Date.now() - ms) / 1000);
  if (seconds < 60) return "Just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ago`;
  return `${Math.floor(seconds / 86400)}d ago`;
}

export function number(value: number): string {
  if (value >= 1000000) return `${(value / 1000000).toFixed(1)}m`;
  if (value >= 1000) return `${(value / 1000).toFixed(1)}k`;
  return String(value);
}

export function humanStatus(value: string): string {
  return (
    (
      {
        planning: "Planning",
        planned: "Plan ready",
        implementing: "Implementing",
        implemented: "Implementation ready",
        testing: "Testing",
        tested: "Tests ready",
        reviewing: "Reviewing",
        verified: "Review passed",
        merging: "Merging",
        deploying: "Deploying",
        idle: "To do",
        running: "In progress",
        completed: "Complete",
        succeeded: "Passed",
        failed: "Needs attention",
        blocked: "Waiting for recovery",
        cancelled: "Stopped",
        queued: "Queued",
      } as Record<string, string>
    )[value] ?? value.replace(/_/g, " ")
  );
}
