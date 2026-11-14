// Workspace Ask on the phone (BUILD_PLAN P10-05): a question answered at once from the controller's live state
// (`GET /api/v2/ask?q=`), the same answer the web chat shows.

/** The longest question sent. */
export const MAX_QUESTION = 500;

/** The request path of a question, or `null` for one that is empty or too long. */
export function askPath(question: string): string | null {
  const q = question.trim();
  if (!q || q.length > MAX_QUESTION) return null;
  return `/api/v2/ask?q=${encodeURIComponent(q)}`;
}

/** An answer as the screen shows it: the text, where it came from, and why it goes no deeper, if it says. */
export interface Answer {
  text: string;
  source: string;
  limit: string | null;
}

/** The answer card of the route, read defensively. */
export function answerOf(card: unknown): Answer {
  const c = (card ?? {}) as Record<string, any>;
  const deeper = c.deeper && typeof c.deeper === "object" ? c.deeper : null;
  return {
    text: typeof c.text === "string" ? c.text : "",
    source: `Answered from live state (${typeof c.tier === "string" ? c.tier : "T0"}).`,
    limit: deeper && deeper.available === false && typeof deeper.reason === "string" ? deeper.reason : null,
  };
}
