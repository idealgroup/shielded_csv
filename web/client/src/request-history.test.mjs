import assert from "node:assert/strict";
import test from "node:test";
import { createRequestActions, createRequestHistory, keepRequestHistory, withPayments } from "./request-history.js";
import { createWalletDriver } from "./wallet-driver.js";
import { createWalletMetadata } from "./wallet-metadata.js";

const contact = { name: "Alice", request: "alice" };
const key = "requests";
function harness(entries = []) {
  const data = new Map([[key, JSON.stringify(entries)]]);
  const storage = { getItem: (key) => data.get(key) ?? null, setItem: (key, value) => data.set(key, value) };
  const history = createRequestHistory({ storage, key });
  let issued = 0;
  const wallet = {
    createRequest: async () => `new-${++issued}`,
    parseRequest: async (request) => ({ address: request, courier: "https://courier.test" }),
    courier: () => ({ current: "https://courier.test" }),
    sendRequest: async () => {},
  };
  const actions = () => createRequestActions({ wallet, ready: Promise.resolve(), history });
  return { storage, history, wallet, actions, rows: history.read };
}
const fullHistory = () => Array.from({ length: 50 }, (_, i) => ({ request: `kept-${i}`, paid: 0 }));

test("rolling history retains unresolved faucet asks and contact deliveries in their existing order", () => {
  const ordinary = [...fullHistory(), { request: "oldest-ordinary", paid: 0 }];
  for (const state of ["asked", "queued", "recovering", "interrupted", "failed", "acknowledged"]) {
    const faucet = { request: "faucet", faucet: true, state, amount: 5, paid: 0, payment_coins: ["missing-proof"] };
    const contact = { request: "contact", delivery: "unconfirmed", paid: 0 };
    const entries = [ordinary[0], contact, ...ordinary.slice(1), faucet];
    const kept = keepRequestHistory(entries);
    assert.deepEqual(kept, [ordinary[0], contact, ...ordinary.slice(1, 50), faucet]);
    assert.equal(kept.at(-1), faucet, `${state} faucet metadata stays intact`);
    assert.equal(kept.length, 52);
  }
});

test("editing the oldest contact request preserves its row, history limit and payment attribution", async () => {
  for (const delivery of [undefined, "sent", "sending", "unconfirmed"]) {
    const original = { request: "asked-alice", address: "alice-owed", to: "Alice", amount: 5, delivery };
    const state = harness([...fullHistory().slice(0, 49), original]);
    const edited = await state.actions().create(7, "edited", original.request);
    assert.deepEqual(state.rows().slice(0, 2).map((row) => row.request), [edited.request, original.request]);
    assert.equal(state.rows().length, ["sending", "unconfirmed"].includes(delivery) ? 51 : 50);
    assert.equal(state.rows()[0].memo, "edited");
    state.history.update((list) => list.map((row) => withPayments(row, [{ id: "alice-payment", direction: "INCOMING", status: "RECEIVED", counterparty: original.address, amount: 5 }])));
    assert.equal(state.rows().find((row) => row.request === original.request).paid, 5);
    assert.equal(state.rows().find((row) => row.request === edited.request).paid, 0);
  }
});

test("ordinary unpaid QR edits replace the old row but paid requests remain", async () => {
  for (const paid of [0, 5]) {
    const state = harness([{ request: "old", paid }]);
    await state.actions().create(7, "new", "old");
    assert.equal(state.rows().some((row) => row.request === "old"), paid > 0);
  }
});

test("lost responses preserve unpaid and partially paid requests through refused and confirmed retries", async () => {
  for (const paid of [0, 2]) {
    const before = fullHistory();
    const state = harness(before);
    const sent = [];
    let accepted;
    state.wallet.sendRequest = async (to, request) => {
      // This reads persisted storage, not React state or a queued updater.
      accepted = request;
      sent.push(request);
      assert.equal(to, contact.request);
      assert.equal(state.rows()[0].request, request);
      assert.equal(state.rows()[0].delivery, "sending");
      assert.deepEqual(state.rows().slice(1), before);
      // A payment can arrive or another tab can update history during HTTP.
      if (paid) await state.history.update((list) => list.map((row) => withPayments(row, [
        { id: "partial", direction: "INCOMING", status: "RECEIVED", counterparty: request, amount: paid },
      ])));
      throw new TypeError("response lost after acceptance");
    };
    await assert.rejects(state.actions().ask(contact, 5, "hello"), /response lost after acceptance.*Delivery unconfirmed/);
    assert.equal(state.rows().length, 51);
    assert.equal(state.rows()[0].request, accepted);
    assert.equal(state.rows()[0].delivery, "unconfirmed");
    assert.equal(state.rows()[0].paid, paid);
    assert.deepEqual(state.rows().slice(1), before);
    // An unrelated new request must not prune an uncertain delivery either.
    await state.actions().create(7, "another");
    assert.ok(state.rows().some((row) => row.request === accepted));
    // Each actions() call recreates orchestration, as after a page reload.
    state.wallet.sendRequest = async (to, request) => { sent.push(request); throw "courier returned 507: mailbox full"; };
    await assert.rejects(state.actions().ask(contact, 5, "hello"), /courier returned 507: mailbox full.*Delivery unconfirmed/);
    assert.deepEqual(sent, [accepted, accepted]);
    assert.equal(state.rows().length, 51);
    assert.equal(state.rows()[0].request, accepted);
    assert.equal(state.rows()[0].delivery, "unconfirmed");
    assert.equal(state.rows()[0].lastDeliveryError, "courier returned 507: mailbox full");
    assert.equal(state.rows()[0].paid, paid);
    state.wallet.sendRequest = async (to, request) => { sent.push(request); };
    await state.actions().ask(contact, 5, "hello");
    assert.deepEqual(sent, [accepted, accepted, accepted]);
    assert.equal(state.rows().filter((row) => row.request === accepted).length, 1);
    assert.equal(state.rows()[0].paid, paid);
    assert.equal(state.rows()[0].delivery, "sent");
    assert.equal(state.rows()[0].lastDeliveryError, undefined);
    assert.equal(state.rows()[0].to, "Alice");
    assert.equal(state.rows().length, 50);
  }
});

test("local validation and storage failures stop before sending", async () => {
  const state = harness(fullHistory());
  let sends = 0;
  state.wallet.sendRequest = async () => { sends++; };
  state.wallet.parseRequest = async (request) => ({ address: request });
  await assert.rejects(state.actions().ask(contact, 5, "hello"), /no courier/);
  assert.equal(state.rows().length, 50);
  state.wallet.parseRequest = async (request) => ({ address: request, courier: "https://courier.test" });
  state.storage.setItem = () => { throw new Error("quota exceeded"); };
  await assert.rejects(state.actions().ask(contact, 5, "hello"), /quota exceeded/);
  assert.equal(sends, 0);
  assert.equal(state.rows().length, 50);
});

test("an ask waits for its asynchronous history transaction and never sends after a failed save", async () => {
  for (const fail of [false, true]) {
    const state = harness();
    let started;
    const writing = new Promise(resolve => { started = resolve; });
    let release;
    const ready = new Promise(resolve => { release = resolve; });
    state.storage.transact = async change => {
      started();
      await ready;
      if (fail) throw new Error("Storage full");
      return change(state.storage);
    };
    let sends = 0;
    state.wallet.sendRequest = async (to, request) => {
      sends++;
      assert.equal(state.rows()[0].request, request);
      assert.equal(state.rows()[0].delivery, "sending");
    };
    const pending = state.actions().ask(contact, 5, "hello");
    await writing;
    assert.equal(sends, 0);
    assert.deepEqual(state.rows(), []);
    release();
    if (fail) {
      await assert.rejects(pending, /Storage full/);
      assert.equal(sends, 0);
      assert.deepEqual(state.rows(), []);
    } else {
      await pending;
      assert.equal(sends, 1);
      assert.equal(state.rows()[0].delivery, "sent");
    }
  }
});

test("an ask waits for asynchronous payment reconciliation before issuing a request", async () => {
  const state = harness();
  let reconcile;
  const ready = new Promise(resolve => { reconcile = resolve; });
  let started;
  const reconciling = new Promise(resolve => { started = resolve; });
  let issued = 0;
  state.wallet.createRequest = async () => { issued++; return "new-request"; };
  const actions = createRequestActions({
    wallet: state.wallet, history: state.history,
    beforeAsk: async () => { started(); await ready; throw new Error("Payment history not saved"); },
  });
  const pending = actions.ask(contact, 5, "hello");
  await reconciling;
  assert.equal(issued, 0);
  reconcile();
  await assert.rejects(pending, /Payment history not saved/);
  assert.equal(issued, 0);
  assert.deepEqual(state.rows(), []);
});

test("unconfirmed attempts are bounded without evicting completed history", async () => {
  const unsettled = Array.from({ length: 50 }, (_, i) => ({ request: `uncertain-${i}`, to: "Bob", askedFrom: "bob", delivery: "unconfirmed" }));
  const before = [...unsettled, ...fullHistory()];
  const state = harness(before);
  let sends = 0;
  state.wallet.sendRequest = async () => { sends++; };
  await assert.rejects(state.actions().ask(contact, 5, "hello"), /Remove an unconfirmed request/);
  assert.equal(sends, 0);
  assert.deepEqual(state.rows(), before);
  assert.equal(keepRequestHistory([...before, { request: "too-old" }]).length, 100);
});

for (const amount of [5, null]) {
  test(`a fulfilled ${amount ? "fixed-amount" : "any-amount"} unconfirmed ask issues a fresh request for the same terms`, async () => {
    const state = harness();
    const sent = [];
    state.wallet.sendRequest = async (to, request) => { sent.push(request); throw new TypeError("response lost"); };
    await assert.rejects(state.actions().ask(contact, amount, "daily"), /Delivery unconfirmed/);
    const original = state.rows()[0];
    state.history.update((list) => list.map((row) => withPayments(row, [{ id: "paid-original", direction: "INCOMING", status: "RECEIVED", counterparty: original.address, amount: amount ?? 1 }])));
    assert.equal(state.rows()[0].delivery, "fulfilled");
    assert.equal(state.rows()[0].lastDeliveryError, undefined);
    state.wallet.sendRequest = async (to, request) => { sent.push(request); };
    await state.actions().ask(contact, amount, "daily");
    assert.notEqual(sent[0], sent[1]);
    assert.equal(state.rows().length, 2);
    assert.equal(state.rows()[0].paid, 0);
    assert.equal(state.rows()[1].paid, amount ?? 1);
  });
}

test("saved paid attempts are not reused or charged against the unconfirmed limit", async () => {
  const entries = Array.from({ length: 50 }, (_, i) => ({
    request: `paid-${i}`, address: `address-${i}`, to: "Alice", askedFrom: contact.request,
    amount: 5, memo: "daily", paid: 5, delivery: "unconfirmed",
  }));
  const state = harness(entries);
  let sent;
  state.wallet.sendRequest = async (to, request) => { sent = request; };
  await state.actions().ask(contact, 5, "daily");
  assert.equal(sent, "new-1");
  assert.equal(state.rows().length, 50);
  assert.ok(state.rows().filter((row) => row.request !== sent).every((row) => row.delivery === "fulfilled"));
  const restored = { ...entries[0] };
  assert.equal(withPayments(restored, []).delivery, "fulfilled", "stored payment totals must normalize without a fresh transfer");
});

test("a payment arriving before a lost response resolves the attempt without a delivery error", async () => {
  const state = harness();
  state.wallet.sendRequest = async (to, request) => {
    state.history.update((list) => list.map((row) => withPayments(row, [{ id: "fast-payment", direction: "INCOMING", status: "RECEIVED", counterparty: row.address, amount: 5 }])));
    throw new TypeError("response lost after payment");
  };
  await state.actions().ask(contact, 5, "daily");
  assert.equal(state.rows()[0].delivery, "fulfilled");
  assert.equal(state.rows()[0].paid, 5);
});

test("a missing receiving address keeps earlier uncertain attempts and removes unsent asks", async () => {
  const state = harness();
  const reason = "The saved wallet no longer holds this request's receiving address";
  const refuse = async () => { throw Object.assign(new Error(reason), { code: "RequestAddressMissing" }); };
  state.wallet.sendRequest = refuse;
  await assert.rejects(state.actions().ask(contact, 5, "hello"), { message: reason });
  assert.deepEqual(state.rows(), []);

  state.wallet.sendRequest = async () => { throw new TypeError("response lost"); };
  await assert.rejects(state.actions().ask(contact, 5, "hello"), /Delivery unconfirmed/);
  const earlier = state.rows()[0].request;

  state.wallet.sendRequest = refuse;
  await assert.rejects(state.actions().ask(contact, 5, "hello"), /earlier attempt is kept in Activity/);
  assert.equal(state.rows().length, 1);
  assert.equal(state.rows()[0].request, earlier);
  assert.equal(state.rows()[0].delivery, "unconfirmed");
  assert.equal(state.rows()[0].lastDeliveryError, reason);
});

for (const status of [400, 403, 404, 429, 507]) {
  test(`an explicit courier ${status} refusal preserves its reason without retaining a new attempt`, async () => {
    const before = fullHistory();
    const state = harness(before);
    // WASM exposes ClientError::Rejected as this exact outer status prefix.
    state.wallet.sendRequest = async () => { throw `courier returned ${status}: mailbox refused`; };
    await assert.rejects(state.actions().ask(contact, 5, "hello"), new RegExp(`courier returned ${status}: mailbox refused`));
    assert.deepEqual(state.rows(), before);
  });
}

for (const error of [
  new TypeError("connection lost"),
  "courier returned 408: timed out",
  "courier returned 500: storage sync failed",
  "courier returned a malformed response",
  "courier request failed: proxy says courier returned 507: mailbox full",
]) {
  const reason = typeof error === "string" ? error : error.message;
  test(`an uncertain delivery keeps its attempt and reason: ${reason}`, async () => {
    const state = harness();
    state.wallet.sendRequest = async () => { throw error; };
    await assert.rejects(state.actions().ask(contact, 5, "hello"), (failure) => {
      assert.ok(failure.message.includes(reason));
      assert.match(failure.message, /Delivery unconfirmed/);
      return true;
    });
    assert.equal(state.rows()[0].delivery, "unconfirmed");
    assert.equal(state.rows()[0].lastDeliveryError, reason);
  });
}

test("a failure to save a refusal still exposes the courier reason", async () => {
  const state = harness();
  state.wallet.sendRequest = async () => {
    state.storage.setItem = () => { throw new Error("quota exceeded"); };
    throw "courier returned 507: mailbox full";
  };
  await assert.rejects(state.actions().ask(contact, 5, "hello"), /courier returned 507: mailbox full.*Could not save the delivery result/);
  // The pre-send record is still durable even though cleanup could not save.
  assert.equal(state.rows()[0].delivery, "sending");
});


test("a late failed result cannot erase or downgrade another tab's confirmed retry", async () => {
  for (const failure of ["courier returned 403: refused", new TypeError("response lost")]) {
    let sharedQueue = Promise.resolve();
    const locked = change => {
      const result = sharedQueue.then(change);
      sharedQueue = result.catch(() => {});
      return result;
    };
    const driverOptions = { locked, getWallet: () => ({}), publicationRetries: {} };
    const firstDriver = createWalletDriver(driverOptions);
    const retryDriver = createWalletDriver(driverOptions);
    const values = new Map();
    const storage = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value), removeItem: key => values.delete(key) };
    const firstMetadata = createWalletMetadata({ storage, scope: ["test"], transact: change => firstDriver.serialized(change) });
    const retryMetadata = createWalletMetadata({ storage, scope: ["test"], transact: change => retryDriver.serialized(change) });
    firstMetadata.activate("same-wallet"); retryMetadata.activate("same-wallet");
    const firstHistory = createRequestHistory({ storage: firstMetadata.bind(), key: "glass_requests" });
    const retryHistory = createRequestHistory({ storage: retryMetadata.bind(), key: "glass_requests" });
    const received = [];
    const wallet = {
      createRequest: async () => "same-request",
      parseRequest: async request => ({ address: request, courier: "https://courier.test" }),
      courier: () => ({ current: "https://courier.test" }),
    };
    const retry = createRequestActions({
      wallet: { ...wallet, sendRequest: (to, request) => retryDriver.serialized(() => { received.push(request); }) },
      history: retryHistory, beforeAsk: () => retryHistory.update(list => list),
    });
    let retrying;
    const first = createRequestActions({
      wallet: { ...wallet, sendRequest: () => firstDriver.serialized(() => {
        // Existing calls in this tab precede the result save. The other tab
        // can take the shared lock between them and complete its retry first.
        for (let i = 0; i < 12; i++) firstDriver.serialized(() => {});
        retrying = retry.ask(contact, 5, "hello");
        throw failure;
      }) },
      history: firstHistory, beforeAsk: () => firstHistory.update(list => list),
    });
    // A stale failure may finish before the retry's acknowledgement once it
    // notices the newer attempt. Its UI error must never erase that attempt.
    const firstResult = await first.ask(contact, 5, "hello").catch(error => error);
    await retrying;
    if (firstResult) assert.match(firstResult.message, /refused|response lost/);
    assert.deepEqual(received, ["same-request"]);
    const saved = retryHistory.read();
    assert.equal(saved.length, 1, "the recipient's confirmed request must remain in Activity");
    assert.equal(saved[0].delivery, "sent");
    assert.equal(saved[0].lastDeliveryError, undefined);
    const paid = withPayments(saved[0], [{ id: "receipt", direction: "INCOMING", status: "RECEIVED", counterparty: "same-request", amount: 5 }]);
    assert.equal(paid.paid, 5, "the retained row can still attribute the recipient's payment");
  }
});

test("overlapping asks preserve newer attempts after refusal and confirmed delivery after retry failure", async () => {
  for (const refused of [true, false]) {
    const state = harness();
    let finishFirst;
    let rejectRetry;
    let firstSending;
    const firstStarted = new Promise(resolve => { firstSending = resolve; });
    let retrySending;
    const retryStarted = new Promise(resolve => { retrySending = resolve; });
    const first = createRequestActions({ history: state.history, wallet: { ...state.wallet,
      sendRequest: () => new Promise((resolve, reject) => {
        finishFirst = () => refused ? reject("courier returned 403: refused") : resolve();
        firstSending();
      }),
    } });
    const retry = createRequestActions({ history: state.history, wallet: { ...state.wallet,
      sendRequest: () => new Promise((resolve, reject) => { rejectRetry = reject; retrySending(); }),
    } });
    const firstResult = first.ask(contact, 5, "hello").catch(error => error);
    await firstStarted;
    const retryResult = retry.ask(contact, 5, "hello").catch(error => error);
    await retryStarted;
    const before = state.rows();
    finishFirst();
    const firstError = await firstResult;
    const settled = state.rows();
    if (refused) {
      assert.match(firstError.message, /courier returned 403: refused/);
      assert.deepEqual(settled, before, "an old failure must leave the newer attempt's state untouched");
    } else {
      assert.equal(firstError, undefined);
      assert.equal(settled[0].delivery, "sent");
    }
    rejectRetry(new TypeError("retry response lost"));
    const retryError = await retryResult;
    if (refused) {
      assert.match(retryError.message, /retry response lost/);
      assert.equal(state.rows()[0].delivery, "unconfirmed");
      assert.equal(state.rows()[0].lastDeliveryError, "retry response lost");
    } else {
      assert.equal(retryError, undefined);
      assert.deepEqual(state.rows(), settled, "any confirmed attempt is sufficient to keep delivery confirmed");
    }
  }
});
