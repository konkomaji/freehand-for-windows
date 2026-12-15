// Run with: node --test tests/web/md_fence.test.js
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const context = { document: {}, window: {}, navigator: {} };
vm.createContext(context);
vm.runInContext(fs.readFileSync(path.join(__dirname, "../../assets/web/md.js"), "utf8"), context);
const markdown = (src) => vm.runInContext("markdown", context)(src);
const blocks = (html) => (html.match(/<pre/g) || []).length;

test("a fence line with a language inside a code block does not close it", () => {
  const html = markdown("```\n```python\nprint(1)\n```\n\nafter");
  assert.strictEqual(blocks(html), 1);
  assert.ok(html.includes("print(1)") && html.includes("after"));
});

test("a shorter fence does not close a longer one, a matching one does", () => {
  assert.strictEqual(blocks(markdown("````\na\n```\nb\n````\n")), 1);
  const html = markdown("```\ncode\n```\n\ntext");
  assert.strictEqual(blocks(html), 1);
  assert.ok(html.includes("text"));
});

test("an unclosed fence runs to the end", () => {
  assert.strictEqual(blocks(markdown("```js\nlet a = 1;\n")), 1);
});
