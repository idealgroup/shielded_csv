// One wallet on two devices of a profile (docs/chat-wallet.md, "One wallet
// on several devices"): Alice's laptop and phone share her wallet chat's
// update stream, each with its own storage. The phone opens the wallet with
// the 12 words; whichever device works holds it, the other follows its
// copy; payments in and out land once.
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { parseRequest } from "../xdc/bech32m.mjs";
import { Bridge, bundle, ensureNode, until } from "./harness.mjs";

const DEMO = 100;
let stopNode = () => {};
let bridge;
let laptop;
let phone;
let bob;
let words;
// Every call the apps made of the bridge: who, what, and for relays the kind.
const calls = [];

const balance = async (app) => (await app.call("getBalance")).available;
const mode = (app) => app.call("walletSyncMode");
const relays = (app, kind) => calls.filter((c) => c.app === app && c.call === "relay" && c.kind === kind).length;

before(async () => {
  stopNode = await ensureNode();
  bridge = new Bridge(await bundle("sync-wallet"));
  const answer = bridge.answer.bind(bridge);
  bridge.answer = (app, call, a) => {
    calls.push({ app, call, kind: a?.payload?.kind });
    return answer(app, call, a);
  };
  laptop = bridge.app("Alice");
  bob = bridge.app("Bob");
  await Promise.all([laptop.open(), bob.open()]);
  await Promise.all([laptop.call("createWallet"), bob.call("createWallet")]);
  words = await laptop.call("storedMnemonic");
  const read = (r) => parseRequest(r, "rscsv");
  await bob.call("contactCard");
  bridge.forwardCard(await bob.call("lastCard"), laptop, read);
  await laptop.call("contactCard");
  bridge.forwardCard(await laptop.call("lastCard"), bob, read);
  await until(async () => (await laptop.call("contacts")).length === 1 && (await bob.call("contacts")).length === 1, { timeout: 20000, what: "Alice and Bob to be contacts" });
}, { timeout: 120000 });

after(async () => {
  for (const app of [laptop, phone, bob]) await app?.close();
  stopNode();
});

test("a second device opens the chat's wallet with its 12 words and takes it over", { timeout: 90000 }, async () => {
  // The laptop's copy reaches the stream after its last change.
  await until(() => laptop.log.filter((u) => u.payload?.sync).length >= 2, { timeout: 15000, what: "the laptop's copy in the stream" });
  await until(async () => (await laptop.call("contacts")).length === 1, { what: "Bob in the laptop's contacts" });
  await new Promise((r) => setTimeout(r, 3000));
  phone = bridge.device(laptop);
  await phone.open();
  assert.equal(await phone.call("walletSynced"), true);
  await assert.rejects(phone.call("createWallet"), /12 words/);
  await assert.rejects(phone.call("unlockSynced", words.replace(/^\S+/, "zoo")), /do not open/);
  const cardsBefore = relays(laptop, "card") + relays(phone, "card");
  await phone.call("unlockSynced", words);
  assert.equal(await balance(phone), DEMO);
  assert.deepEqual((await phone.call("contacts")).map((c) => c.name), ["Bob"]);
  // Opening the app here claimed the wallet: the laptop, still open, hands
  // its last state over and follows.
  await until(async () => (await mode(phone)) === "active", { timeout: 15000, what: "the phone to hold the wallet" });
  await until(async () => (await mode(laptop)) === "follower", { timeout: 15000, what: "the laptop to follow" });
  // What the laptop handled (Bob's card, answered with Alice's) is not done again.
  await new Promise((r) => setTimeout(r, 3000));
  assert.equal(relays(laptop, "card") + relays(phone, "card"), cardsBefore, "no card sent again");
});

test("a payment in while the phone holds the wallet is credited once, and the laptop shows it", { timeout: 120000 }, async () => {
  await bob.call("payTo", laptop.addr, 4, "");
  await until(async () => (await balance(phone)) === DEMO + 4, { timeout: 60000, what: "the phone to be credited" });
  await until(async () => (await balance(laptop)) === DEMO + 4, { timeout: 20000, what: "the laptop to show the credit" });
  assert.equal(await mode(laptop), "follower");
  const received = (await phone.call("getHistory")).transfers.filter((t) => t.direction === "INCOMING");
  assert.equal(received.length, 1);
});

test("paying from the laptop takes the wallet back, and both devices agree after", { timeout: 150000 }, async (t) => {
  await laptop.call("payTo", bob.addr, 6, "");
  assert.equal(await mode(laptop), "active");
  await until(async () => (await mode(phone)) === "follower", { timeout: 15000, what: "the phone to follow" });
  await until(async () => (await balance(bob)) === DEMO - 4 + 6, { timeout: 60000, what: "Bob to be credited" });
  await until(async () => (await balance(phone)) === DEMO + 4 - 6, { timeout: 30000, what: "the phone to show the payment" });
  const sent = (await phone.call("getHistory")).transfers.filter((t) => t.direction === "OUTGOING");
  assert.equal(sent.length, 1);
  // Closed and opened again, the phone takes the wallet over from the
  // laptop's latest copy, with nothing lost.
  await phone.close();
  await phone.open();
  await phone.call("unlockStored");
  await until(async () => (await mode(phone)) === "active", { timeout: 15000, what: "the reopened phone to hold the wallet" });
  assert.equal(await balance(phone), DEMO + 4 - 6);
  await until(async () => (await mode(laptop)) === "follower", { timeout: 15000, what: "the laptop to follow again" });
  // Every copy fits a webxdc update (the host's limit is 100 KiB).
  const sizes = laptop.log.filter((u) => u.payload?.sync).map((u) => JSON.stringify({ payload: u.payload }).length);
  t.diagnostic(`${sizes.length} sync updates, largest ${Math.max(...sizes)} bytes, smallest ${Math.min(...sizes)}`);
  assert.ok(Math.max(...sizes) < 100 * 1024);
});
