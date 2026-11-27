import assert from "node:assert/strict";
import test from "node:test";
import { createWalletDriver } from "./wallet-driver.js";
import { makeView } from "./wallet-view.js";

// The view of the wallet these payments are asked of.
const VIEW = makeView("wallet-a", "copy-1", 1);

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
    const original = new Error("Insufficient balance");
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
      ? first.payMany(VIEW, [{ to: "refused", amount: 3 }, { to: "second", amount: 2 }])
      : first.pay(VIEW, "refused", 3));
    await started;
    const other = otherTab.pay(VIEW, "unrelated", 1);
    release();
    const error = await failed;
    await other;
    assert.equal(b.rows.length, 2, "the unrelated payment has now changed wallet history");
    assert.equal(error.paymentOutcome, "not-made");
    assert.equal(error.cause, original);
    assert.equal(b.calls(), 2);
  });
}

test("a payment's new history id survives a lost reply even when the history count is unchanged", async () => {
  const original = new Error("Publisher reply lost");
  const b = sharedWallet({ pay: async (_items, rows) => {
    rows.splice(0, 1, { id: "this-payment", direction: "sent" });
    throw original;
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, "alice", 3));
  assert.equal(error.paymentOutcome, "made");
  assert.equal(error.cause, original);
});

test("SDK payment ids establish a made payment despite unreadable history and a frozen error", async () => {
  const original = new Error("Publisher storage refused the signed payment");
  Object.defineProperties(original, {
    paymentIds: { value: [41, 42], enumerable: false },
    publisherCode: { value: "PersistenceRequired", enumerable: false },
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
  const error = await refusal(createWalletDriver(b.options).payMany(VIEW, [{ to: "alice", amount: 3 }]));
  assert.equal(error.paymentOutcome, "made");
  assert.equal(error.publisherCode, "PersistenceRequired");
  assert.deepEqual(error.paymentIds, [41, 42]);
  assert.equal(error.cause, original);
  assert.equal(recorded, original, "publication pause classification still receives the SDK's original error");
  assert.equal(Object.hasOwn(original, "paymentOutcome"), false);
});

for (const failedRead of ["before", "after", "both"]) {
  test(`an unreadable ${failedRead} history snapshot leaves a failed payment outcome unknown`, async () => {
    let reads = 0;
    const b = sharedWallet({
      history: (rows) => {
        reads++;
        if (failedRead === "both" || (failedRead === "before" ? reads === 1 : reads === 2)) throw new Error("History unavailable");
        return rows;
      },
      pay: async () => { throw new Error("The payment's result could not be read"); },
    });
    const error = await refusal(createWalletDriver(b.options).payMany(VIEW, [{ to: "alice", amount: 3 }]));
    assert.equal(error.paymentOutcome, "unknown");
    assert.equal(b.calls(), 1);
  });
}

test("losing old history ids without any new id does not establish that nothing was made", async () => {
  const b = sharedWallet({ pay: async (_items, rows) => {
    rows.length = 0;
    throw new Error("History changed unexpectedly");
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, "alice", 3));
  assert.equal(error.paymentOutcome, "unknown");
});

test("request parsing failures are not-made and never enter the wallet turn", async () => {
  const original = Object.freeze(Object.assign(new Error("Not a request"), { paymentOutcome: "made" }));
  const b = sharedWallet();
  b.options.parseRequest = async () => { throw original; };
  const driver = createWalletDriver(b.options);
  for (const operation of [driver.pay(VIEW, "invalid", 3), driver.payMany(VIEW, [{ to: "invalid", amount: 3 }])]) {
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
    () => driver.pay(VIEW, "alice", 3, { beforePay }),
    () => driver.payMany(VIEW, [{ to: "alice", amount: 3 }], { beforePay }),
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
  assert.equal(await driver.pay(VIEW, "alice", 3), "10");
  assert.deepEqual(await driver.payMany(VIEW, [{ to: "alice", amount: 3 }, { to: "bob", amount: 2 }]), ["10", "11"]);
});

test("a lock-adapter failure after a successful wallet call retains its made outcome", async () => {
  const b = sharedWallet();
  b.options.locked = async (operation) => {
    await b.locked(operation);
    throw new Error("Sharing the saved keyfile failed");
  };
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, "alice", 3));
  assert.equal(error.paymentOutcome, "made");
  assert.equal(b.calls(), 1);
});

test("wallet replacement and lock-acquisition failures before pay are not-made", async () => {
  const b = sharedWallet();
  // Another copy of the same seed was put in place of the one reviewed.
  b.wallet.instance = () => "copy-2";
  const replaced = await refusal(createWalletDriver(b.options).pay(VIEW, "alice", 3));
  assert.equal(replaced.walletChanged, true);
  assert.equal(replaced.paymentOutcome, "not-made");
  b.wallet.instance = () => "copy-1";
  b.options.locked = async () => { throw new Error("Wallet storage unavailable"); };
  const locked = await refusal(createWalletDriver(b.options).payMany(VIEW, [{ to: "alice", amount: 3 }]));
  assert.equal(locked.paymentOutcome, "not-made");
  assert.equal(b.calls(), 0);
});

test("a payment tells its payee who paid only when the payer opted in", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => { seen.push(items); return { ids: items.map((_, i) => i + 10) }; } });
  const driver = createWalletDriver(b.options);
  await driver.pay(VIEW, "alice", 3);
  await driver.pay(VIEW, "alice", 3, { tellSender: true });
  await driver.payMany(VIEW, [{ to: "alice", amount: 1, tellSender: true }, { to: "bob", amount: 2 }]);
  assert.deepEqual(seen.flat().map(({ tell_sender }) => tell_sender), [false, true, true, false]);
});

test("a payment carries the payer's choice to attach a card, and none where the wallet's setting decides", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => { seen.push(items); return { ids: items.map((_, i) => i + 10) }; } });
  const driver = createWalletDriver(b.options);
  await driver.pay(VIEW, "alice", 3);
  await driver.pay(VIEW, "alice", 3, { attachCard: true });
  await driver.payMany(VIEW, [{ to: "alice", amount: 1, attachCard: false }, { to: "bob", amount: 2 }]);
  assert.deepEqual(seen.flat().map(({ attach_card }) => attach_card), [undefined, true, false, undefined]);
});

test("the browser defers direct handoffs until sharing", async () => {
  const seen = [];
  const b = sharedWallet({ pay: async (items) => {
    seen.push(...items);
    return { ids: items.map((_, i) => i + 10) };
  } });
  b.options.parseRequest = async (to) => ({ courier: to === "via-courier" ? "https://courier.test" : null });
  const driver = createWalletDriver(b.options);
  await driver.pay(VIEW, "direct", 1);
  await driver.payMany(VIEW, [{ to: "via-courier", amount: 2 }, { to: "direct", amount: 3 }]);
  assert.deepEqual(seen.map(({ manual }) => manual), [true, false, true]);
  assert.ok(seen.every((item) => !Object.hasOwn(item, "download")));
});


test("a payment requiring reconciliation keeps its intent despite unchanged history", async () => {
  const b = sharedWallet({ pay: async () => {
    throw Object.assign(new Error("Review payment history"), { reviewPayment: true });
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, "alice", 3));
  assert.equal(error.paymentOutcome, "unknown");
});

test("a payment refused as paid under its intents made nothing now", async () => {
  let seen;
  const b = sharedWallet({ pay: async (...args) => {
    seen = args;
    throw Object.assign(new Error("already paid"), { paidIntents: ["q1"], paymentIdsPaid: [0] });
  } });
  const error = await refusal(createWalletDriver(b.options).pay(VIEW, "alice", 3, { intent: "q1" }));
  assert.equal(seen[0][0].intent, "q1");
  assert.equal(seen[2], 0);
  assert.equal(error.paymentOutcome, "not-made");
  assert.deepEqual(error.paidIntents, ["q1"]);
});
