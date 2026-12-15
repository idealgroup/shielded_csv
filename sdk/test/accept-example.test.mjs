import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";
import { temp } from "./source.mjs";

// The payout button of examples/accept.html, run as the page runs it, with a
// stand-in for the page and the wallet: each payout must keep its own intent
// until its own outcome is known, also across a reload, or a retry could pay
// it twice.

function page() {
  const elements = new Map();
  const element = (id) => {
    if (!elements.has(id)) elements.set(id, { id, value: "", textContent: "", href: "", listeners: {}, addEventListener(type, listener) { this.listeners[type] = listener; } });
    return elements.get(id);
  };
  return { getElementById: element, element };
}

// A stand-in for the page's localStorage; the same one across loads is the
// same browser after a reload.
function storage() {
  const items = new Map();
  return {
    getItem: (key) => (items.has(key) ? items.get(key) : null),
    setItem: (key, value) => void items.set(key, String(value)),
    removeItem: (key) => void items.delete(key),
    items,
  };
}

async function loadExample(t, localStorage = storage()) {
  const html = fs.readFileSync(new URL("../examples/accept.html", import.meta.url), "utf8");
  const script = html.match(/<script type="module">([\s\S]*?)<\/script>/)[1];
  const transfers = [];
  const wallet = {
    on: () => {},
    getBalance: async () => ({ balance: 0 }),
    // The receiver's text is its address here.
    parseInvoice: (text) => ({ address: text }),
    // Each call waits until the test answers it.
    transfer: (params) =>
      new Promise((resolve, reject) => {
        transfers.push({ params, resolve, reject });
      }),
  };
  const document = page();
  globalThis.document = document;
  globalThis.window = {};
  globalThis.localStorage = localStorage;
  globalThis.__acceptExampleSdk = {
    ShieldedWallet: { initialize: async () => ({ wallet, mnemonic: undefined }) },
    ShieldedWalletEvent: {},
  };
  const source = script.replace(/^import \{ ShieldedWallet, ShieldedWalletEvent \} from "[^"]+";$/m, "const { ShieldedWallet, ShieldedWalletEvent } = globalThis.__acceptExampleSdk;");
  assert.notEqual(source, script, "the example imports the SDK as this test expects");
  const dir = temp();
  t.after(() => {
    fs.rmSync(dir, { recursive: true, force: true });
    delete globalThis.document;
    delete globalThis.__acceptExampleSdk;
    delete globalThis.window;
    delete globalThis.localStorage;
  });
  const file = path.join(dir, "accept.mjs");
  fs.writeFileSync(file, source);
  await import(pathToFileURL(file).href);
  // A press's promise settles once its transfer is answered.
  const press = async (to) => {
    document.element("to").value = to;
    await document.element("payout").listeners.click();
  };
  const tick = () => new Promise((resolve) => setImmediate(resolve));
  const status = () => document.element("status").textContent;
  return { transfers, press, tick, status };
}

const unknown = () => Object.assign(new Error("no answer"), { paymentOutcome: "unknown" });

test("a payout settling does not take the intent of another still under way", async (t) => {
  const { transfers, press, tick } = await loadExample(t);
  const a = press("alice");
  const b = press("bob");
  await tick();
  assert.equal(transfers.length, 2);
  transfers[0].resolve({});
  await a;
  // Bob's payout has no answer: tried again, it is the same payout.
  transfers[1].reject(unknown());
  await b;
  const retry = press("bob");
  await tick();
  assert.equal(transfers.length, 3);
  assert.equal(transfers[2].params.intent, transfers[1].params.intent);
  transfers[2].resolve({});
  await retry;
  // Settled, a new payout to Bob is a new intent.
  press("bob");
  await tick();
  assert.notEqual(transfers[3].params.intent, transfers[1].params.intent);
  transfers[3].resolve({});
});

test("a payout under way is not started again, and is retried under its intent", async (t) => {
  const { transfers, press, tick, status } = await loadExample(t);
  const first = press("alice");
  await tick();
  press("alice");
  await tick();
  assert.equal(transfers.length, 1);
  assert.match(status(), /under way/);
  transfers[0].reject(unknown());
  await first;
  const retry = press("alice");
  await tick();
  assert.equal(transfers.length, 2);
  assert.equal(transfers[1].params.intent, transfers[0].params.intent);
  // Made, though the call failed after: the payout is settled, and the next one is new.
  transfers[1].reject(Object.assign(new Error("made, then failed"), { paymentOutcome: "made" }));
  await retry;
  press("alice");
  await tick();
  assert.notEqual(transfers[2].params.intent, transfers[0].params.intent);
  transfers[2].resolve({});
});

test("a payout whose answer was lost is the same payout after a reload", async (t) => {
  const localStorage = storage();
  // The wallet's side: an intent is paid once, and paid again it is refused.
  const paid = new Set();
  const answer = (transfer) => {
    if (paid.has(transfer.params.intent)) return transfer.reject(Object.assign(new Error("paid before"), { paymentOutcome: "paid-before" }));
    paid.add(transfer.params.intent);
    transfer.resolve({});
  };
  const before = await loadExample(t, localStorage);
  const first = before.press("alice");
  await before.tick();
  assert.equal(before.transfers.length, 1);
  // Paid, but the answer is lost.
  paid.add(before.transfers[0].params.intent);
  before.transfers[0].reject(unknown());
  await first;
  // A reload: the page starts again with the same storage.
  const after = await loadExample(t, localStorage);
  const retry = after.press("alice");
  await after.tick();
  assert.equal(after.transfers.length, 1);
  assert.equal(after.transfers[0].params.intent, before.transfers[0].params.intent);
  answer(after.transfers[0]);
  await retry;
  assert.equal(paid.size, 1);
  assert.match(after.status(), /already made/);
  // Settled, it is forgotten, and the next payout to Alice is new.
  assert.equal(localStorage.items.size, 0);
  after.press("alice");
  await after.tick();
  assert.notEqual(after.transfers[1].params.intent, before.transfers[0].params.intent);
  after.transfers[1].resolve({});
});

test("a payout made is said so, though its saved intent cannot be removed", async (t) => {
  const localStorage = storage();
  localStorage.removeItem = () => {
    throw new Error("the storage refused");
  };
  const { transfers, press, tick, status } = await loadExample(t, localStorage);
  const paying = press("alice");
  await tick();
  transfers[0].resolve({});
  await paying;
  assert.equal(transfers.length, 1);
  assert.match(status(), /Paid out/);
});
