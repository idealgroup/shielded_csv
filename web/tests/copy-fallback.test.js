import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";

// The real copy hook: its second try comes after a wait for the first to
// fail, and by then the text may no longer be what the caller offers.
const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const source = readFileSync(new URL("../client/src/components/interior/copy-button.tsx", import.meta.url), "utf8");
const code = transformSync(source, { loader: "tsx", format: "cjs", jsx: "transform", jsxFactory: "React.createElement" }).code;
const module = { exports: {} };
const navigator = { clipboard: { writeText: async () => { throw new Error("denied"); } } };
new Function("require", "module", "exports", "React", "navigator", code)(
  (name) => (name === "react" ? React : { motion: {}, useReducedMotion: () => true }), module, module.exports, React, navigator);

test("a copy whose first try fails is tried again only for text still on offer", async () => {
  const fallback = [];
  document.execCommand = () => { fallback.push(document.querySelector("textarea").value); return true; };
  let copy;
  const root = createRoot(document.body.appendChild(document.createElement("div")));
  await act(async () => root.render(React.createElement(() => { copy = module.exports.useCopyToClipboard().copy; return null; })));
  let offered = "old-request";
  // The wallet is replaced while the first try is failing.
  let done;
  await act(async () => { done = copy("old-request", () => offered === "old-request"); offered = "new-request"; await done; });
  assert.equal(await done, false);
  assert.deepEqual(fallback, []);
  // Still on offer: the second try goes ahead, as it does with no check.
  await act(async () => { assert.equal(await copy("new-request", () => offered === "new-request"), true); });
  await act(async () => { assert.equal(await copy("anything"), true); });
  assert.deepEqual(fallback, ["new-request", "anything"]);
  // A caller with a check of its own: the second try is started by it,
  // or, where it refuses, not at all.
  await act(async () => { assert.equal(await copy("refused", () => true, async () => { throw new Error("not held"); }), false); });
  assert.deepEqual(fallback, ["new-request", "anything"]);
  await act(async () => { assert.equal(await copy("allowed", () => true, async (start) => start()), true); });
  assert.deepEqual(fallback, ["new-request", "anything", "allowed"]);
  // The view closes while the first try is failing: no second try.
  let late;
  await act(async () => { late = copy("new-request"); root.unmount(); await late; });
  assert.equal(await late, false);
  assert.deepEqual(fallback, ["new-request", "anything", "allowed"]);
});
