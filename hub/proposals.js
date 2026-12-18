// CHAT-PROPOSALS-01: a task change an answer proposed. The controller checks the agent's block, computes what
// applying would do and records it on the answer message as `proposal` (or, when the block does not hold, a short
// `proposal_note`). Nothing changes until the owner applies it. Pure functions; no DOM, no fetching.

const STATUS_TEXT = {
  applied: 'Applied',
  refused: 'Not applied',
  cancelled: 'Dismissed',
};

/** The pending proposal of a message the owner can still apply, or null. */
export function pendingProposal(message) {
  const proposal = message?.proposal;
  return proposal && proposal.status === 'pending' && proposal.id ? proposal : null;
}

/**
 * What applying does, one plain line each, as the controller computed it. `stops` marks a line that stops running
 * work, which the card calls out; `quote` is the exact text a line applies (a new task text, a note), shown in full
 * under it so Apply never applies words the owner did not see.
 */
export function proposalLines(proposal) {
  return (proposal?.effects || [])
    .filter((effect) => effect && typeof effect.text === 'string' && effect.text)
    .map((effect) => {
      const line = { text: effect.text, stops: !!effect.stops };
      if (typeof effect.quote === 'string' && effect.quote) line.quote = effect.quote;
      return line;
    });
}

/** The card's heading: what the proposal does to running work, in one phrase. */
export function proposalHeading(proposal) {
  return proposal?.stops_running ? 'Proposed change · stops running work' : 'Proposed change';
}

/** What became of a decided proposal, in one line; '' while it is pending. */
export function proposalStatusText(proposal) {
  if (!proposal || proposal.status === 'pending') return '';
  const base = STATUS_TEXT[proposal.status] || proposal.status || '';
  return proposal.status === 'refused' && proposal.reason ? base + ' — ' + proposal.reason : base;
}

/** The warning shown above Apply when applying stops running work; '' when it stops nothing. */
export function proposalWarning(proposal) {
  return proposal?.stops_running ? 'Applying stops running work, as the marked lines say. Nothing happens until you apply.' : '';
}

/** The timeline line of a proposal event (`proposal.applied` / `proposal.refused`), or null. */
export function proposalEventLine(event) {
  const data = event?.data || {};
  const count = Array.isArray(data.changes) ? data.changes.length : 0;
  const changes = count > 1 ? count + ' changes' : 'change';
  switch (event?.kind) {
    case 'proposal.applied':
      return { tone: 'success', text: 'You applied the proposed ' + changes + (data.stops_running ? ' · running work stopped' : '') };
    case 'proposal.refused':
      return { tone: 'attention', text: 'Proposed change not applied', detail: data.reason };
    default:
      return null;
  }
}
