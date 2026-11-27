import assert from "node:assert/strict";
import test from "node:test";
import { createWalletDriver } from "./wallet-driver.js";
import { makeView } from "./wallet-view.js";
import { makeIntent } from "./payment-intent.js";

// The view of the wallet these payments are asked of.
const VIEW = makeView("wallet-a", "copy-1", 1);
// The intent a review of a payment to `to` of `amount` confirmed: anonymous
// and with no card unless `disclosure` says otherwise.
const I = (to, amount, { disclosure = { tell: null, attach: false }, ...rest } = {}) => makeIntent({ to, amount, disclosure, view: VIEW, ...rest });

function sharedWallet({ pay, history } = {}) {
  const rows = [{ id: "earlier", direction: "sent" }];
  const turns = [];
  let held = false;
  let lockQueue = Promise.resolve();
  let calls = 0;
  const wallet = {
    identity: () => "wallet-a",
    instance: () => "copy-1",
    history: () => {
      assert.equal(held, true, "outcome evidence is read under the wallet lock");
      return history ? history(rows) : rows.map((row) => ({ ...row }));
    },
    pay: async (items, timeout) => {
      assert.equal(held, true);
      calls++;
      return pay ? pay(items, rows, timeout) : { ids: items.map((_, i) => i + 10) };
    },
  };
  const locked = (operation) => {
    const run = lockQueue.then(async () => {
      assert.equal(held, false);
      held = true;
      turns.push("enter");
      try { return await operation(); }
      finally { held = false; turns.push("exit"); }
    });
    lockQueue = run.catch(() => {});
    return run;
  };
  const options = {
    locked, getWallet: () => wallet, viewOf: (w) => makeView(w.identity(), w.instance(), 1),
    parseRequest: async () => ({ courier: "https://courier.test" }),
    publicationRetries: { record() {} },
  };
  return { wallet, rows, turns, locked, options, held: () => held, calls: () => calls };
}

async function refusal(operation) {
  try { await operation; assert.fail("the payment should fail"); }
  catch (error) { return error; }
}

for (const batch of [false, true]) {
  test(`${batch ? "batch" : "single"} refusal cannot inherit an unrelated next wallet turn's payment`, async () => {
    let release, entered;
    const waiting = new Promise((resolve) => { release = resolve; });
    const started = new Promise((resolve) => { entered = resolve; });
    const original = Object.assign(new Error("Insufficient balance"), { paymentOutcome: "not-made" });
    const b = sharedWallet({ pay: async (items, rows) => {
      if (items[0].to === "refused") {
        entered();
        await waiting;
        throw original;
      }
      rows.push({ id: "other-tab-payment", direction: "sent" });
      return { ids: [20] };
    } });
    const first = createWalletDriver(b.options);
    const otherTab = createWalletDriver(b.options);
    const failed = refusal(batch
      ? first.payMany(VIEW, [I("refused", 3), I("second", 2)])
      : first.pay(VIEW, I("refused", 3)));
    await started;
    const other = otherTab.pay(VIEW, I("unrelated", 1));
    release();
    const error = await failed;
    await other;
    assert.equal(b.rows.length, 2, "the unrelated payment has now changed wallet history");
    assert.equal(error.paymentOutcome, "not-made");
    assert.equal(error.cause, original);
    assert.equal(b.calls(), 2);
  });
}

test("a payment the wallet says it made is made, whatever the history shows", async () => {
  const original = Object.assign(new Error("Publisher reply lost"), { paymentOutcome: "made" });
  let reads = 0;
  const b = sharedWallet({ history: (rows) => { reads++; return rows; }, pay: async () => { throw original; } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, I("alice", 3)));
  assert.equal(error.paymentOutcome, "made");
  assert.equal(error.cause, original);
  assert.equal(reads, 0, "the history is not read to decide it");
});

for (const refusal_ of ["disclosureChanged", "requestAlreadySettled", "paidIntents", "paymentInterrupted"]) {
  test(`a typed refusal (${refusal_}) made nothing, even where the history cannot be read`, async () => {
    const original = Object.assign(new Error("refused"), { [refusal_]: refusal_ === "paidIntents" ? ["q1"] : true, paymentOutcome: "not-made" });
    const b = sharedWallet({ history: () => { throw new Error("History unavailable"); }, pay: async () => { throw original; } });
    const error = await refusal(createWalletDriver(b.options).payMany(VIEW, [I("alice", 3)]));
    assert.equal(error.paymentOutcome, "not-made");
    assert.equal(error[refusal_] !== undefined, true, "its kind stays on the failure");
  });
}

test("SDK payment ids establish a made payment despite unreadable history and a frozen error", async () => {
  const original = new Error("Publisher storage refused the signed payment");
  Object.defineProperties(original, {
    paymentIds: { value: [41, 42], enumerable: false },
    publisherCode: { value: "PersistenceRequired", enumerable: false },
    paymentOutcome: { value: "made", enumerable: false },
  });
  Object.freeze(original);
  const b = sharedWallet({
    history: () => { throw new Error("History unavailable"); },
    pay: async () => { throw original; },
  });
  let recorded;
  b.options.publicationRetries.record = (wallet, error) => {
    assert.equal(b.held(), true);
    assert.equal(wallet, b.wallet);
    recorded = error;
  };
  const error = await refusal(createWalletDriver(b.options).payMany(VIEW, [I("alice", 3)]));
  assert.equal(error.paymentOutcome, "made");
  assert.equal(error.publisherCode, "PersistenceRequired");
  assert.deepEqual(error.paymentIds, [41, 42]);
  assert.equal(error.cause, original);
  assert.equal(recorded, original, "publication pause classification still receives the SDK's original error");
});

test("a failure that does not say what it made is unknown, and the history is not read", async () => {
  let reads = 0;
  const b = sharedWallet({
    history: (rows) => { reads++; return rows; },
    pay: async () => { throw new Error("The payment's result could not be read"); },
  });
  const error = await refusal(createWalletDriver(b.options).payMany(VIEW, [I("alice", 3)]));
  assert.equal(error.paymentOutcome, "unknown");
  assert.equal(b.calls(), 1);
  assert.equal(reads, 0);
});

test("losing old history ids without any new id does not establish that nothing was made", async () => {
  const b = sharedWallet({ pay: async (_items, rows) => {
    rows.length = 0;
    throw new Error("History changed unexpectedly");
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, I("alice", 3)));
  assert.equal(error.paymentOutcome, "unknown");
});

test("request parsing failures are not-made and never enter the wallet turn", async () => {
  const original = Object.freeze(Object.assign(new Error("Not a request"), { paymentOutcome: "made" }));
  const b = sharedWallet();
  b.options.parseRequest = async () => { throw original; };
  const driver = createWalletDriver(b.options);
  for (const operation of [driver.pay(VIEW, I("invalid", 3)), driver.payMany(VIEW, [I("invalid", 3)])]) {
    const error = await refusal(operation);
    assert.equal(error.paymentOutcome, "not-made");
    assert.equal(error.cause, original);
  }
  assert.equal(b.calls(), 0);
  assert.deepEqual(b.turns, []);
});

test("a queued-payment preflight refusal runs inside the same turn and preserves frozen metadata", async () => {
  const original = Object.freeze(Object.assign(new Error("Queued payment was removed"), { removedQueued: ["q-one"] }));
  const b = sharedWallet();
  const driver = createWalletDriver(b.options);
  const beforePay = () => {
    assert.equal(b.held(), true);
    throw original;
  };
  for (const operation of [
    () => driver.pay(VIEW, I("alice", 3), { beforePay }),
    () => driver.payMany(VIEW, [I("alice", 3)], { beforePay }),
  ]) {
    const error = await refusal(operation());
    assert.equal(error.paymentOutcome, "not-made");
    assert.deepEqual(error.removedQueued, ["q-one"]);
    assert.equal(error.cause, original);
  }
  assert.equal(b.calls(), 0);
});

test("successful return ids stay unchanged even when optional history evidence is unavailable", async () => {
  const b = sharedWallet({ history: () => { throw new Error("History unavailable"); } });
  const driver = createWalletDriver(b.options);
  assert.equal(await driver.pay(VIEW, I("alice", 3)), "10");
  assert.deepEqual(await driver.payMany(VIEW, [I("alice", 3), I("bob", 2)]), ["10", "11"]);
});

test("a lock-adapter failure after a successful wallet call retains its made outcome", async () => {
  const b = sharedWallet();
  b.options.locked = async (operation) => {
    await b.locked(operation);
    throw new Error("Sharing the saved keyfile failed");
  };
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, I("alice", 3)));
  assert.equal(error.paymentOutcome, "made");
  assert.equal(b.calls(), 1);
});

test("wallet replacement and lock-acquisition failures before pay are not-made", async () => {
  const b = sharedWallet();
  // Another copy of the same seed was put in place of the one reviewed.
  b.wallet.instance = () => "copy-2";
  const replaced = await refusal(createWalletDriver(b.options).pay(VIEW, I("alice", 3)));
  assert.equal(replaced.walletChanged, true);
  assert.equal(replaced.paymentOutcome, "not-made");
  b.wallet.instance = () => "copy-1";
  b.options.locked = async () => { throw new Error("Wallet storage unavailable"); };
  const locked = await refusal(createWalletDriver(b.options).payMany(VIEW, [I("alice", 3)]));
  assert.equal(locked.paymentOutcome, "not-made");
  assert.equal(b.calls(), 0);
});

test("a payment tells its payee who paid only when the payer opted in", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => { seen.push(items); return { ids: items.map((_, i) => i + 10) }; } });
  const driver = createWalletDriver(b.options);
  await driver.pay(VIEW, I("alice", 3));
  await driver.pay(VIEW, I("alice", 3, { disclosure: { tell: 4, attach: false } }));
  await driver.payMany(VIEW, [I("alice", 1, { disclosure: { tell: 4, attach: false } }), I("bob", 2)]);
  // The wallet is told whom the review named, and decides from that alone.
  assert.deepEqual(seen.flat().map(({ disclosure }) => disclosure.tell), [null, 4, 4, null]);
  assert.ok(seen.flat().every((item) => !("tell_sender" in item) && !("attach_card" in item)));
});

test("a payment carries the reviewed choice to attach a card, explicit, never the setting", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => { seen.push(items); return { ids: items.map((_, i) => i + 10) }; } });
  const driver = createWalletDriver(b.options);
  await driver.pay(VIEW, I("alice", 3));
  await driver.pay(VIEW, I("alice", 3, { disclosure: { tell: null, attach: true } }));
  await driver.payMany(VIEW, [I("alice", 1), I("bob", 2, { disclosure: { tell: null, attach: true } })]);
  assert.deepEqual(seen.flat().map(({ disclosure }) => disclosure.attach), [false, true, false, true]);
});

test("every attempt of a reviewed payment names its intent, and a row's asks for its request open", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => { seen.push(...items); return { ids: items.map((_, i) => i + 10) }; } });
  const driver = createWalletDriver(b.options);
  const reviewed = I("alice", 3, { requireUnpaid: true });
  await driver.pay(VIEW, reviewed);
  await driver.pay(VIEW, reviewed);
  assert.deepEqual(seen.map(({ intent, require_unpaid }) => [intent, require_unpaid]), [[reviewed.id, true], [reviewed.id, true]]);
  // Only an intent is paid, and only in the wallet it was reviewed in.
  for (const unreviewed of [{ to: "alice", amount: 3, view: VIEW }, null]) {
    const error = await refusal(driver.pay(VIEW, unreviewed));
    assert.equal(error.paymentOutcome, "not-made");
    assert.ok(error.name === "TypeError" || error.walletChanged, "never paid");
  }
  const elsewhere = makeIntent({ to: "alice", amount: 3, disclosure: { tell: null, attach: false }, view: makeView("wallet-a", "copy-2", 1) });
  assert.equal((await refusal(driver.payMany(VIEW, [I("bob", 1), elsewhere]))).walletChanged, true);
  assert.equal(seen.length, 2);
});

test("the browser defers direct handoffs until sharing", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => {
    seen.push(...items);
    return { ids: items.map((_, i) => i + 10) };
  } });
  b.options.parseRequest = async (to) => ({ courier: to === "via-courier" ? "https://courier.test" : null });
  const driver = createWalletDriver(b.options);
  await driver.pay(VIEW, I("direct", 1));
  await driver.payMany(VIEW, [I("via-courier", 2), I("direct", 3)]);
  assert.deepEqual(seen.map(({ manual }) => manual), [true, false, true]);
  assert.ok(seen.every((item) => !Object.hasOwn(item, "download")));
});


test("a payment requiring reconciliation keeps its intent despite unchanged history", async () => {
  const b = sharedWallet({ pay: async () => {
    throw Object.assign(new Error("Review payment history"), { reviewPayment: true, paymentOutcome: "unknown" });
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, I("alice", 3)));
  assert.equal(error.paymentOutcome, "unknown");
});

test("a payment refused as paid under its intents made nothing now", async () => {
  let seen;
  const b = sharedWallet({ pay: async (...args) => {
    seen = args;
    throw Object.assign(new Error("already paid"), { paidIntents: ["q1"], paymentIdsPaid: [0], paymentOutcome: "not-made" });
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, I("alice", 3, { id: "q1" })));
  assert.equal(seen[0][0].intent, "q1");
  assert.equal(seen[2], 0);
  assert.equal(error.paymentOutcome, "not-made");
  assert.deepEqual(error.paidIntents, ["q1"]);
});

test("a view is refused as changed when no wallet is open, or its generation could not be read", async () => {
  const b = sharedWallet();
  // Another tab removed the wallet: the screen holding its view is told so.
  const gone = createWalletDriver({ ...b.options, getWallet: () => null });
  const removed = await refusal(gone.pay(VIEW, I("alice", 3)));
  assert.equal(removed.walletChanged, true);
  assert.equal(removed.paymentOutcome, "not-made");
  // This turn could not read the metadata registry: the generation is
  // unknown, and a view minted under a cached one does not pass.
  const unread = createWalletDriver({ ...b.options, viewOf: (w) => makeView(w.identity(), w.instance(), null) });
  const unknown = await refusal(unread.pay(VIEW, I("alice", 3)));
  assert.equal(unknown.walletChanged, true);
  await assert.rejects(unread.bound(makeView("wallet-a", "copy-1", null), () => assert.fail("no action without a known generation")), (e) => e.walletChanged);
  assert.equal(b.calls(), 0);
});

test("a row's payment names where it was listed, frozen with its intent, for the wallet to find it still open", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => { seen.push(...items); return { ids: items.map((_, i) => i + 10) }; } });
  const driver = createWalletDriver(b.options);
  const hash = "ab".repeat(32);
  const received = I("alice", 3, { listed: { received: { contact: 4, hash } } });
  const introduced = I("dana", 2, { listed: { introduced: { card: "cd".repeat(32), hash } } });
  assert.equal(received.requireUnpaid, true, "a listed request is one paid from its listing");
  assert.throws(() => { received.listed.received.contact = 5; }, TypeError);
  await driver.payMany(VIEW, [received, introduced]);
  assert.deepEqual(seen.map((item) => item.listed), [{ received: { contact: 4, hash } }, { introduced: { card: "cd".repeat(32), hash } }]);
  assert.deepEqual(seen.map((item) => item.require_unpaid), [true, true]);
  // A listing that names neither is no intent.
  assert.throws(() => I("alice", 3, { listed: { elsewhere: {} } }), TypeError);
});

test("a spend through `attempt` carries the wallet's outcome, and a turn failing after it is unknown", async () => {
  const b = sharedWallet();
  const driver = createWalletDriver(b.options);
  // Made, though nothing names the payment (its result could not be read).
  const made = await refusal(driver.attempt(VIEW, async () => { throw Object.freeze(Object.assign(new Error("serialize"), { paymentOutcome: "made" })); }));
  assert.equal(made.paymentOutcome, "made");
  const untyped = await refusal(driver.attempt(VIEW, async () => { throw new Error("lost"); }));
  assert.equal(untyped.paymentOutcome, "unknown");
  const replaced = await refusal(driver.attempt(makeView("wallet-a", "copy-2", 1), () => assert.fail("not asked")));
  assert.equal(replaced.paymentOutcome, "not-made");
});

test("a funded gift returns its link though the wallet turn fails as it ends", async () => {
  const b = sharedWallet();
  b.wallet.give = async () => ({ ids: [1] });
  const locked = b.options.locked;
  // The lock's own work after the body (sharing the saved keyfile) fails.
  const driver = createWalletDriver({
    ...b.options, defaultCourier: "https://courier.test", ensureReady: async () => {}, giftSecret: () => "secret",
    locked: (fn) => locked(fn).then(() => { throw new Error("Sharing the saved keyfile failed"); }),
  });
  let kept = null;
  assert.equal(await driver.giveGift(VIEW, 5, (secret) => { kept = secret; }), "secret");
  assert.equal(kept, "secret");
  // Unfunded, the failure stands.
  b.wallet.give = async () => { throw Object.assign(new Error("refused"), { paymentOutcome: "not-made" }); };
  await assert.rejects(driver.giveGift(VIEW, 5, () => {}), /Sharing the saved keyfile failed|refused/);
});
