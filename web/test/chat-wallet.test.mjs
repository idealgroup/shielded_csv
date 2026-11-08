// The chat wallet's payment flow end to end: two apps, the bridge between
// them, the local node under them. What the unit tests of the wallet and
// the bridge cannot see: the app's own orchestration, its cycles and their
// timing, and the hand-over of a proof from the payer's app to the payee's.
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { parseRequest } from "../xdc/bech32m.mjs";
import { Bridge, bundle, ensureNode, sleep, until } from "./harness.mjs";

const DEMO = 100;
let stopNode = () => {};
let bridge;
let alice;
let bob;

before(async () => {
  stopNode = await ensureNode();
  bridge = new Bridge(await bundle());
  alice = bridge.app("Alice");
  bob = bridge.app("Bob");
  await Promise.all([alice.open(), bob.open()]);
  // Fresh wallets, funded by the demo issuance.
  const log = (s) => process.env.DEBUG && console.error(`[test] ${s}`);
  await Promise.all([alice.call("createWallet"), bob.call("createWallet")]);
  log("wallets made");
  assert.equal(await balance(alice), DEMO);
  assert.equal(await balance(bob), DEMO);
  // Each one's card, forwarded by the other to their wallet: contacts both
  // ways, each holding a spare request of the other's to pay by while the
  // other's app is closed.
  const read = (r) => parseRequest(r, "rscsv");
  await bob.call("contactCard");
  log("bob's card minted");
  bridge.forwardCard(await bob.call("lastCard"), alice, read);
  await alice.call("contactCard");
  log("alice's card minted");
  bridge.forwardCard(await alice.call("lastCard"), bob, read);
  await until(async () => spare(alice, bob.addr), { timeout: 10000, what: "Bob's spare in Alice's wallet" });
}, { timeout: 120000 });

after(async () => {
  await bridge?.closeAll();
  stopNode();
});

const balance = async (app) => (await app.call("getBalance")).available;

// The spare request a wallet holds for a contact, from its storage.
async function spare(app, addr) {
  const contacts = JSON.parse((await app.call("storageGet", "glass_chat_contacts")) || "{}");
  return contacts[addr]?.spare ?? null;
}

test("a second device of the same profile cannot make a second wallet in the chat", { timeout: 60000 }, async () => {
  const phone = bridge.device(alice);
  await phone.open();
  try {
    // The chat holds the wallet's copy: the words open it there instead.
    await assert.rejects(phone.call("createWallet"), /12 words/);
    assert.equal(await phone.call("hasStoredWallet"), false);
    assert.equal(await phone.call("walletSynced"), true);
  } finally {
    await phone.close();
    alice.stream.devices.delete(phone);
  }
});

test("a payment is handed over within seconds while the payer's app stays open", { timeout: 90000 }, async () => {
  const sent = Date.now();
  await alice.call("payTo", bob.addr, 5, "");
  // The app chases the payment: its proof reaches Bob's wallet while a
  // person is still looking at the sent row.
  await until(() => alice.events.some((e) => e.type === "payment_delivered"), { timeout: 20000, every: 200, what: "Alice's app to hand the proof over" });
  assert.ok(Date.now() - sent < 20000, "handed over within 20 s");
  await alice.close();
  await until(async () => (await balance(bob)) === DEMO + 5, { timeout: 40000, what: "Bob to be credited" });
});

test("a payment left behind by closing at once is handed over at the next open", { timeout: 120000 }, async () => {
  await alice.open();
  await alice.call("unlockStored");
  // Bob's wallet sent a fresh card back on crediting, so Alice holds a
  // spare again; without one her wallet would ask Bob's, which is open.
  await until(async () => spare(alice, bob.addr), { timeout: 30000, what: "a fresh spare from Bob" }).catch(() => {});
  await alice.call("payTo", bob.addr, 7, "");
  await alice.close();
  // Only the payer's app can hand the proof over: with it closed, nothing
  // reaches Bob, however long the ledger has the payment.
  await sleep(15000);
  assert.equal(await balance(bob), DEMO + 5);
  await alice.open();
  await alice.call("unlockStored");
  await until(async () => (await balance(bob)) === DEMO + 12, { timeout: 40000, what: "Bob to be credited after Alice's reopen" });
  const sent = (await alice.call("getHistory")).transfers.filter((t) => t.direction === "OUTGOING");
  assert.equal(sent.length, 2);
  assert.ok(sent.every((t) => t.handed), "both payments handed over");
});

test("a backup restored into a fresh app brings the contacts and hands a left-behind payment over", { timeout: 120000 }, async () => {
  await alice.open();
  await alice.call("unlockStored");
  await until(async () => spare(alice, bob.addr), { timeout: 30000, what: "a fresh spare from Bob" }).catch(() => {});
  // Paid, backed up at once (the payment pending, its request on record),
  // and the app gone: the backup is all that is left of it.
  await alice.call("payTo", bob.addr, 3, "");
  const words = await alice.call("storedMnemonic");
  assert.ok((await alice.call("backupAge")).never, "no backup yet");
  await alice.call("saveBackup");
  const backup = alice.sent.findLast((m) => m.file?.name?.endsWith(".enc"));
  assert.ok(backup, "a backup file was sent to the chat");
  assert.deepEqual(await alice.call("backupAge"), { never: false, behind: 0 });
  await alice.close();
  // A new app on the same address, nothing in its storage.
  alice.storage = { local: {}, session: {} };
  await alice.open();
  await alice.call("restoreBackupBase64", backup.file.base64, backup.file.name, words);
  assert.ok(await spare(alice, bob.addr) !== undefined, "Bob is a contact again");
  assert.equal((await alice.call("contacts")).map((c) => c.name).join(), "Bob");
  await until(async () => (await balance(bob)) === DEMO + 15, { timeout: 40000, what: "Bob to be credited from the restored app" });
});
