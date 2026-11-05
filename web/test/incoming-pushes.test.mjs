// Exercise the production replay queue with fake storage and message
// handlers. The serial and pending payload follow the webxdc host's shape.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../client/src/client-wallet.js", import.meta.url), "utf8");
const start = source.indexOf('const PUSH_PENDING_KEY = ');
const end = source.indexOf('\nif (BRIDGE) {\n  bridge.onPush', start);
assert.ok(start >= 0 && end > start);
const production = source.slice(start, end);
const SEEN = "glass_push_seen";
const PENDING = "glass_chat_pending_pushes";
const proof = (serial) => ({ kind: "proof", box: `box-${serial}`, from_key: "b".repeat(64), from: "bob@test.invalid" });

function fixture({ stored = new Map(), locked = false, open, contacts = {}, answerAsk = async () => {}, extra = {} } = {}) {
  const credited = [];
  let wallet = locked ? null : {};
  const fault = { key: null };
  const localStorage = {
    getItem: (key) => stored.get(key) ?? null,
    setItem(key, value) {
      if (fault.key === key) throw new Error("storage full");
      stored.set(key, String(value));
    },
  };
  const context = vm.createContext({
    localStorage, PUSH_SEEN_KEY: SEEN, wallet,
    open: open || (async (_key, _kind, box) => ({ proof: box })),
    chatContacts: () => contacts,
    serialized: async (fn) => fn(),
    requireWallet: () => ({ message_pubkey: () => "my-key" }),
    takeProof: async (value) => { credited.push(value); },
    emitWalletEvent() {}, keepContacts() {}, sendOwnCard: async () => {},
    takeIn() {}, safeRead: () => null, payLate: async () => false,
    answerAsk, asked: new Map(), canWork: () => true, noteHandled() {}, TG: false,
    isCourierContact: (addr) => /^c:[0-9a-f]{64}$/.test(String(addr || "")),
    ...extra,
  });
  vm.runInContext(production, context);
  return {
    context, stored, credited, fault,
    unlock() { wallet = {}; context.wallet = wallet; context.drainPushes(); },
    pending() { return JSON.parse(stored.get(PENDING) ?? "[]"); },
  };
}

test("closing during decryption replays the durably staged proof", async () => {
  const f = fixture({ open: () => new Promise(() => {}) });
  void f.context.handlePush(proof(42), 42);
  await new Promise(setImmediate);
  assert.equal(f.stored.get(SEEN), "42");
  assert.equal(f.pending().length, 1);
  assert.equal(f.credited.length, 0);

  const reopened = fixture({ stored: f.stored });
  await reopened.context.handlePush(proof(42), 42);
  assert.deepEqual(reopened.credited, ["box-42"]);
  assert.equal(reopened.pending().length, 0);
  await reopened.context.handlePush(proof(42), 42);
  assert.equal(reopened.credited.length, 1);
});

test("updates received while locked are staged and processed on unlock", async () => {
  const f = fixture({ locked: true });
  await f.context.handlePush(proof(7), 7);
  assert.equal(f.stored.get(SEEN), "7");
  assert.equal(f.pending().length, 1);
  assert.equal(f.credited.length, 0);
  f.unlock();
  await f.context.handlePush();
  assert.deepEqual(f.credited, ["box-7"]);
  assert.equal(f.pending().length, 0);
});

test("failure to stage leaves the cursor behind for host replay", async () => {
  const f = fixture();
  f.fault.key = PENDING;
  await f.context.handlePush(proof(8), 8);
  assert.equal(f.stored.has(SEEN), false);
  assert.equal(f.credited.length, 0);
  f.fault.key = null;
  await f.context.handlePush(proof(8), 8);
  assert.deepEqual(f.credited, ["box-8"]);
});

test("failure to save the cursor leaves the staged message for recovery", async () => {
  const f = fixture();
  f.fault.key = SEEN;
  await f.context.handlePush(proof(9), 9);
  assert.equal(f.pending().length, 1);
  assert.equal(f.credited.length, 0);
  const reopened = fixture({ stored: f.stored });
  await reopened.context.handlePush(proof(9), 9);
  assert.deepEqual(reopened.credited, ["box-9"]);
  assert.equal(reopened.pending().length, 0);
});

test("failure to remove a handled message leaves it available after reopening", async () => {
  let resume;
  const f = fixture({ open: () => new Promise((resolve) => { resume = resolve; }) });
  const handling = f.context.handlePush(proof(10), 10);
  await new Promise(setImmediate);
  assert.equal(f.pending().length, 1);
  assert.equal(f.stored.get(SEEN), "10");
  f.fault.key = PENDING;
  resume({ proof: "box-10" });
  await handling;
  assert.deepEqual(f.credited, ["box-10"]);
  assert.equal(f.pending().length, 1);
  const reopened = fixture({ stored: f.stored });
  await reopened.context.handlePush();
  assert.deepEqual(reopened.credited, ["box-10"]);
  assert.equal(reopened.pending().length, 0);
});

test("a malformed sealed update does not block a later valid proof", async () => {
  const f = fixture({ open: async (_key, _kind, box) => {
    if (box === "bad") throw Object.assign(new Error("invalid ciphertext"), { name: "OperationError" });
    return { proof: box };
  } });
  await f.context.handlePush({ ...proof(11), box: "bad" }, 11);
  await f.context.handlePush(proof(12), 12);
  assert.deepEqual(f.credited, ["box-12"]);
  assert.equal(f.pending().length, 0);
});

test("a validly sealed non-object payload does not block later messages", async () => {
  const f = fixture({ open: async (_key, _kind, box) => box === "null" ? null : { proof: box } });
  await f.context.handlePush({ ...proof(31), box: "null" }, 31);
  await f.context.handlePush(proof(32), 32);
  assert.deepEqual(f.credited, ["box-32"]);
  assert.equal(f.pending().length, 0);
});

test("a transient handler failure holds later messages in order", async () => {
  let fail = true;
  const f = fixture({ open: async (_key, _kind, box) => {
    if (box === "box-13" && fail) throw new Error("wallet is busy");
    return { proof: box };
  } });
  await f.context.handlePush(proof(13), 13);
  await f.context.handlePush(proof(14), 14);
  assert.deepEqual(f.credited, []);
  assert.equal(f.pending().length, 2);
  fail = false;
  await f.context.handlePush();
  assert.deepEqual(f.credited, ["box-13", "box-14"]);
  assert.equal(f.pending().length, 0);
});

test("an ask stays staged when its reply fails and is retried", async () => {
  let attempts = 0;
  const from = "bob@test.invalid";
  const key = "b".repeat(64);
  const f = fixture({
    contacts: { [from]: { name: "Bob", key } },
    open: async () => ({ amount: 7 }),
    answerAsk: async () => {
      attempts++;
      if (attempts === 1) throw new Error("relay unavailable");
    },
  });
  const ask = { kind: "ask", box: "ask-box", from_key: key, from };
  await f.context.handlePush(ask, 50);
  assert.equal(attempts, 1);
  assert.equal(f.pending().length, 1);
  await f.context.handlePush();
  assert.equal(attempts, 2);
  assert.equal(f.pending().length, 0);
});

test("backup retains staged payloads without serials from the old app", async () => {
  const first = source.indexOf('const BACKUP_KEYS = ');
  const last = source.indexOf('// The last backup', first);
  assert.ok(first >= 0 && last > first);
  const f = fixture({ stored: new Map([[PENDING, JSON.stringify([{ push: proof(21), serial: 21 }])]]) });
  Object.assign(f.context, {
    CHAT_CONTACTS_KEY: "contacts", PAID_REQUESTS_KEY: "paid", PAYMENT_ROUTES_KEY: "routes",
    CHAT_PROOFS_KEY: "proofs", CHAT_ASKS_KEY: "asks", CHAT_INBOX_KEY: "inbox", GIVEN_KEY: "given", GIVEN_TO_KEY: "given_to",
    TextEncoder, toBase64: (bytes) => Buffer.from(bytes).toString("base64"),
    serialized: async (fn) => fn(),
    requireWallet: () => ({ export_keyfile: async () => Uint8Array.from([1, 2, 3]) }),
  });
  vm.runInContext(source.slice(first, last), f.context);
  const backup = JSON.parse(Buffer.from(await f.context.backupPlain()).toString());
  assert.equal(backup.keyfile, "AQID");
  assert.equal(JSON.parse(backup.local[PENDING])[0].serial, 0);
  assert.equal(f.pending()[0].serial, 21, "taking a backup must not change the live queue");

  const restored = fixture({ stored: new Map([[PENDING, backup.local[PENDING]]]) });
  await restored.context.handlePush(proof(121), 21);
  assert.deepEqual(restored.credited, ["box-21", "box-121"]);
  assert.equal(restored.pending().length, 0);
});

// A card sealed to a key this wallet does not hold (the sender tapped a link
// from an earlier wallet of ours): it still pairs, under the sender's
// claimed key, and our card goes back to them.
function pairing(initial = {}, open) {
  let contacts = { ...initial };
  const sent = [];
  const failing = async () => { const e = new Error("bad tag"); e.name = "OperationError"; throw e; };
  const f = fixture({
    contacts,
    open: open || failing,
    extra: {
      chatContacts: () => contacts,
      keepContacts: (all) => { contacts = all; },
      sendOwnCard: async (addr, contact) => { sent.push([addr, contact.key]); },
    },
  });
  return { ...f, sent, contacts: () => contacts };
}
const julioKey = "d".repeat(64);
const julioCard = (serial, box = "sealed-to-old-key") => ({ kind: "card", box, from_key: julioKey, from: "julio@test.invalid", name: "Julio" });

test("a card that does not open still pairs, unproven, and our card goes back", async () => {
  const f = pairing();
  await f.context.handlePush(julioCard(1), 1);
  const julio = f.contacts()["julio@test.invalid"];
  assert.equal(julio.name, "Julio");
  assert.equal(julio.key, julioKey);
  assert.equal(julio.unproven, true);
  assert.deepEqual(f.sent, [["julio@test.invalid", julioKey]]);
  assert.equal(f.pending().length, 0);
});

test("an unproven key moves no contact to another address", async () => {
  const f = pairing({ "julio@test.invalid": { name: "Julio", key: julioKey, unproven: true } }, async () => ({ proof: "p" }));
  await f.context.handlePush({ kind: "proof", box: "b", from_key: julioKey, from: "mallory@test.invalid" }, 2);
  assert.ok(f.contacts()["julio@test.invalid"], "Julio stays where he is");
  assert.equal(f.contacts()["mallory@test.invalid"], undefined);
});

test("a box that opens under the claimed key proves it", async () => {
  const f = pairing({ "julio@test.invalid": { name: "Julio", key: julioKey, unproven: true } }, async () => ({ proof: "p" }));
  await f.context.handlePush({ kind: "proof", box: "b", from_key: julioKey, from: "julio@test.invalid" }, 3);
  assert.equal(f.contacts()["julio@test.invalid"].unproven, false);
});

test("a known contact's card on a new key gets our card back, once", async () => {
  const oldKey = "e".repeat(64);
  const opened = async () => ({ key: julioKey, name: "Julio", addr: "julio@test.invalid" });
  const f = pairing({ "julio@test.invalid": { name: "Julio", key: oldKey } }, opened);
  await f.context.handlePush(julioCard(4, "opens"), 4);
  assert.equal(f.contacts()["julio@test.invalid"].key, julioKey);
  assert.deepEqual(f.sent, [["julio@test.invalid", julioKey]]);
  await f.context.handlePush(julioCard(5, "opens"), 5);
  assert.equal(f.sent.length, 1, "the same key again asks nothing");
});

test("our own key in a card that does not open pairs nothing", async () => {
  const f = pairing();
  await f.context.handlePush({ ...julioCard(6), from_key: "my-key" }, 6);
  assert.deepEqual(f.contacts(), {});
  assert.deepEqual(f.sent, []);
});
