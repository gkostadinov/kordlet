import { test } from "node:test";
import assert from "node:assert/strict";

import { renderMarkdown } from "./markdown.js";

test("emphasis never reaches inside a link's href", () => {
  const html = renderMarkdown("[t](https://h/**x**)");
  assert.equal(html, '<p><a href="https://h/**x**" rel="noopener noreferrer" target="_blank">t</a></p>');
  assert.equal(
    renderMarkdown("[a](https://h/*b*/c) and *d*"),
    '<p><a href="https://h/*b*/c" rel="noopener noreferrer" target="_blank">a</a> and <em>d</em></p>',
  );
});

test("emphasis still works in and around link text, and code stays code", () => {
  assert.equal(
    renderMarkdown("**[bold link](https://h/x)** and [**inner**](https://h/y)"),
    '<p><strong><a href="https://h/x" rel="noopener noreferrer" target="_blank">bold link</a></strong> and ' +
      '<a href="https://h/y" rel="noopener noreferrer" target="_blank"><strong>inner</strong></a></p>',
  );
  assert.equal(renderMarkdown("`**not bold**`"), "<p><code>**not bold**</code></p>");
});

test("escaping and the URL rules hold", () => {
  assert.equal(renderMarkdown("<b>x</b>"), "<p>&lt;b&gt;x&lt;/b&gt;</p>");
  assert.equal(renderMarkdown("[x](javascript:alert(1))"), "<p>[x](javascript:alert(1))</p>", "only http(s) links");
  assert.equal(
    renderMarkdown('[x](https://h/"onmouseover=1)'),
    '<p><a href="https://h/&quot;onmouseover=1" rel="noopener noreferrer" target="_blank">x</a></p>',
    "a quote stays escaped inside the href",
  );
});

test("placeholder characters in the text are dropped, never rendered as a missing link or code span", () => {
  const html = renderMarkdown("a \u00010\u0001 b \u00000\u0000 c");
  assert.equal(html.includes("undefined"), false);
  assert.match(html, /a 0 b 0 c/);
});
