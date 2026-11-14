// The client store: server-authoritative state that typed patches keep current (ARCHITECTURE.md 9.1).
//
// The board is loaded once; after that every change arrives as a patch from the stream and is applied here. There is
// no optimistic lane move and no board refetch (v1 refetched the whole board on every event, store.js:384-413). A
// patch older than what the store holds (a lower revision of a card, or a sequence already applied) changes nothing.

/** @typedef {import("./types").CardView} CardView */
/** @typedef {import("./types").RunView} RunView */
/** @typedef {import("./types").StepView} StepView */
/** @typedef {import("./protocol.js").StreamFrame} StreamFrame */

export class Store {
  constructor() {
    /** @type {Map<string, CardView>} */
    this.cards = new Map();
    /** @type {Map<string, RunView>} */
    this.runs = new Map();
    /** @type {Map<string, string>} the approval ids that changed, with the kind of the last change */
    this.approvals = new Map();
    /** The last journal sequence applied; the stream resumes after it. */
    this.seq = /** @type {number | null} */ (null);
    /** @type {Set<(what: string, id: string) => void>} */
    this.listeners = new Set();
    /** Whether the stream asked for a reload of everything. */
    this.stale = false;
  }

  /** @param {(what: string, id: string) => void} fn @returns {() => void} */
  subscribe(fn) {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** @param {string} what @param {string} id */
  emit(what, id) {
    for (const fn of this.listeners) fn(what, id);
  }

  /**
   * Loads the board once, at a known sequence.
   * @param {CardView[]} cards
   * @param {number | null} seq
   */
  load(cards, seq) {
    this.cards.clear();
    for (const c of cards) this.cards.set(c.id, c);
    this.seq = seq;
    this.stale = false;
    this.emit("board", "*");
  }

  /** @param {CardView} card */
  putCard(card) {
    const prior = this.cards.get(card.id);
    if (prior && prior.revision > card.revision) return false;
    this.cards.set(card.id, card);
    this.emit("card", card.id);
    return true;
  }

  /** @param {RunView} run */
  putRun(run) {
    this.runs.set(run.id, run);
    this.emit("run", run.id);
  }

  /** @param {string} runId @param {StepView} step */
  putStep(runId, step) {
    const run = this.runs.get(runId);
    if (!run) {
      this.emit("step", step.id);
      return;
    }
    const steps = run.steps.filter((s) => s.id !== step.id);
    steps.push(step);
    this.runs.set(runId, { ...run, steps });
    this.emit("step", step.id);
  }

  /**
   * Applies one stream frame. Frames of a sequence the store already has are skipped.
   * @param {StreamFrame} f
   */
  apply(f) {
    if (f.event === "resync") {
      this.stale = true;
      this.emit("resync", "*");
      return;
    }
    if (f.id !== null && this.seq !== null && f.id < this.seq) return;
    const data = /** @type {any} */ (f.data);
    switch (f.event) {
      case "card.patched":
        this.putCard(data);
        break;
      case "run.patched":
        this.putRun(data);
        break;
      case "step.progress":
        this.putStep(data.run_id, data.step);
        break;
      case "approval.patched":
        this.approvals.set(data.approval_id, data.kind);
        this.emit("approval", data.approval_id);
        break;
      default:
        break;
    }
    if (f.id !== null) this.seq = Math.max(this.seq ?? 0, f.id);
  }

  /** The cards of one lane, most recently changed first. @param {string} lane */
  lane(lane) {
    return [...this.cards.values()]
      .filter((c) => c.lane === lane)
      .sort((a, b) => (a.updated_at < b.updated_at ? 1 : a.updated_at > b.updated_at ? -1 : 0));
  }
}
