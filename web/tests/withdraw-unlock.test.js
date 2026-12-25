import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import { buildSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";

// The unlock step at a gate that asks for a sign-in, as the app draws it.
const dom = new JSDOM("<body></body>", { url: "https://wallet.test", pretendToBeVisual: true });
for (const name of ["HTMLElement", "SVGElement", "Element", "Node", "getComputedStyle", "requestAnimationFrame", "cancelAnimationFrame"]) globalThis[name] ??= dom.window[name];
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
globalThis.ResizeObserver ??= class { observe() {} disconnect() {} };
dom.window.matchMedia = globalThis.matchMedia ??= () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
const { createRoot } = await import("react-dom/client");
const built = buildSync({
  entryPoints: [new URL("../client/src/withdraw-unlock.jsx", import.meta.url).pathname], bundle: true, write: false, format: "cjs",
  jsx: "transform", jsxFactory: "React.createElement", jsxFragment: "React.Fragment", external: ["react", "react-dom", "motion/react", "motion"],
  banner: { js: "const React = require('react');" }, logLevel: "silent",
});
const module = { exports: {} };
new Function("require", "module", "exports", built.outputFiles[0].text)(createRequire(import.meta.url), module, module.exports);
const { SignInUnlock } = module.exports;

const gate = { issuer: "b", epoch: "one", key: "k", tokens: 1, require: ["@ShieldedCSV"], signin: { issuer: "https://faucet.example", post: true } };
const POST = "https://x.com/alice/status/1";
const settle = () => act(async () => { await new Promise((resolve) => setImmediate(resolve)); });

async function shown(props = {}) {
  const host = document.body.appendChild(document.createElement("div"));
  const root = createRoot(host);
  const did = [];
  const all = {
    gate, code: "shielded-0123456789ab", l1: "mainnet", offered: async () => ({ providers: ["x", "github"], waitDays: 7 }),
    onSignIn: async (...args) => { did.push(["sign in", ...args]); }, onUnlock: async (...args) => { did.push(["unlock", ...args]); return true; },
    onUnlocked: () => did.push(["unlocked"]), onLeaving: () => did.push(["leaving"]), explain: (e) => e.message, ...props,
  };
  await act(async () => root.render(React.createElement(SignInUnlock, all)));
  await settle();
  const button = (text) => [...host.querySelectorAll("button")].find((b) => b.textContent.includes(text));
  return {
    did, button, text: () => host.textContent,
    click: async (text) => { await act(async () => button(text).click()); await settle(); },
    type: async (value) => act(async () => {
      const input = host.querySelector("input");
      Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype, "value").set.call(input, value);
      input.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
    }),
    close: () => act(async () => root.unmount()),
  };
}

test("X is signed in with only once the post's link is given; GitHub needs none", async () => {
  const step = await shown();
  assert.equal(step.button("Sign in with X").disabled, true);
  assert.equal(step.button("Sign in with GitHub").disabled, false);
  assert.match(step.text(), /shielded-0123456789ab and @ShieldedCSV/);
  assert.match(step.text(), /7 days after its first sign-in/);
  assert.match(step.text(), /The operator sees which account you sign in with/);
  await step.type(POST);
  assert.equal(step.button("Sign in with X").disabled, false);
  await step.click("Sign in with X");
  assert.deepEqual(step.did, [["leaving"], ["sign in", "x", POST]]);
  await step.close();
});

test("a pass back in the tab that began it is used at once, with the post kept", async () => {
  const back = { provider: "x", pass: "aabb", post: POST, payment: null, auto: true, message: "" };
  const step = await shown({ back });
  assert.deepEqual(step.did, [["unlock", "x", POST, "aabb"], ["unlocked"]]);
  assert.doesNotMatch(step.text(), /aabb/, "the pass is never shown");
  await step.close();
  // In another tab it waits for the user.
  const other = await shown({ back: { ...back, auto: false } });
  assert.deepEqual(other.did, []);
  await other.click("Unlock withdrawals");
  assert.deepEqual(other.did, [["unlock", "x", POST, "aabb"], ["unlocked"]]);
  await other.close();
});

test("a refusal is said, and the pass kept only while it can still be used", async () => {
  const back = { provider: "x", pass: "aabb", post: POST, auto: true, message: "" };
  const refusing = (word) => shown({ back, onUnlock: async () => { throw Object.assign(new Error("prose"), word ? { accountRefusal: word } : {}); } });
  for (const [word, says, keeps, again] of [
    ["account_held", /held for review/, false, true],
    ["account_rejected", /cannot withdraw/, false, false],
    ["author_mismatch", /not by the X account/, true, true],
    ["pass_expired", /has expired/, false, true],
    [null, /prose/, true, true],
  ]) {
    const step = await refusing(word);
    assert.match(step.text(), says, word);
    assert.equal(!!step.button("Unlock withdrawals"), keeps, word);
    assert.equal(!!step.button("Sign in with X"), again, word);
    await step.close();
  }
});

test("a sign-in with no pass says why and offers another", async () => {
  const step = await shown({ back: { provider: "x", pass: null, post: POST, auto: false, message: "You can withdraw from tomorrow." } });
  assert.match(step.text(), /You can withdraw from tomorrow/);
  assert.deepEqual(step.did, []);
  assert.equal(step.button("Sign in with X").disabled, false, "the post is still there");
  await step.close();
});

test("with the account's one token used, no post or sign-in is offered", async () => {
  for (const props of [
    { used: true },
    { back: { provider: "github", pass: "aabb", auto: true, message: "" }, onUnlock: async () => false },
  ]) {
    const step = await shown(props);
    assert.match(step.text(), /This account has made its withdrawal/);
    assert.match(step.text(), /If a Lightning payment failed, you can try it again once its coins are back/);
    assert.equal(step.button(""), undefined);
    await step.close();
  }
  const returned = await shown({ used: true, onlyLightning: () => true });
  assert.match(returned.text(), /can now be made only over Lightning/);
  assert.match(returned.text(), /Send to a Lightning address or invoice instead/);
  assert.doesNotMatch(returned.text(), /has made its withdrawal/);
  await returned.close();
});
