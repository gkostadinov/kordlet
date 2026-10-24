const finite = (value: number) => Number.isFinite(value) ? Math.max(0, value) : 0;

/** Geometry is memory-only; content growth never counts as a user scrolling up. */
export class ConversationFollow {
  following = true;
  offset = 0;
  content = 0;
  viewport = 0;
  get latest(): number { return Math.max(0, this.content - this.viewport); }
  layout(content: number, viewport: number): number | null {
    this.content = finite(content); this.viewport = finite(viewport);
    if (!this.viewport) return null;
    if (this.following) return this.latest;
    if (this.offset > this.latest) { this.offset = this.latest; return this.offset; }
    return null;
  }
  scroll(offset: number, passive = false): void {
    const next = Math.min(finite(offset), this.latest), delta = next - this.offset;
    this.offset = next;
    // A layout-driven scroll may move upward only to the new end. A genuine
    // upward gesture must still win if it races a pending follow frame.
    if (passive && (delta >= -3 || Math.abs(this.latest - next) <= 2)) return;
    if (delta < -3) this.following = false;
    else if (delta > 0 && this.latest - next <= 32) this.following = true;
  }
  pause(): void { this.following = false; }
  resume(): number { this.following = true; return this.latest; }
  restore(): number { return this.following ? this.latest : Math.min(this.offset, this.latest); }
}

const positions = new WeakMap<object, Map<string, ConversationFollow>>();
/** Navigation preserves reading position within this authenticated client only. */
export function conversationFollower(scope: object, key: string): ConversationFollow {
  let entries = positions.get(scope); if (!entries) { entries = new Map(); positions.set(scope, entries); }
  let value = entries.get(key); if (!value) { value = new ConversationFollow(); entries.set(key, value); }
  return value;
}
