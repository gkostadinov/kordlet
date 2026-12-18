// What the hub at / (`hub/`) sends for a new task's title (docs/kanban.md, AUTO-TITLE-01): only a title the owner
// typed, so a task without one gets the controller's placeholder and its plan can name it.

import { test } from "node:test";
import assert from "node:assert/strict";

import { createTask } from "../../../hub/actions.js";
import { setMock } from "../../../hub/api.js";

test("a new task sends a title only when the owner typed one", async () => {
  const posts = [];
  setMock({
    request(path, options) {
      if (options.method === "POST") posts.push([path, options.body]);
      if (path.startsWith("/board")) return { cards: [], brainstorms: [] };
      if (path === "/cards") return { card: { id: "card-1", project: "demo" } };
      return {};
    },
  });
  try {
    await createTask({ project: "demo", text: "Add a CSV export to the reports page.\nUsers ask for it weekly." });
    await createTask({ project: "demo", text: "Fix the header", title: "  Header  " });
    await createTask({ project: "demo", text: "Fix the footer", title: "   " });
    assert.equal(posts.length, 3);
    assert.ok(!("title" in posts[0][1]), JSON.stringify(posts[0][1]));
    assert.equal(posts[0][1].description, "Add a CSV export to the reports page.\nUsers ask for it weekly.");
    assert.equal(posts[1][1].title, "Header");
    assert.ok(!("title" in posts[2][1]));
  } finally {
    setMock(null);
  }
});
