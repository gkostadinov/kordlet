// The attachments of a message already sent: an image as a thumbnail, a PDF as a chip with its name and size. The
// owner routes need the app's credentials, so a file is fetched with them and shown from a blob URL; clicking one
// opens that blob in a new tab.

import { el } from "../shell/index.js";
import { fetchBlob, formatSize } from "./attachments.js";
import { DOCUMENT, icon } from "./tray.js";

/**
 * The blob URLs made for one draft's files, one per file however often it is drawn.
 * @param {{fetchBlob?: typeof fetchBlob}} [o]
 */
export function createBlobCache(o = {}) {
  const get = o.fetchBlob ?? fetchBlob;
  /** @type {Map<string, Promise<string>>} */
  const urls = new Map();
  return {
    /** @param {string} draftId @param {import("./attachments.js").AttachmentRef} ref @returns {Promise<string>} */
    url(draftId, ref) {
      const key = `${draftId}/${ref.id}`;
      let pending = urls.get(key);
      if (!pending) {
        pending = get(draftId, ref).then((blob) => URL.createObjectURL(blob));
        // A failure is not kept: drawing it again tries again.
        pending.catch(() => urls.delete(key));
        urls.set(key, pending);
      }
      return pending;
    },
    release() {
      for (const pending of urls.values()) pending.then((u) => URL.revokeObjectURL(u), () => {});
      urls.clear();
    },
  };
}

/**
 * The attachments of one message.
 * @param {string} draftId @param {import("./attachments.js").AttachmentRef[]} refs
 * @param {ReturnType<typeof createBlobCache>} cache @param {(text: string) => void} report says what went wrong
 */
export function renderSent(draftId, refs, cache, report) {
  /** Opens a file in a new tab. The tab is opened at once, inside the click, so that it is not taken for a pop-up. @param {import("./attachments.js").AttachmentRef} ref */
  async function open(ref) {
    const tab = window.open("", "_blank");
    if (tab) tab.opener = null;
    try {
      const url = await cache.url(draftId, ref);
      if (tab) tab.location.href = url;
      else window.open(url, "_blank");
    } catch (e) {
      tab?.close();
      report(e instanceof Error ? e.message : String(e));
    }
  }

  const list = el("ul", { class: "sent-atts", "aria-label": "Attachments" });
  for (const ref of refs) {
    const label = `Open ${ref.name} in a new tab`;
    const size = formatSize(ref.size);
    if (ref.kind === "image") {
      const frame = el("span", { class: "sent-frame", "data-loading": "" });
      const button = el("button", { type: "button", class: "sent-thumb", "aria-label": `${label} (${size})`, title: ref.name }, [frame]);
      button.addEventListener("click", () => void open(ref));
      cache.url(draftId, ref).then(
        (url) => {
          frame.replaceChildren(el("img", { src: url, alt: ref.name }));
          frame.removeAttribute("data-loading");
        },
        (e) => {
          frame.removeAttribute("data-loading");
          frame.setAttribute("data-failed", "");
          frame.replaceChildren(el("span", { class: "sent-missing", text: "Preview unavailable" }));
          frame.title = e instanceof Error ? e.message : String(e);
        },
      );
      list.append(el("li", { class: "sent-item sent-image" }, [button, el("span", { class: "sent-caption", text: `${ref.name} · ${size}` })]));
    } else {
      const chip = el("button", { type: "button", class: "sent-chip", "aria-label": `${label} (${size})`, title: ref.name }, [
        icon(DOCUMENT),
        el("span", { class: "sent-name", text: ref.name }),
        el("span", { class: "sent-size", text: size }),
      ]);
      chip.addEventListener("click", () => void open(ref));
      list.append(el("li", { class: "sent-item sent-pdf" }, [chip]));
    }
  }
  return list;
}
