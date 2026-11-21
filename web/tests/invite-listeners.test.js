import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import { build } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act, useState } from "react";
import { inviteLink, readInviteLink, rememberInviteSignIn } from "../client/src/invites.js";
import { readTipBatch } from "../client/src/tip-batch.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test/" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.location = dom.window.location;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const { outputFiles } = await build({
  stdin: {
    contents: 'export * from "../client/src/invite-listeners.jsx"; export * from "../client/src/tip-batch.jsx";',
    resolveDir: new URL(".", import.meta.url).pathname,
  },
  bundle: true, write: false, format: "cjs", platform: "node", jsx: "automatic",
  packages: "external", external: ["react/jsx-runtime"],
  plugins: [{
    name: "plain-buttons",
    setup(build) {
      build.onResolve({ filter: /\/press-depth$/ }, () => ({ path: "button", namespace: "test" }));
      build.onLoad({ filter: /.*/, namespace: "test" }, () => ({
        loader: "jsx",
        contents: "export const PressDepth = ({children, ...props}) => <button {...props}>{children}</button>;",
      }));
    },
  }],
});
const components = { exports: {} };
new Function("module", "require", outputFiles[0].text)(components, require);
const { InviteListeners, JoinInvite, TipBatch } = components.exports;
const id = "ab".repeat(16);

async function mount(t, element) {
  const panel = document.createElement("div");
  document.body.append(panel);
  const root = createRoot(panel);
  t.after(async () => {
    await act(async () => root.unmount());
    panel.remove();
  });
  await act(async () => root.render(element));
  return {
    panel,
    async click(label) {
      const button = [...panel.querySelectorAll("button")].find((b) => b.textContent === label || b.ariaLabel === label);
      assert.ok(button, label);
      assert.equal(button.disabled, false, label);
      await act(async () => button.click());
    },
    async amount(value) {
      const input = panel.querySelector('input[aria-label="Sats per person"]');
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
      });
    },
  };
}

test("an invitation opens publicly and a callback requires a sign-in started in the same tab", () => {
  const url = new URL(inviteLink("https://wallet.test/?details=private#join_code=secret", id));
  assert.equal(url.search, "");
  assert.equal(url.hash, `#invite=${id}`);
  const storage = window.sessionStorage;
  const hash = url.hash + "&signup=verified&join_code=verified-code";
  assert.equal(readInviteLink(hash, storage).code, null);
  rememberInviteSignIn(storage, id);
  assert.equal(readInviteLink(hash, storage).code, "verified-code");
  assert.equal(readInviteLink(hash, storage).code, null);
});

test("a verified listener joins only after tapping Join tip list", async (t) => {
  const joins = [];
  const api = { status: async () => {}, join: async (...args) => joins.push(args) };
  const { panel, click } = await mount(t, React.createElement(JoinInvite, { api, invite: { id, code: "verified-code" } }));
  assert.deepEqual(joins, []);
  await click("Join tip list");
  assert.deepEqual(joins, [[id, "verified-code"]]);
  assert.match(panel.textContent, /You’re signed up/);
});

test("the host closes signups, removes a recipient and confirms the shown total", async (t) => {
  const signups = [
    { user_id: "7", handle: "alice", name: "Alice" },
    { user_id: "8", handle: "bob", name: "Bob" },
    { user_id: "9", handle: "cara", name: "Cara" },
  ];
  const actions = [];
  const lookedUp = [];
  const sends = [];
  let draft;
  const wallet = {
    hostInvite: async (action) => {
      actions.push(action);
      return { saved: { id }, review: { count: signups.length, closed: action === "close", signups: action === "close" ? signups : [] } };
    },
    loadTipBatch: async () => ({ draft, ids: [], delivery: [] }),
    resolve: async (handle) => {
      lookedUp.push(handle);
      // Alice's old handle now maps to a different account.
      return handle === "alice" ? { registered: true, user_id: "100", address: "11".repeat(32) } : { registered: false };
    },
    batchLimits: async () => ({ balance: 100, escrows: 5 }),
    saveTipBatch: async (value) => {
      readTipBatch(JSON.stringify({ draft: value, install: null }));
      draft = value;
    },
    sendTipBatch: async (value) => { sends.push(value); return [1, 2]; },
  };
  function Host() {
    const [invite, setInvite] = useState(null);
    return invite ? React.createElement(TipBatch, { names: wallet, invite, onPaid() {} })
      : React.createElement(InviteListeners, { names: wallet, onReview: setInvite });
  }
  const { panel, click, amount } = await mount(t, React.createElement(Host));
  assert.equal(panel.querySelector("input").value, `https://wallet.test/#invite=${id}`);
  await click("Close signups");
  assert.deepEqual(actions, ["review", "close"]);
  assert.deepEqual(sends, []);
  await click("Remove @bob");
  await click("Review 2 tips");
  await amount("10");
  await click("Review tips");
  assert.match(panel.textContent, /2 recipients · 20 sats total/);
  assert.match(panel.textContent, /10 sats per person/);
  assert.deepEqual(lookedUp, ["alice", "cara"]);
  assert.deepEqual(sends, []);
  await click("Send tips");
  assert.equal(sends[0].id, id);
  assert.deepEqual(sends[0].recipients.map(({ user_id, route }) => [user_id, route]), [
    ["7", "escrow"], ["9", "escrow"],
  ]);
  assert.match(panel.textContent, /wallet created all 2 tips/);
});
