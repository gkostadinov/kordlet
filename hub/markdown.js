// Generated from mobile/src/lib/markdown.ts; regenerate with node mobile/scripts/build-markdown.mjs.
const KordletMarkdown = (() => {
const exports = {};
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.safeHref = safeHref;
exports.summaryText = summaryText;
exports.inlineMarkdown = inlineMarkdown;
exports.parseMarkdown = parseMarkdown;
function safeHref(value) {
    const href = value.trim();
    if (href.length > 2048 || /[\u0000-\u0020\u007f\\]/.test(href))
        return null;
    try {
        const url = new URL(href);
        if (!["https:", "http:", "mailto:"].includes(url.protocol) || url.username || url.password)
            return null;
        if (url.protocol === "mailto:" && (!url.pathname || url.search || url.hash))
            return null;
        if (url.protocol !== "mailto:" && !url.hostname)
            return null;
        return url.href;
    }
    catch {
        return null;
    }
}
function summaryText(value) {
    const original = typeof value === "string" ? value : value == null ? "" : JSON.stringify(value);
    const candidate = original.trim().replace(/^```(?:json)?\s*\n([\s\S]*?)\n```$/i, "$1").trim();
    if (candidate.startsWith("{") && candidate.endsWith("}")) {
        try {
            const data = JSON.parse(candidate);
            if (data && typeof data.summary === "string" && data.summary.trim())
                return { text: data.summary, raw: JSON.stringify(data, null, 2) };
        }
        catch { /* Ordinary text remains unchanged. */ }
    }
    return { text: original, raw: null };
}
function inlineMarkdown(source, depth = 0) {
    if (depth > 8)
        return [{ type: "text", text: source }];
    const out = [];
    let plain = "", i = 0;
    const flush = () => { if (plain) {
        out.push({ type: "text", text: plain });
        plain = "";
    } };
    while (i < source.length) {
        if (source[i] === "\\" && /[\\`*_\[\]{}()#+.!|>~-]/.test(source[i + 1] || "")) {
            plain += source[i + 1];
            i += 2;
            continue;
        }
        if (source[i] === "`") {
            const marker = source.slice(i).match(/^`+/)[0], end = source.indexOf(marker, i + marker.length);
            if (end >= 0) {
                flush();
                out.push({ type: "code", text: source.slice(i + marker.length, end) });
                i = end + marker.length;
                continue;
            }
        }
        const image = source[i] === "!" && source[i + 1] === "[";
        if (image || source[i] === "[") {
            const start = i + (image ? 2 : 1), close = source.indexOf("](", start);
            if (close >= 0 && close - start < 1000) {
                let end = close + 2, nesting = 1;
                for (; end < source.length && end - close < 2200; end++) {
                    if (source[end] === "\\") {
                        end++;
                        continue;
                    }
                    if (source[end] === "(")
                        nesting++;
                    if (source[end] === ")" && --nesting === 0)
                        break;
                }
                if (nesting === 0) {
                    const label = source.slice(start, close), target = source.slice(close + 2, end).trim();
                    flush();
                    const href = image ? null : safeHref(target);
                    if (href)
                        out.push({ type: "link", href, children: inlineMarkdown(label, depth + 1).map((part) => part.type === "link" ? { type: "text", text: label } : part) });
                    else
                        out.push({ type: "text", text: image ? `[Image: ${label || "not loaded"}]` : source.slice(i, end + 1) });
                    i = end + 1;
                    continue;
                }
            }
        }
        const marker = source.startsWith("**", i) ? "**" : source.startsWith("__", i) ? "__" : source[i] === "*" ? "*" : source[i] === "_" && !/\w/.test(source[i - 1] || "") ? "_" : null;
        if (marker) {
            const end = source.indexOf(marker, i + marker.length);
            if (end > i + marker.length && !/^\s|\s$/.test(source.slice(i + marker.length, end))) {
                flush();
                out.push({ type: marker.length === 2 ? "strong" : "em", children: inlineMarkdown(source.slice(i + marker.length, end), depth + 1) });
                i = end + marker.length;
                continue;
            }
        }
        plain += source[i++];
    }
    flush();
    return out;
}
function cells(line) {
    const row = line.trim().replace(/^\|/, "").replace(/(?<!\\)\|$/, "");
    const result = [];
    let value = "", code = false;
    for (let i = 0; i < row.length; i++) {
        if (row[i] === "\\" && row[i + 1] === "|") {
            value += "|";
            i++;
        }
        else if (row[i] === "`") {
            code = !code;
            value += row[i];
        }
        else if (row[i] === "|" && !code) {
            result.push(value.trim());
            value = "";
        }
        else
            value += row[i];
    }
    result.push(value.trim());
    return result;
}
const listLine = (line) => line.match(/^( {0,12})([-+*]|\d{1,6}[.)])\s+(.*)$/);
const fenceLine = (line) => line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/);
const headingLine = (line) => line.match(/^ {0,3}(#{1,6})\s+(.+?)\s*#*$/);
const tableLine = (line) => line.includes("|") && cells(line).every((cell) => /^:?-{3,}:?$/.test(cell));
const startsBlock = (line) => !!(fenceLine(line) || headingLine(line) || listLine(line) || /^\s*>/.test(line) || /^ {0,3}(?:---+|\*\*\*+|___+)\s*$/.test(line));
function parseMarkdown(source, depth = 0) {
    if (depth > 6 || source.length > 100000)
        return [{ type: "paragraph", children: [{ type: "text", text: source }] }];
    const lines = source.replace(/\r\n?/g, "\n").split("\n"), blocks = [];
    let i = 0;
    while (i < lines.length) {
        const line = lines[i];
        if (!line.trim()) {
            i++;
            continue;
        }
        if (blocks.length >= 500) {
            blocks.push({ type: "paragraph", children: [{ type: "text", text: lines.slice(i).join("\n") }] });
            break;
        }
        const fence = fenceLine(line);
        if (fence) {
            const body = [], marker = fence[1];
            i++;
            while (i < lines.length) {
                const closing = fenceLine(lines[i]);
                if (closing && closing[1][0] === marker[0] && closing[1].length >= marker.length && !closing[2].trim()) {
                    i++;
                    break;
                }
                body.push(lines[i++]);
            }
            blocks.push({ type: "code", language: fence[2].trim().match(/^[\w+.#-]{1,30}/)?.[0] || "", text: body.join("\n") });
            continue;
        }
        const heading = headingLine(line);
        if (heading) {
            blocks.push({ type: "heading", level: heading[1].length, children: inlineMarkdown(heading[2]) });
            i++;
            continue;
        }
        if (/^ {0,3}(?:---+|\*\*\*+|___+)\s*$/.test(line)) {
            blocks.push({ type: "rule" });
            i++;
            continue;
        }
        if (/^\s*>/.test(line)) {
            const body = [];
            while (i < lines.length && /^\s*>/.test(lines[i]))
                body.push(lines[i++].replace(/^\s*> ?/, ""));
            blocks.push({ type: "quote", blocks: parseMarkdown(body.join("\n"), depth + 1) });
            continue;
        }
        if (i + 1 < lines.length && line.includes("|") && tableLine(lines[i + 1])) {
            const headers = cells(line).slice(0, 20).map((cell) => inlineMarkdown(cell)), rows = [];
            i += 2;
            while (i < lines.length && lines[i].trim() && lines[i].includes("|") && rows.length < 100) {
                const row = cells(lines[i++]);
                rows.push(headers.map((_, index) => inlineMarkdown(row[index] || "")));
            }
            blocks.push({ type: "table", headers, rows });
            continue;
        }
        const first = listLine(line);
        if (first) {
            const indent = first[1].length, ordered = /^\d/.test(first[2]), items = [];
            while (i < lines.length) {
                const current = listLine(lines[i]);
                if (!current || current[1].length !== indent || /^\d/.test(current[2]) !== ordered)
                    break;
                const body = [current[3]], padding = current[1].length + current[2].length + 1;
                i++;
                while (i < lines.length) {
                    const next = listLine(lines[i]);
                    if (next && next[1].length <= indent)
                        break;
                    if (!lines[i].trim()) {
                        if (i + 1 >= lines.length || (!listLine(lines[i + 1]) && !/^\s+\S/.test(lines[i + 1])))
                            break;
                        body.push("");
                        i++;
                        continue;
                    }
                    const spaces = lines[i].match(/^ */)[0].length;
                    if (spaces <= indent)
                        break;
                    body.push(lines[i].slice(Math.min(spaces, padding)));
                    i++;
                }
                items.push(parseMarkdown(body.join("\n"), depth + 1));
                if (!lines[i]?.trim()) {
                    const next = listLine(lines[i + 1] || "");
                    if (next && next[1].length === indent)
                        i++;
                }
            }
            blocks.push({ type: "list", ordered, start: ordered ? parseInt(first[2], 10) : 1, items });
            continue;
        }
        const body = [line];
        i++;
        while (i < lines.length && lines[i].trim() && !startsBlock(lines[i]) && !(lines[i].includes("|") && tableLine(lines[i + 1] || "")))
            body.push(lines[i++]);
        blocks.push({ type: "paragraph", children: inlineMarkdown(body.join("\n")) });
    }
    return blocks;
}

return exports;
})();
if (typeof module !== "undefined" && module.exports) module.exports = KordletMarkdown;
