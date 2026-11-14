import assert from "node:assert/strict";
import test from "node:test";
import { activityHistory } from "./activity.js";
import { faucetAdmissionPatch, faucetAskPaid, faucetPaymentIds } from "./faucet-asks.js";

const address = "faucet-address";
const welcome = { coin: "welcome-coin", amount: 5, address, timestamp: 1 };
const activity = (history = [], incoming = []) => activityHistory({ history, incoming, receipt: false, requests: [] }).transfers;
const received = (coin = welcome.coin, id = 7) => ({
  id, coin, direction: "received", amount: 5, counterparty: address,
  status: "confirmed", confirmation: "confirmed", timestamp: 2,
});

test("an older welcome confirming cannot settle a separate failed sign-in ask", () => {
  const preconfirmed = activity([], [welcome]);
  const ask = Object.freeze({
    address, provider: "github", state: "failed", note: "Sign-in cancelled",
    before: faucetPaymentIds(preconfirmed, address),
  });
  const confirmed = activity([received()]);

  assert.notEqual(preconfirmed[0].id, confirmed[0].id);
  assert.equal(faucetAskPaid(ask, confirmed), false);
  assert.equal(ask.state, "failed", "the separate failed ask stays available to retry");
});

test("a newly arriving coin answers the ask before and after receipt", () => {
  const ask = { address, before: faucetPaymentIds(activity([received()]), address) };
  const fresh = { ...welcome, coin: "claim-coin", amount: 100 };

  assert.equal(faucetAskPaid(ask, activity([], [fresh])), true);
  assert.equal(faucetAskPaid(ask, activity([received(fresh.coin, 8)])), true);
});

test("saved preconfirmed IDs still identify an older payment after receipt", () => {
  const legacyAsk = { address, before: ["incoming-welcome-coin"] };
  assert.equal(faucetAskPaid(legacyAsk, activity([received()])), false);
});

test("cached numeric IDs still identify payments when Activity later exposes their coins", () => {
  const cached = activity([received()]).map(({ coin, ...transfer }) => transfer);
  const ask = { address, before: faucetPaymentIds(cached, address) };
  assert.deepEqual(ask.before, ["7"]);
  assert.equal(faucetAskPaid(ask, activity([received()])), false);
});

test("only incoming payments to the faucet's saved address count", () => {
  const unrelated = activity([
    { ...received("sent-coin", 8), direction: "sent" },
    { ...received("other-coin", 9), counterparty: "other-address" },
  ]);
  assert.deepEqual(faucetPaymentIds(unrelated, address), []);
  assert.equal(faucetAskPaid({ address, before: [] }, unrelated), false);
  assert.equal(faucetAskPaid(null, activity([received()])), false);
});

test("proof recovery waits for receipt and can credit a coin already preconfirmed at ask time", () => {
  const preconfirmed = activity([], [welcome]);
  const ask = {
    address, state: "recovering", before: faucetPaymentIds(preconfirmed, address),
    payment_coins: [welcome.coin],
  };
  assert.equal(faucetAskPaid(ask, preconfirmed), false);
  assert.equal(faucetAskPaid(ask, activity([received()])), true);

  const alreadyReceived = activity([received()]);
  const laterRecovery = { ...ask, before: faucetPaymentIds(alreadyReceived, address) };
  assert.equal(faucetAskPaid(laterRecovery, alreadyReceived), true, "a proof already held satisfies recovery without another coin");
});

test("recovery requires every exact target, not an unrelated completed daily claim", () => {
  const claim = received("claim-coin", 8);
  const ask = { address, recovery: true, payment_coins: [welcome.coin, claim.coin] };
  assert.equal(faucetAskPaid(ask, activity([claim])), false);
  assert.equal(faucetAskPaid(ask, activity([claim], [welcome])), false);
  assert.equal(faucetAskPaid(ask, activity([received(), claim])), true);
  assert.equal(faucetAskPaid({ ...ask, payment_coins: null }, activity([received(), claim])), false,
    "legacy recovery without target identities cannot guess from prior payments");
});

test("new admission overrides prior recovery and excludes a completed claim in the baseline", () => {
  const baseline = activity([received("claim-coin", 8)]);
  const ask = { address, recovery: true, before: faucetPaymentIds(baseline, address) };
  const patch = faucetAdmissionPatch(ask, "new", { payment_coins: [] }, ["claim-coin"]);
  assert.equal(patch.recovery, false);
  assert.equal(patch.state, "queued");
  assert.equal(faucetAskPaid({ ...ask, ...patch }, baseline), false);
  assert.equal(faucetAskPaid({ ...ask, ...patch }, [...activity([received()]), ...baseline]), true);
});

test("pending queue without made coins cannot be answered by stale remembered targets", () => {
  const patch = faucetAdmissionPatch({ recovery: true }, "pending", { payment_coins: [] }, ["old-welcome"]);
  assert.equal(patch.recovery, false);
  assert.equal(patch.payment_coins, null);
});

test("an absent current recovery target set cannot reuse an old cached subset", () => {
  const ask = { address, recovery: true, payment_coins: [welcome.coin] };
  const patch = faucetAdmissionPatch(ask, "redelivering", {});
  assert.equal(patch.payment_coins, null);
  assert.equal(faucetAskPaid({ ...ask, ...patch }, activity([received()])), false);
});
