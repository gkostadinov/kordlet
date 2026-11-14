// A small, safe Markdown renderer for agent and owner text: everything is escaped first, then a fixed subset is
// recognised (paragraphs, headings, lists, fenced and inline code, bold, italic, http(s) links). No raw HTML passes.

/** @param {string} s */
export function escapeHtml(s) {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c] ?? c);
}

/** Bold and italic on already-escaped text. @param {string} s */
function emphasis(s) {
  return s.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>").replace(/(^|[^*])\*([^*\s][^*]*)\*/g, "$1<em>$2</em>");
}

/** Inline markup on already-escaped text. @param {string} s */
function inline(s) {
  // Code first, then links, each set aside whole, so no later rule reaches inside a code span or an href.
  /** @type {string[]} */
  const codes = [];
  let out = s.replace(/`([^`]+)`/g, (_, code) => {
    codes.push(code);
    return `\u0000${codes.length - 1}\u0000`;
  });
  /** @type {string[]} */
  const links = [];
  out = out.replace(/\[([^\]]+)\]\((https?:\/\/[^\s)\u0000\u0001]+)\)/g, (_, text, url) => {
    links.push(`<a href="${url}" rel="noopener noreferrer" target="_blank">${emphasis(text)}</a>`);
    return `\u0001${links.length - 1}\u0001`;
  });
  out = emphasis(out);
  out = out.replace(/\u0001(\d+)\u0001/g, (_, i) => links[Number(i)]);
  return out.replace(/\u0000(\d+)\u0000/g, (_, i) => `<code>${codes[Number(i)]}</code>`);
}

/**
 * Renders Markdown to HTML that is safe to insert.
 * @param {string} text
 */
export function renderMarkdown(text) {
  // The two characters `inline` uses as placeholders never come from the text itself.
  const lines = escapeHtml(text.replace(/\r\n/g, "\n").replace(/[\u0000\u0001]/g, "")).split("\n");
  /** @type {string[]} */
  const out = [];
  /** @type {string[]} */
  let para = [];
  /** @type {null | "ul" | "ol"} */
  let list = null;
  const flush = () => {
    if (para.length) out.push(`<p>${inline(para.join(" "))}</p>`);
    para = [];
  };
  const close = () => {
    if (list) out.push(`</${list}>`);
    list = null;
  };
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (line.startsWith("```")) {
      flush();
      close();
      const body = [];
      i++;
      while (i < lines.length && !lines[i].startsWith("```")) body.push(lines[i++]);
      out.push(`<pre><code>${body.join("\n")}</code></pre>`);
      continue;
    }
    const heading = /^(#{1,4})\s+(.*)$/.exec(line);
    const bullet = /^\s*[-*]\s+(.*)$/.exec(line);
    const numbered = /^\s*\d+[.)]\s+(.*)$/.exec(line);
    if (heading) {
      flush();
      close();
      const level = heading[1].length + 2;
      out.push(`<h${level}>${inline(heading[2])}</h${level}>`);
    } else if (bullet || numbered) {
      flush();
      const kind = bullet ? "ul" : "ol";
      if (list !== kind) {
        close();
        out.push(`<${kind}>`);
        list = kind;
      }
      out.push(`<li>${inline((bullet ?? numbered)?.[1] ?? "")}</li>`);
    } else if (line.trim() === "") {
      flush();
      close();
    } else {
      close();
      para.push(line.trim());
    }
  }
  flush();
  close();
  return out.join("\n");
}
