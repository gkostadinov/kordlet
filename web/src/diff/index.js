// The changes of a step (BUILD_PLAN P10-03): every file its edits touched, newest change per file, and the edits
// themselves as removed and added lines, read from the step's transcript. A step is one checkpoint: choosing another
// step on the card page shows that checkpoint's changes.

import { el } from "../shell/index.js";
import { changedFiles, editDiff } from "../transcript/model.js";

const MARK = /** @type {Record<string, string>} */ ({ add: "+", update: "~", delete: "−" });

/**
 * The changes of the entries of one step.
 * @param {import("../transcript/model.js").Entry[]} entries
 */
export function diffView(entries) {
  const files = changedFiles(entries);
  if (!files.length) return el("p", { class: "muted diff-empty", text: "No file changes recorded for this step." });
  const box = el("div", { class: "diff" });
  box.append(el("p", { class: "muted", text: `${files.length} file${files.length === 1 ? "" : "s"} changed` }));
  for (const f of files) {
    const edits = entries
      .map((e) => editDiff(e.tool?.input))
      .filter((d) => d && d.path === f.path);
    const details = el("details", { class: `diff-file ${f.change}`, "data-path": f.path }, [
      el("summary", {}, [el("span", { class: "diff-mark", text: MARK[f.change] ?? "~" }), el("span", { class: "mono", text: f.path })]),
    ]);
    if (edits.length) {
      const pre = el("pre", { class: "tx-pre tx-diff" });
      for (const d of edits) {
        for (const line of d?.lines ?? []) pre.append(el("span", { class: line.sign === "+" ? "add" : "del", text: `${line.sign} ${line.text}` }), "\n");
        pre.append("\n");
      }
      details.append(pre);
    } else {
      details.append(el("p", { class: "muted", text: f.change === "delete" ? "Deleted." : "Written whole; the transcript holds no line diff." }));
    }
    box.append(details);
  }
  return box;
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  void app;
}
