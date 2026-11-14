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
    /** @type {Map<string, {item_id: string, text: string}[]>} token deltas per watched step, until its view takes them */
    this.deltas = new Map();
    /** @type {Map<string, number>} how many views watch each step's deltas */
    this.watched = new Map();
  }

  /**
   * Keeps the token deltas of a step for a view until it stops watching; deltas of steps nobody watches are dropped.
   * @param {string} stepId @returns {() => void} stops watching
   */
  watch(stepId) {
    this.watched.set(stepId, (this.watched.get(stepId) ?? 0) + 1);
    let done = false;
    return () => {
      if (done) return;
      done = true;
      const n = (this.watched.get(stepId) ?? 1) - 1;
      if (n > 0) this.watched.set(stepId, n);
      else {
        this.watched.delete(stepId);
        this.deltas.delete(stepId);
      }
    };
  }

  /**
   * The token deltas of a step that arrived since the last call, oldest first.
   * @param {string} stepId
   */
  takeDeltas(stepId) {
    const out = this.deltas.get(stepId) ?? [];
    this.deltas.delete(stepId);
    return out;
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
    // In place, so a step that finishes late keeps its position and the run's order holds.
    const at = run.steps.findIndex((s) => s.id === step.id);
    const steps = at >= 0 ? run.steps.map((s, i) => (i === at ? step : s)) : [...run.steps, step];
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
      case "delta": {
        // Ephemeral: never replayed, carries no sequence. Kept for the step's view, which takes them.
        const stepId = String(data?.step_id ?? "");
        if (!stepId || !this.watched.has(stepId)) break;
        const list = this.deltas.get(stepId) ?? [];
        if (list.length < 2000) list.push({ item_id: String(data.item_id ?? ""), text: String(data.text ?? "") });
        this.deltas.set(stepId, list);
        this.emit("delta", stepId);
        break;
      }
      case "delta.resync":
        // Some deltas were lost: every view reloads its transcript from the stored entries.
        this.deltas.clear();
        this.emit("delta.resync", "*");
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
