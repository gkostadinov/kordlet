// COMPUTER-USE-EVIDENCE-01: screenshots from the agent's own session share the existing artifact store.
import { el } from "../shell/index.js";

/** @param {any} run */
export function sessionScreenshotEvidence(run) {
  const jobs = Array.isArray(run?.jobs) ? run.jobs : [];
  const head = [...jobs].reverse().map(job => job.result?.data?.git?.head).find(Boolean);
  const attempts = jobs.flatMap((/** @type {any} */ job) => [...(Array.isArray(job.attempt_history) ? job.attempt_history : []).map((/** @type {any} */ attempt) => ({ ...job, attempt: attempt.attempt ?? job.attempt, result: attempt.result })), job]);
  const seen = new Set();
  const collections = attempts.flatMap((/** @type {any} */ job) => {
    const collection = job.result?.data?.session_screenshots;
    if (!collection) return [];
    const receipts = (Array.isArray(collection.receipts) ? collection.receipts : []).filter((/** @type {any} */ r) => r?.kind === "screenshot" && r.observed?.label === "live_capture");
    const identity = `${job.id}|${receipts.length ? receipts.map((/** @type {any} */ r) => r.id).sort().join(",") : job.attempt}`;
    if (seen.has(identity)) return [];
    seen.add(identity);
    const images = receipts.flatMap((/** @type {any} */ receipt) => (Array.isArray(receipt.artifacts) ? receipt.artifacts : []).flatMap((/** @type {string} */ hash) => {
      // An earlier attempt's kept image is listed with its `attempt`; it belongs to that attempt only.
      const candidates = (Array.isArray(run.artifacts) ? run.artifacts : []).filter((/** @type {any} */ a) => a?.job_id === job.id && a.sha256 === hash && a.kind === "image" && (typeof receipt.observed.file !== "string" || a.name === receipt.observed.file));
      const artifact = candidates.find((/** @type {any} */ a) => a.attempt != null && a.attempt === job.attempt) ?? candidates.find((/** @type {any} */ a) => a.attempt == null);
      return artifact ? [{ artifact, receipt, stale: !!head && receipt.scope?.commit !== head }] : [];
    })).sort((/** @type {any} */ a, /** @type {any} */ b) => a.receipt.at_us - b.receipt.at_us || a.artifact.name.localeCompare(b.artifact.name));
    const kept = Number.isSafeInteger(collection.kept) && collection.kept >= 0 ? collection.kept : 0;
    // The counts are the step's record; `missing` says how many kept images this view cannot show beside them.
    return [{ job, ...collection, seen: Number.isSafeInteger(collection.seen) && collection.seen >= 0 ? collection.seen : 0, kept, skipped: Number.isSafeInteger(collection.skipped) && collection.skipped >= 0 ? collection.skipped : 0, images, missing: Math.max(0, kept - images.length) }];
  });
  return collections.sort((/** @type {any} */ a, /** @type {any} */ b) => (a.images[0]?.receipt.at_us ?? Infinity) - (b.images[0]?.receipt.at_us ?? Infinity));
}

/** What the view says when the step's record counts kept images it cannot list. @param {number} missing */
export function missingText(missing) {
  return `${missing} kept ${missing === 1 ? "screenshot is" : "screenshots are"} not available in this view. Screenshots are optional.`;
}

/** Bounded, authenticated same-origin evidence reads; image URLs never carry a credential. @param {any} artifact @param {string} runId @param {typeof fetch} [get] @param {AbortSignal} [signal] */
export async function fetchEvidenceImage(artifact, runId, get = fetch, signal) {
  if (artifact.run_id !== runId || !/^artifact-[a-f0-9]{32}$/.test(artifact.id) || artifact.kind !== "image" || !["image/png", "image/jpeg", "image/webp"].includes(artifact.mime)
    || !Number.isInteger(artifact.size) || artifact.size < 1 || artifact.size > 8 * 1024 * 1024 || !/^[a-f0-9]{64}$/.test(artifact.sha256)) throw new Error("This image has no verified preview metadata.");
  const response = await get(`/api/v1/artifacts/${encodeURIComponent(artifact.id)}/file`, { credentials: "same-origin", cache: "no-store", redirect: "error", signal });
  if (!response.ok || response.headers.get("content-type")?.split(";")[0] !== artifact.mime || Number(response.headers.get("content-length")) !== artifact.size || !response.headers.get("cache-control")?.includes("no-store")) throw new Error("The image could not be loaded privately.");
  if (!response.body) throw new Error("The image data is unavailable.");
  const reader = response.body.getReader();
  /** @type {Uint8Array[]} */
  const chunks = [];
  let length = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      length += value.byteLength;
      if (length > artifact.size) { await reader.cancel(); throw new Error("The image size does not match its receipt."); }
      chunks.push(value);
    }
  } finally { reader.releaseLock(); }
  if (length !== artifact.size) throw new Error("The image size does not match its receipt.");
  const bytes = new Uint8Array(length);
  let offset = 0;
  for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
  const digest = [...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))].map(x => x.toString(16).padStart(2, "0")).join("");
  if (digest !== artifact.sha256) throw new Error("The image checksum does not match its receipt.");
  return new Blob([bytes.buffer], { type: artifact.mime });
}

/** @param {import("../../app.js").App} app */
export function evidencePanel(app) {
  const box = el("section", { class: "session-evidence", "aria-label": "Session screenshots" });
  let closed = false, drawn = "", load = 0;
  const abort = new AbortController();
  /** @type {Set<string>} */
  const urls = new Set();
  function release() { for (const url of urls) URL.revokeObjectURL(url); urls.clear(); }
  /** @param {any} run */
  function set(run) {
    const key = JSON.stringify([run?.id, run?.jobs?.map((/** @type {any} */ j) => [j.id, j.result?.data?.git, j.result?.data?.session_screenshots, j.attempt_history]), run?.artifacts]);
    if (key === drawn) return;
    drawn = key;
    release();
    const collections = sessionScreenshotEvidence(run);
    box.replaceChildren(el("h3", { text: "Session screenshots · advisory" }), el("p", { class: "muted", text: "Returned by the agent’s own tools during its session. These are not independent captures and do not prove checks passed." }));
    if (!collections.length) box.append(el("p", { class: "muted", text: "No session screenshots recorded. Screenshots are optional." }));
    for (const collection of collections) {
      const group = el("section", { class: "session-evidence-step" }, [el("h4", { text: `${collection.job.stage} · attempt ${collection.job.attempt}` }), el("p", { class: "session-evidence-counts", text: `${collection.seen} seen · ${collection.kept} kept · ${collection.skipped} skipped` })]);
      if (collection.missing) group.append(el("p", { class: "muted session-evidence-missing", text: missingText(collection.missing) }));
      else if (!collection.images.length) group.append(el("p", { class: "muted", text: "No session screenshots kept. Screenshots are optional." }));
      const list = el("ol", { class: "session-evidence-images", "aria-label": "Screenshots in session time order" });
      for (const { artifact, receipt, stale } of collection.images) {
        const date = new Date(receipt.at_us / 1000);
  const time = Number.isFinite(date.getTime()) ? date.toISOString() : "Time unavailable";
        const details = el("details", { class: "session-evidence-receipt" }, [el("summary", { text: `Receipt ${receipt.id.slice(0, 12)} · live_capture` }), el("pre", { text: JSON.stringify(receipt, null, 2) })]);
        const preview = el("div", { class: "session-evidence-preview" });
        const button = el("button", { type: "button", text: "View image", "aria-label": `View ${artifact.name}` });
        button.addEventListener("click", async () => {
          button.setAttribute("disabled", "");
          const request = new AbortController();
          const stop = () => request.abort();
          abort.signal.addEventListener("abort", stop);
          const timeout = setTimeout(stop, 15000);
          try {
            const blob = await fetchEvidenceImage(artifact, run.id, fetch, request.signal);
            if (closed || drawn !== key) return;
            const url = URL.createObjectURL(blob); urls.add(url);
            preview.replaceChildren(el("img", { src: url, alt: `Session screenshot: ${artifact.name}` }), el("p", { class: "muted", text: "Image checksum verified." }));
            button.hidden = true;
          } catch (e) {
            if (!closed) preview.textContent = e instanceof Error ? e.message : "Image unavailable";
            button.removeAttribute("disabled");
          } finally { clearTimeout(timeout); abort.signal.removeEventListener("abort", stop); }
        });
        list.append(el("li", {}, [el("h5", { text: artifact.name }), el("p", { text: `${time} · ${receipt.observed.tool ?? "Tool unavailable"} · ${receipt.observed.requested_level ?? "Level unavailable"}` }), el("p", { class: stale ? "evidence-stale" : "muted", text: stale ? "Stale · source head has changed" : "Recorded for this source head" }), el("code", { text: `Source: ${receipt.scope?.commit ?? "Unavailable"}` }), details, el("p", { class: "muted", text: receipt.not_established }), button, preview]));
      }
      group.append(list); box.append(group);
    }
  }
  set(null);
  return { el: box, set, destroy() { closed = true; abort.abort(); release(); },
    /** @param {string} id */
    async load(id) { const current = ++load; try { const run = await app.api.call("GET", `/api/v1/runs/${encodeURIComponent(id)}`); if (!closed && current === load) set(run); } catch { if (!closed && current === load) box.replaceChildren(el("h3", { text: "Session screenshots · advisory" }), el("p", { class: "muted", text: "Session evidence is unavailable. Screenshots are optional." })); } },
  };
}
