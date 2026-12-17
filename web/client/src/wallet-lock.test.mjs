import assert from "node:assert/strict";
import test from "node:test";
import { createWalletDriver } from "./wallet-driver.js";
import { BUSY_NOTICE_MS, WALLET_LOCK, createWalletLock } from "./wallet-lock.js";
import { makeView } from "./wallet-view.js";
import { makeIntent } from "./payment-intent.js";

// Web Locks as a browser grants them: one holder of a name at a time, the
// others in line in the order they asked; a request whose signal aborts
// before it is granted leaves the line and rejects.
function fakeLocks() {
  let held = false;
  const line = [];
  const asked = [];
  const next = () => {
    if (held || !line.length) return;
    held = true;
    line.shift().start();
  };
  return {
    asked,
    waiting: () => line.length,
    held: () => held,
    request(name, ...args) {
      const body = args.at(-1);
      const options = args.length > 1 ? args[0] : {};
      asked.push({ name, signal: Boolean(options.signal) });
      return new Promise((resolve, reject) => {
        const entry = {
          start: () => {
            Promise.resolve()
              .then(() => body({ name }))
              .then(resolve, reject)
              .finally(() => {
                held = false;
                next();
              });
          },
        };
        const { signal } = options;
        if (signal?.aborted) return reject(new DOMException("The request was aborted", "AbortError"));
        signal?.addEventListener("abort", () => {
          const at = line.indexOf(entry);
          if (at < 0) return;
          line.splice(at, 1);
          reject(new DOMException("The request was aborted", "AbortError"));
        });
        line.push(entry);
        next();
      });
    },
  };
}

// A page whose visibility the test sets, telling its listeners as a browser does.
function fakePage(state = "visible") {
  const listeners = new Set();
  return {
    get visibilityState() { return state; },
    addEventListener(type, listener) { if (type === "visibilitychange") listeners.add(listener); },
    removeEventListener(type, listener) { if (type === "visibilitychange") listeners.delete(listener); },
    show(shown) {
      state = shown ? "visible" : "hidden";
      for (const listener of [...listeners]) listener();
    },
    listeners: () => listeners.size,
  };
}

// Timers run only when the test says.
function fakeTimers() {
  const timers = new Map();
  let id = 0;
  return {
    setTimeout: (fn, ms) => { timers.set(++id, { fn, ms }); return id; },
    clearTimeout: (timer) => { timers.delete(timer); },
    run(ms) {
      for (const [timer, { fn, ms: delay }] of [...timers]) {
        if (delay > ms) continue;
        timers.delete(timer);
        fn();
      }
    },
    pending: () => timers.size,
  };
}

const settle = async () => {
  for (let i = 0; i < 10; i++) await new Promise((resolve) => setImmediate(resolve));
};

// Another tab holding the wallet's lock until `release()`.
function anotherTab(locks) {
  let release;
  const holding = locks.request(WALLET_LOCK, () => new Promise((resolve) => { release = resolve; }));
  return { release: () => release(), holding };
}

function setup(state = "visible") {
  const locks = fakeLocks();
  const page = fakePage(state);
  const timers = fakeTimers();
  const lock = createWalletLock({ locks, document: page, setTimeout: timers.setTimeout, clearTimeout: timers.clearTimeout });
  return { locks, page, timers, lock };
}

test("a hidden tab does not ask for the wallet's lock for background work until it is shown", async () => {
  const { locks, page, lock } = setup("hidden");
  let ran = false;
  const call = lock.request(async () => { ran = true; return "read"; });
  await settle();
  assert.equal(locks.asked.length, 0, "nothing asked while hidden");
  assert.equal(ran, false);
  page.show(true);
  assert.equal(await call, "read");
  assert.equal(locks.asked.length, 1);
  assert.equal(page.listeners(), 0, "nothing is left listening");
});

test("a hidden tab still takes the wallet's lock for a call that must finish", async () => {
  const { locks, lock } = setup("hidden");
  assert.equal(await lock.request(async () => "paid", { urgent: true }), "paid");
  assert.deepEqual(locks.asked, [{ name: WALLET_LOCK, signal: false }]);
});

test("a tab hidden while it waits for the lock gives up its place, and asks again once shown", async () => {
  const { locks, page, lock } = setup();
  const other = anotherTab(locks);
  await settle();
  let ran = 0;
  const call = lock.request(async () => { ran += 1; return "read"; });
  await settle();
  assert.equal(locks.waiting(), 1, "in line behind the other tab");
  page.show(false);
  await settle();
  assert.equal(locks.waiting(), 0, "its request is withdrawn as it is hidden");
  // The other tab lets go while this one is hidden: the lock is not handed here.
  other.release();
  await other.holding;
  await settle();
  assert.equal(locks.held(), false);
  assert.equal(ran, 0);
  page.show(true);
  assert.equal(await call, "read");
  assert.equal(ran, 1, "run once, not dropped");
  assert.equal(locks.asked.length, 3, "the other tab's request, this one's, and this one's again");
});

test("a call that must finish stays in line while its tab is hidden", async () => {
  const { locks, page, lock } = setup();
  const other = anotherTab(locks);
  await settle();
  const call = lock.request(async () => "paid", { urgent: true });
  page.show(false);
  await settle();
  assert.equal(locks.waiting(), 1);
  other.release();
  assert.equal(await call, "paid");
});

test("a tab that waits for the lock past the delay says the wallet is busy, until it has it", async () => {
  const { locks, timers, lock } = setup();
  const told = [];
  lock.subscribe((busy) => told.push(busy));
  const other = anotherTab(locks);
  await settle();
  const call = lock.request(async () => "read");
  await settle();
  timers.run(BUSY_NOTICE_MS - 1);
  assert.equal(lock.busy(), false, "not before the delay");
  timers.run(BUSY_NOTICE_MS);
  assert.equal(lock.busy(), true);
  assert.deepEqual(told, [true]);
  other.release();
  assert.equal(await call, "read");
  assert.equal(lock.busy(), false, "cleared once the lock is had");
  assert.deepEqual(told, [true, false]);
  assert.equal(timers.pending(), 0);
});

test("a call that has the lock at once says nothing", async () => {
  const { timers, lock } = setup();
  const told = [];
  lock.subscribe((busy) => told.push(busy));
  assert.equal(await lock.request(async () => "read"), "read");
  assert.equal(timers.pending(), 0, "its notice timer is cleared");
  timers.run(BUSY_NOTICE_MS);
  assert.deepEqual(told, []);
});

test("a tab hidden while it is said to be busy stops saying so", async () => {
  const { locks, page, timers, lock } = setup();
  const other = anotherTab(locks);
  await settle();
  const call = lock.request(async () => "read");
  await settle();
  timers.run(BUSY_NOTICE_MS);
  assert.equal(lock.busy(), true);
  page.show(false);
  await settle();
  assert.equal(lock.busy(), false);
  other.release();
  page.show(true);
  assert.equal(await call, "read");
});

test("without Web Locks a call runs at once", async () => {
  const lock = createWalletLock({ locks: undefined, document: fakePage("hidden") });
  assert.equal(await lock.request(async () => "read"), "read");
});

// The driver asks for the lock as urgent for a spend only.
test("the wallet driver marks spends urgent and reads not", async () => {
  const asked = [];
  const view = makeView("wallet-a", "copy-1", 1);
  const w = {
    identity: () => "wallet-a",
    instance: () => "copy-1",
    pay: async () => ({ ids: [7] }),
    history: () => [], holds_receipt: () => false, incoming: () => [], failed_incoming: () => [], requests: () => [], contacts: () => [],
    introductions: () => [], paid_introduced_requests: () => [], sent_requests: () => [], received_requests: () => [],
  };
  const driver = createWalletDriver({
    locked: (fn, options) => { asked.push(Boolean(options?.urgent)); return fn(); },
    getWallet: () => w, viewOf: () => view, publicationRetries: { record() {}, failure: () => null }, network: {},
    emitWalletEvent() {}, couriersUsed: () => [], defaultCourier: null, ensureReady: async () => {},
    parseRequest: async () => ({ courier: null }), giftSecret: () => "",
  });
  await driver.getHistory();
  await driver.bound(view, () => {});
  assert.deepEqual(asked, [false, false]);
  const intent = makeIntent({ to: "request", amount: 1, disclosure: { tell: null, attach: false }, view });
  assert.deepEqual(await driver.pay(view, intent), "7");
  assert.deepEqual(asked, [false, false, true]);
});

// A tab's driver over the lock: `history` and `pay` record when they start
// and end, and how many of its calls ran at once.
function driverOver(lock) {
  const view = makeView("wallet-a", "copy-1", 1);
  const log = [];
  let running = 0;
  let most = 0;
  const step = (name, value) => async () => {
    running += 1;
    most = Math.max(most, running);
    log.push(name);
    await settle();
    running -= 1;
    return value;
  };
  const w = {
    identity: () => "wallet-a",
    instance: () => "copy-1",
    pay: async (...args) => step("pay", { ids: [7] })(...args),
    history: () => [], holds_receipt: () => false, incoming: () => [], failed_incoming: () => [], requests: () => [], contacts: () => [],
    introductions: () => [], paid_introduced_requests: () => [], sent_requests: () => [], received_requests: () => [],
  };
  const driver = createWalletDriver({
    locked: (fn, options) => lock.request(fn, options),
    getWallet: () => w, viewOf: () => view, publicationRetries: { record() {}, failure: () => null }, network: {},
    emitWalletEvent() {}, couriersUsed: () => [], defaultCourier: null, ensureReady: async () => {},
    parseRequest: async () => ({ courier: null }), giftSecret: () => "",
  });
  const read = (name) => driver.serialized(step(name, name));
  const pay = () => driver.pay(view, makeIntent({ to: "request", amount: 1, disclosure: { tell: null, attach: false }, view }));
  return { read, pay, log, most: () => most };
}

test("a payment is not held up by a read its hidden tab stood aside", async () => {
  const { locks, page, lock } = setup();
  const tab = driverOver(lock);
  const other = anotherTab(locks);
  await settle();
  const read = tab.read("read");
  const later = tab.read("later read");
  await settle();
  assert.equal(locks.waiting(), 1, "the read is in line behind the other tab");
  const paid = tab.pay();
  page.show(false);
  await settle();
  assert.equal(locks.waiting(), 1, "the read withdraws; the payment asks in its place");
  other.release();
  assert.equal(await paid, "7", "the payment is made while the tab is hidden");
  assert.deepEqual(tab.log, ["pay"]);
  page.show(true);
  assert.equal(await read, "read");
  assert.equal(await later, "later read");
  assert.deepEqual(tab.log, ["pay", "read", "later read"], "the reads run once shown, in the order made");
  assert.equal(tab.most(), 1, "one call at a time");
});

test("a read stood aside asks again once the payment that went past it has finished", async () => {
  const { locks, page, timers, lock } = setup();
  const tab = driverOver(lock);
  const other = anotherTab(locks);
  await settle();
  const read = tab.read("read");
  await settle();
  page.show(false);
  await settle();
  const paid = tab.pay();
  const after = tab.read("after");
  await settle();
  assert.equal(locks.waiting(), 1, "the payment waits for the other tab, not for the read");
  page.show(true);
  await settle();
  assert.equal(locks.waiting(), 1, "the read does not line up behind its own tab's payment");
  timers.run(BUSY_NOTICE_MS);
  other.release();
  assert.equal(await paid, "7");
  assert.equal(await read, "read");
  assert.equal(await after, "after");
  assert.deepEqual(tab.log, ["pay", "read", "after"]);
  assert.equal(tab.most(), 1);
});

test("a payment made after a read waits for it while the tab is shown", async () => {
  const { locks, lock } = setup();
  const tab = driverOver(lock);
  const other = anotherTab(locks);
  await settle();
  const read = tab.read("read");
  const paid = tab.pay();
  await settle();
  assert.equal(locks.waiting(), 1, "only the read asks");
  other.release();
  await read;
  await paid;
  assert.deepEqual(tab.log, ["read", "pay"]);
});
