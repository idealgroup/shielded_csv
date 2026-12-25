import assert from "node:assert/strict";
import { makeView, requireView, sameView, walletChanged } from "./wallet-view.js";
import test from "node:test";

import { LIGHTNING_ONLY,
  MAX_BRIDGE_STATUS_BYTES, MAX_KEPT_GATES, RESERVED_MS, WITHDRAWAL_CHECK_MS, WITHDRAWAL_RETRY_MS, WITHDRAW_RECHECK_MS, WITHDRAWAL_DRAFT_MS, claimWithdrawals, createWithdrawRails, createWithdrawalDrafts, createWithdrawalTokens, createWithdrawals, isPostAddress, l1Name, postIntent, postText,
  retryableWithdrawal, settleTokens, tokenLocks, unsettledWithdrawal, withdrawWithTokens, withdrawalCheckDue, withdrawalFee, withdrawalLabel, withdrawalMemo, withdrawalRefusal, withdrawalWindowNotice,
} from "./withdraw.js";

function memory() {
  const map = new Map();
  return {
    getItem: (k) => map.get(k) ?? null,
    setItem: (k, v) => map.set(k, String(v)),
    removeItem: (k) => map.delete(k),
    key: (i) => [...map.keys()][i] ?? null,
    get length() { return map.size; },
  };
}

test("a recorded Bitcoin payout ends withdrawal polling", () => {
  const recorded = { kind: "onchain", state: "payout_recorded" };
  assert.equal(withdrawalLabel(recorded), "Payout recorded");
  assert.equal(withdrawalMemo(recorded), "");
  assert.equal(unsettledWithdrawal(recorded.state), false);
  assert.equal(retryableWithdrawal(recorded.state), false);
  assert.equal(withdrawalCheckDue([recorded], WITHDRAWAL_RETRY_MS), false);
});

const gate = { issuer: "https://bridge.example", epoch: "one", tokens: 3, require: ["@ShieldedCSV"] };
const POST = "https://x.com/a/status/1";

test("tokens are handed out once each, and stay used across a second claim of the post", () => {
  const store = createWithdrawalTokens({ storage: memory() });
  assert.equal(store.take("me", gate), null);
  assert.equal(store.left("me", gate), 0);
  store.save("me", gate, POST, ["t0", "t1", "t2"]);
  assert.equal(store.left("me", gate), 3);
  assert.equal(store.take("me", gate), "t0");
  assert.equal(store.take("me", gate), "t1");
  assert.equal(store.left("me", gate), 1);
  // The same post claimed again gives the same tokens: those used stay used.
  store.save("me", gate, POST, ["t0", "t1", "t2"]);
  assert.equal(store.take("me", gate), "t2");
  assert.equal(store.take("me", gate), null);
  assert.equal(store.post("me", gate), POST);
});

test("updating a gate's batch preserves used and in-flight tokens", () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["used", "in-flight"]);
  store.take("me", gate);
  store.take("me", gate, { reserve: true });
  const before = store.reserved("me", gate);
  store.save("me", gate, POST, ["used", "in-flight", "new"]);
  assert.deepEqual(store.reserved("me", gate), before);
  assert.equal(store.take("me", gate), "new");
  assert.equal(store.take("me", gate), null);
});

test("another wallet or another epoch holds none of them", () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0"]);
  assert.equal(store.left("you", gate), 0);
  assert.equal(store.left("me", { ...gate, epoch: "two" }), 0);
  assert.equal(store.left("me", { ...gate, issuer: "https://other.example" }), 0);
  // Tokens that differ are a new batch: none of it is used yet.
  store.take("me", gate);
  store.save("me", gate, "https://x.com/a/status/2", ["u0"]);
  assert.equal(store.take("me", gate), "u0");
});

test("two tabs taking are never handed the same token, down to the last", () => {
  // Two stores over one storage are two tabs; each take reads and writes
  // in one step, as it does under the tabs' lock.
  const storage = memory();
  const one = createWithdrawalTokens({ storage });
  const two = createWithdrawalTokens({ storage });
  one.save("me", gate, POST, ["t0", "t1"]);
  assert.equal(one.take("me", gate, { reserve: true }), "t0");
  assert.equal(two.take("me", gate, { reserve: true }), "t1");
  assert.equal(one.take("me", gate, { reserve: true }), null);
  assert.equal(two.take("me", gate, { reserve: true }), null);
});

test("a taken token is used across a page closure, whatever became of the withdrawal", async () => {
  // The page closes after the token is taken and the bridge has the claim:
  // a new store over the same storage is the page loading again.
  const storage = memory();
  const before = createWithdrawalTokens({ storage });
  before.save("me", gate, POST, ["t0"]);
  assert.equal(before.take("me", gate, { reserve: true, now: 1000 }), "t0");
  const after = createWithdrawalTokens({ storage });
  assert.equal(after.take("me", gate), null, "the last token is not handed out again");
  // The wallet knows the token went with a withdrawal: it stays used,
  // however long ago it was reserved.
  await settleTokens({ tokens: after, owner: "me", gate, used: async (token) => token === "t0", now: 1000 + 10 * RESERVED_MS });
  assert.equal(after.left("me", gate), 0);
  assert.deepEqual(after.reserved("me", gate), []);
  after.save("me", gate, POST, ["t0"]);
  assert.equal(after.left("me", gate), 0);
});

test("a reserved token comes back only when the wallet knows of no withdrawal with it", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  assert.equal(store.take("me", gate, { reserve: true, now: 1000 }), "t0");
  const none = async () => false;
  // Moments later: the reservation may still be someone's work in hand,
  // and is left alone.
  await settleTokens({ tokens: store, owner: "me", gate, used: none, now: 1000 + RESERVED_MS - 1 });
  assert.equal(store.left("me", gate), 1);
  // Old enough to be nobody's: back.
  await settleTokens({ tokens: store, owner: "me", gate, used: none, now: 1000 + RESERVED_MS });
  assert.equal(store.take("me", gate, { reserve: true, now: 5000 }), "t0");
  // The withdrawal itself says it made nothing: back at once.
  store.release("me", gate, "t0");
  assert.equal(store.left("me", gate), 2);
});

test("a restored browser learns from the wallet which tokens are used", async () => {
  // The post claimed again in a fresh browser: nothing known here, but the
  // restored wallet's withdrawals used the first two tokens.
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1", "t2"]);
  await settleTokens({ tokens: store, owner: "me", gate, used: async (token) => token === "t0" || token === "t1" });
  assert.equal(store.left("me", gate), 1);
  assert.equal(store.take("me", gate), "t2");
});

test("one tab giving its token back leaves another tab's reservation alone", async () => {
  const storage = memory();
  const one = createWithdrawalTokens({ storage });
  const two = createWithdrawalTokens({ storage });
  one.save("me", gate, POST, ["t0", "t1", "t2"]);
  assert.equal(one.take("me", gate, { reserve: true, now: 1000 }), "t0");
  assert.equal(two.take("me", gate, { reserve: true, now: 1001 }), "t1");
  // The first tab's withdrawal made nothing: its token is back, though one
  // was handed out after it. The second's is untouched, still reserved and
  // not handed to anyone else.
  one.release("me", gate, "t0");
  assert.deepEqual(two.reserved("me", gate).map((r) => r.token), ["t1"]);
  assert.equal(two.take("me", gate), "t0");
  assert.equal(two.take("me", gate), "t2");
  assert.equal(two.take("me", gate), null);
});

// The token of a Lightning payment that failed: used while its coin is out,
// then good for Lightning alone, until a payment with it is paid.
test("the token of a Lightning payment that came back is usable again, for Lightning only", async () => {
  const storage = memory();
  const store = createWithdrawalTokens({ storage });
  store.save("me", gate, POST, ["t0", "t1"]);
  let state = false;
  const used = async (token) => (token === "t1" ? state : false);
  const settle = (options = {}) => settleTokens({ tokens: store, owner: "me", gate, used, ...options });
  const pay = (withdraw) => withdrawWithTokens({ withdraw, used, tokens: store, owner: "me", gate, verify: true, lightning: true });
  const bitcoin = (withdraw) => withdrawWithTokens({ withdraw, used, tokens: store, owner: "me", gate });
  assert.equal(store.take("me", gate), "t0");
  assert.equal(await pay(async (token) => ((state = true), token)), "t1");
  await settle();
  assert.equal(store.left("me", gate, { lightning: true }), 0, "its payment is under way");
  state = LIGHTNING_ONLY;
  await settle();
  assert.equal(store.left("me", gate, { lightning: true }), 1);
  assert.equal(store.left("me", gate), 0);
  await assert.rejects(bitcoin(async () => assert.fail("no Bitcoin withdrawal takes it")), (e) => e.noTokens);
  assert.equal(await claimWithdrawals({
    list: async (token) => (assert.equal(token, undefined), [{ id: 7, needs_token: true }]),
    gate: async () => ({ gate, owner: "me" }), tokens: store,
  }).then((list) => list.length), 1, "nor a waiting one");
  // The same after a reload, and after the post is claimed again.
  const again = createWithdrawalTokens({ storage });
  again.save("me", gate, POST, ["t0", "t1"]);
  assert.deepEqual([again.left("me", gate), again.left("me", gate, { lightning: true })], [0, 1]);

  // A retry that makes nothing gives it back, for Lightning still.
  await assert.rejects(pay(async () => { throw Object.assign(new Error("no"), { paymentOutcome: "not-made" }); }));
  assert.deepEqual([store.left("me", gate), store.left("me", gate, { lightning: true })], [0, 1]);
  // While one is being made, nothing settles its token from the last one.
  await pay(async (token) => {
    await settle({ held: async () => true });
    assert.equal(store.left("me", gate, { lightning: true }), 0);
    state = true;
    return token;
  });
  await settle();
  assert.equal(store.left("me", gate, { lightning: true }), 0, "paid: used for good");
});

test("a payment another tab makes with a returned token is not undone by an earlier answer", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0"]);
  await settleTokens({ tokens: store, owner: "me", gate, used: async () => LIGHTNING_ONLY });
  const used = async () => {
    // The wallet's answer is on its way when the other tab pays with it.
    assert.equal(store.take("me", gate, { reserve: true, lightning: true }), "t0");
    store.spend("me", gate, "t0");
    return LIGHTNING_ONLY;
  };
  await settleTokens({ tokens: store, owner: "me", gate, used });
  assert.equal(store.left("me", gate, { lightning: true }), 0);
});

test("a restored browser finds a returned Lightning token by the wallet, and Lightning takes it first", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  const used = async (token) => (token === "t1" ? LIGHTNING_ONLY : false);
  await settleTokens({ tokens: store, owner: "me", gate, used });
  assert.deepEqual([store.left("me", gate), store.left("me", gate, { lightning: true })], [1, 2]);
  assert.equal(store.take("me", gate, { lightning: true }), "t1", "leaving the other for either");
  assert.equal(store.take("me", gate), "t0");
  // Not settled yet, and offered on-chain: the wallet refuses it, and it is
  // kept for Lightning.
  const late = createWithdrawalTokens({ storage: memory() });
  late.save("me", gate, POST, ["t1"]);
  const withdraw = async () => { throw Object.assign(new Error("in use"), { tokenRefused: true, paymentOutcome: "not-made" }); };
  await assert.rejects(withdrawWithTokens({ withdraw, used, tokens: late, owner: "me", gate }), (e) => e.noTokens);
  assert.deepEqual([late.left("me", gate), late.left("me", gate, { lightning: true })], [0, 1]);
});

// A wallet and a bridge for `withdrawWithTokens`: the bridge has taken
// `spent`; `fail` makes the withdrawal throw, before or after its coin.
// `went` is the wallet's record of the tokens its withdrawals were given,
// shared by every tab of the wallet.
function withdrawing({ spent = [], fail = null, went = new Set() } = {}) {
  const state = { went, tried: [] };
  return {
    state,
    used: async (token) => went.has(token),
    withdraw: async (token) => {
      state.tried.push(token);
      if (spent.includes(token)) throw Object.assign(new Error("spent"), { tokenRefused: true, paymentOutcome: "not-made" });
      // Each failure says what it made, as the wallet's do (`attempt`).
      if (fail === "before") throw Object.assign(new Error("the publisher is out of reach"), { paymentOutcome: "not-made" });
      went.add(token);
      // Made, though nothing names the payment (its id could not be read).
      if (fail === "after") throw Object.assign(new Error("the bridge is out of reach"), { paymentOutcome: "made" });
      return { token };
    },
  };
}

test("a withdrawal passes over tokens the bridge refuses before any coin is made", async () => {
  // A restored browser: the post claimed again, nothing known to be used,
  // though the bridge has taken the first two tokens.
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1", "t2"]);
  const w = withdrawing({ spent: ["t0", "t1"] });
  const made = await withdrawWithTokens({ withdraw: w.withdraw, used: w.used, tokens: store, owner: "me", gate });
  assert.deepEqual(w.state.tried, ["t0", "t1", "t2"]);
  assert.equal(made.token, "t2");
  assert.deepEqual([...w.state.went], ["t2"], "one coin, made with the token the bridge takes");
  assert.equal(store.left("me", gate), 0);
});

test("with every token spent, nothing is made", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  const w = withdrawing({ spent: ["t0", "t1"] });
  await assert.rejects(withdrawWithTokens({ withdraw: w.withdraw, used: w.used, tokens: store, owner: "me", gate }), (e) => e.noTokens === true);
  assert.equal(w.state.went.size, 0);
  assert.equal(store.left("me", gate), 0);
  // And with none kept at all.
  const empty = createWithdrawalTokens({ storage: memory() });
  await assert.rejects(withdrawWithTokens({ withdraw: w.withdraw, used: w.used, tokens: empty, owner: "me", gate }), (e) => e.noTokens === true);
});

test("a failed withdrawal keeps its token only if its coin was made", async () => {
  const none = createWithdrawalTokens({ storage: memory() });
  none.save("me", gate, POST, ["t0"]);
  const before = withdrawing({ fail: "before" });
  await assert.rejects(withdrawWithTokens({ withdraw: before.withdraw, used: before.used, tokens: none, owner: "me", gate }), (e) => e.withdrawalMade === false);
  assert.equal(none.left("me", gate), 1, "no coin: the token is back");

  const coin = createWithdrawalTokens({ storage: memory() });
  coin.save("me", gate, POST, ["t0"]);
  const after = withdrawing({ fail: "after" });
  await assert.rejects(withdrawWithTokens({ withdraw: after.withdraw, used: after.used, tokens: coin, owner: "me", gate }), (e) => e.withdrawalMade === true);
  assert.equal(coin.left("me", gate), 0, "the coin was made: the token went with it");

  // The wallet cannot be asked afterwards: the token stays taken.
  const unknown = createWithdrawalTokens({ storage: memory() });
  unknown.save("me", gate, POST, ["t0"]);
  await assert.rejects(
    withdrawWithTokens({
      withdraw: async () => { throw new Error("lost"); },
      used: async () => { throw new Error("locked"); },
      tokens: unknown, owner: "me", gate,
    }),
  );
  assert.equal(unknown.left("me", gate), 0);
  assert.deepEqual(unknown.reserved("me", gate).map((r) => r.token), ["t0"], "still reserved, for a later settling");
});

test("a withdrawal another tab makes meanwhile does not cost a failed one its token", async () => {
  // Two tabs of one wallet, one storage. Each takes its own token; the
  // first makes its coin, the second fails before making anything. The
  // second's token is unused at the bridge and must stay usable here.
  const storage = memory();
  const went = new Set();
  const one = createWithdrawalTokens({ storage });
  const two = createWithdrawalTokens({ storage });
  one.save("me", gate, POST, ["t0", "t1"]);
  const first = withdrawing({ went });
  const second = withdrawing({ went, fail: "before" });
  // The second tab's withdrawal is under way when the first one lands.
  let landed;
  const slow = {
    used: second.used,
    withdraw: async (token) => {
      await landed;
      return second.withdraw(token);
    },
  };
  let land;
  landed = new Promise((resolve) => { land = resolve; });
  const failing = withdrawWithTokens({ withdraw: slow.withdraw, used: slow.used, tokens: two, owner: "me", gate });
  // The failure says it made nothing, though the wallet gained a payment
  // while it ran: it is shown, with its Retry, and not taken for sent.
  const failed = assert.rejects(failing, (e) => e.withdrawalMade === false);
  // The second tab took t0 first; the first tab gets t1 and makes its coin.
  const made = await withdrawWithTokens({ withdraw: first.withdraw, used: first.used, tokens: one, owner: "me", gate });
  assert.equal(made.token, "t1");
  land();
  await failed;
  assert.deepEqual([...went], ["t1"]);
  // t0 made no coin, and is unspent at the bridge: it is usable here
  // still, although a token handed out after it has gone.
  assert.deepEqual(two.reserved("me", gate), []);
  assert.equal(two.left("me", gate), 1);
  assert.equal(one.take("me", gate), "t0");
});

test("without a gate a failure still says whether its coin was made", async () => {
  const tokens = createWithdrawalTokens({ storage: memory() });
  const run = (error) => withdrawWithTokens({ withdraw: async () => { throw error; }, used: async () => false, tokens, owner: "me", gate: null });
  await assert.rejects(run(Object.assign(new Error("the bridge cannot be reached"), { paymentOutcome: "not-made" })), (e) => e.withdrawalMade === false && e.withdrawalOutcome === "not-made");
  await assert.rejects(run(Object.assign(new Error("publishing failed"), { paymentOutcome: "made" })), (e) => e.withdrawalMade === true);
  // A payment id is no evidence of its own: what the wallet says is.
  await assert.rejects(run(Object.assign(new Error("refused"), { withdrawalId: 0, paymentOutcome: "not-made" })), (e) => e.withdrawalMade === false);
  // One that says nothing is unknown, and never offered again.
  await assert.rejects(run(new Error("lost")), (e) => e.withdrawalOutcome === "unknown" && e.withdrawalMade === false);
  // With every token spent nothing was made either.
  const spent = createWithdrawalTokens({ storage: memory() });
  await assert.rejects(withdrawWithTokens({ withdraw: async () => ({}), used: async () => false, tokens: spent, owner: "me", gate }), (e) => e.noTokens && e.withdrawalMade === false);
});

test("a bridge with no gate takes no token", async () => {
  const tried = [];
  await withdrawWithTokens({ withdraw: async (token) => tried.push(token), made: async () => 0, tokens: createWithdrawalTokens({ storage: memory() }), owner: "me", gate: null });
  assert.deepEqual(tried, [null]);
});

// A bridge that has already taken `spent` tokens, and a wallet with one
// withdrawal whose claim it refused for its token.
function refusing(spent) {
  const calls = [];
  let state = "unclaimed";
  const list = async (token) => {
    calls.push(token ?? null);
    const tried = token !== undefined && state === "unclaimed";
    if (tried && !spent.includes(token)) state = "acknowledged";
    return [{ id: 7, state, needs_token: state === "unclaimed", token_tried: tried }];
  };
  return { calls, list };
}

test("recovery passes over tokens spent before this browser knew of them", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1", "t2"]);
  const bridge = refusing(["t0", "t1"]);
  const list = await claimWithdrawals({ list: bridge.list, gate: async () => ({ gate, owner: "me" }), tokens: store });
  assert.deepEqual(bridge.calls, [null, "t0", "t1", "t2"]);
  assert.equal(list[0].state, "acknowledged");
  assert.equal(store.left("me", gate), 0);
});

test("recovery takes its token before offering it, so a page closed mid-claim leaves it used", async () => {
  const storage = memory();
  const store = createWithdrawalTokens({ storage });
  store.save("me", gate, POST, ["t0"]);
  let left = null;
  let calls = 0;
  // The page closes while the claim is with the bridge: the call never
  // returns here, and what a reloaded page would find is read meanwhile.
  await assert.rejects(
    claimWithdrawals({
      list: async (token) => {
        if (!calls++) return [{ id: 7, state: "unclaimed", needs_token: true, token_tried: false }];
        assert.equal(token, "t0");
        left = createWithdrawalTokens({ storage }).left("me", gate);
        throw new Error("closed");
      },
      gate: async () => ({ gate, owner: "me" }),
      tokens: store,
    }),
  );
  assert.equal(left, 0, "used on disk before the claim went out");
  assert.equal(store.left("me", gate), 0, "and still used after an answer that never came");
});

test("recovery stops when the tokens run out, and gives back one nothing took", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  const all = refusing(["t0", "t1"]);
  const list = await claimWithdrawals({ list: all.list, gate: async () => ({ gate, owner: "me" }), tokens: store });
  assert.deepEqual(all.calls, [null, "t0", "t1"]);
  assert.equal(list[0].needs_token, true);
  assert.equal(store.left("me", gate), 0);

  // The bridge could not be reached with the token: the answer says no
  // withdrawal was given it, so it is there for the next check.
  const kept = createWithdrawalTokens({ storage: memory() });
  kept.save("me", gate, POST, ["t0"]);
  let asked = 0;
  await claimWithdrawals({
    list: async () => (asked++, [{ id: 7, state: "unclaimed", needs_token: true, token_tried: false }]),
    gate: async () => ({ gate, owner: "me" }),
    tokens: kept,
  });
  assert.equal(asked, 2);
  assert.equal(kept.left("me", gate), 1);
});

// After the network's bridge moves from A to B, a withdrawal made at A is
// claimed at A, and B's tokens are no good there: they are never taken for
// it, nor offered to it, and it waits for a token of A's own.
test("a withdrawal at another bridge is offered none of the current bridge's tokens", async () => {
  const atA = { ...gate, issuer: "https://a.example", key: "aa" };
  const atB = { ...gate, issuer: "https://b.example", key: "bb" };
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", atB, POST, ["b0", "b1", "b2"]);
  const offered = [];
  const asked = [];
  const list = await claimWithdrawals({
    list: async (token, id) => {
      offered.push([token ?? null, id ?? null]);
      return [{ id: 4, bridge: "https://a.example", state: "unclaimed", needs_token: true, token_tried: false }];
    },
    gate: async (withdrawal) => (asked.push(withdrawal.bridge), { gate: withdrawal.bridge === "https://a.example" ? atA : atB, owner: "me" }),
    tokens: store,
  });
  assert.deepEqual(asked, ["https://a.example"], "the gate is asked of the withdrawal's own bridge");
  assert.deepEqual(offered, [[null, null]], "nothing is offered");
  assert.equal(list[0].needs_token, true, "it waits");
  assert.equal(store.left("me", atB), 3, "and none of B's tokens is taken");
  // Even one gate apart in its key alone: another bridge's tokens.
  assert.equal(store.left("me", { ...atB, key: "cc" }), 0);
});

test("saving one gate's tokens leaves another gate's count, spent and reserved marks as they were", () => {
  const atA = { ...gate, issuer: "https://a.example", key: "aa" };
  const atB = { ...gate, issuer: "https://b.example", key: "bb" };
  const storage = memory();
  const store = createWithdrawalTokens({ storage });
  store.save("me", atA, POST, ["a0", "a1", "a2", "a3"]);
  assert.equal(store.take("me", atA), "a0");
  assert.equal(store.take("me", atA, { reserve: true, now: 1000 }), "a1");
  store.save("me", atB, "https://x.com/b/status/2", ["b0", "b1"]);
  assert.equal(store.left("me", atA), 2);
  assert.deepEqual(store.reserved("me", atA).map(({ token, at }) => ({ token, at })), [{ token: "a1", at: 1000 }]);
  assert.equal(store.post("me", atA), POST);
  assert.equal(store.left("me", atB), 2);
  // A store loading afresh, a page reloaded, finds both.
  const reloaded = createWithdrawalTokens({ storage });
  assert.equal(reloaded.take("me", atA), "a2");
  assert.equal(reloaded.take("me", atB), "b0");
  // Another wallet restored in this browser keeps its own, and leaves these.
  reloaded.save("you", atA, "https://x.com/c/status/3", ["c0"]);
  assert.equal(reloaded.left("me", atA), 1);
  assert.equal(reloaded.left("you", atA), 1);
});

test("two gates differing in their key alone are kept apart", () => {
  const one = { ...gate, key: "02aa" };
  const two = { ...gate, key: "02bb" };
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", one, POST, ["a0", "a1"]);
  store.save("me", two, POST, ["b0"]);
  assert.equal(store.left("me", one), 2);
  assert.equal(store.left("me", two), 1);
  assert.equal(store.take("me", two), "b0");
  assert.equal(store.take("me", two), null);
  assert.equal(store.take("me", one), "a0");
});

test("the one record browsers once kept is still read, and survives a save for another gate", () => {
  const atA = { ...gate, key: "02aa" };
  const atB = { ...gate, issuer: "https://b.example", key: "02bb" };
  const storage = memory();
  // Kept before the gate's key was recorded: it matches on issuer and epoch.
  storage.setItem("glass_withdrawal_tokens", JSON.stringify({ owner: "me", issuer: gate.issuer, epoch: gate.epoch, post: POST, tokens: ["t0", "t1", "t2"], spent: { t0: true, t1: true }, reserved: { t1: { at: 7 } } }));
  const store = createWithdrawalTokens({ storage });
  assert.equal(store.left("me", atA), 1);
  assert.equal(store.left("you", atA), 0, "only for its own wallet");
  assert.equal(store.left("me", { ...atA, epoch: "two" }), 0, "and its own epoch");
  store.save("me", atB, POST, ["b0"]);
  assert.equal(store.left("me", atA), 1, "another gate's save leaves it");
  assert.deepEqual(store.reserved("me", atA), [{ token: "t1", at: 7 }]);
  // Written for its gate, it moves to that gate's own record, marks and all,
  // and no longer stands for a gate under another key.
  assert.equal(store.take("me", atA), "t2");
  assert.equal(storage.getItem("glass_withdrawal_tokens"), null);
  assert.equal(store.left("me", atA), 0);
  assert.deepEqual(store.reserved("me", atA), [{ token: "t1", at: 7 }]);
  assert.equal(store.left("me", { ...atA, key: "02cc" }), 0);
  assert.equal(store.left("me", atB), 1);
});

test("a wallet keeps a bounded number of used-up gates, dropping the one saved longest ago", () => {
  const storage = memory();
  const store = createWithdrawalTokens({ storage });
  const gateN = (n) => ({ ...gate, epoch: `e${n}`, key: "02aa" });
  const post = (n) => `https://x.com/me/status/${n}`;
  store.save("you", gateN(0), post(0), ["y0"], { now: 0 });
  store.take("you", gateN(0));
  // Every gate's one token is used, with no reservation left.
  for (let n = 0; n <= MAX_KEPT_GATES; n++) {
    store.save("me", gateN(n), post(n), [`t${n}`], { now: 10 + n });
    store.take("me", gateN(n));
  }
  assert.equal(store.post("me", gateN(0)), null, "the oldest is dropped");
  for (let n = 1; n <= MAX_KEPT_GATES; n++) assert.equal(store.post("me", gateN(n)), post(n));
  assert.equal(store.post("you", gateN(0)), post(0), "another wallet's are not counted against it");
  // Saving a gate's tokens again keeps it among the newest.
  store.save("me", gateN(1), post(1), ["t1"], { now: 100 });
  store.save("me", gateN(99), post(99), ["t99"], { now: 101 });
  assert.equal(store.post("me", gateN(1)), post(1));
  assert.equal(store.post("me", gateN(2)), null);
});

// A gate with an unused token, or a token reserved for a withdrawal being
// made, still has something a waiting withdrawal needs: it outlasts any
// number of gates saved since, with its post, and used-up ones go instead.
test("a gate with an unused or reserved token is never dropped for newer gates", () => {
  const store = createWithdrawalTokens({ storage: memory() });
  const gateN = (n) => ({ ...gate, epoch: `e${n}`, key: "02aa" });
  const post = (n) => `https://x.com/me/status/${n}`;
  // The oldest keeps a spare token; the next has its only token reserved.
  store.save("me", gateN(0), post(0), ["s0", "s1"], { now: 1 });
  assert.equal(store.take("me", gateN(0)), "s0");
  store.save("me", gateN(1), post(1), ["r0"], { now: 2 });
  assert.equal(store.take("me", gateN(1), { reserve: true, now: 7 }), "r0");
  for (let n = 2; n < 2 * MAX_KEPT_GATES; n++) {
    store.save("me", gateN(n), post(n), [`t${n}`], { now: 10 + n });
    store.take("me", gateN(n));
  }
  assert.equal(store.left("me", gateN(0)), 1, "the spare token is kept");
  assert.equal(store.post("me", gateN(0)), post(0));
  assert.deepEqual(store.reserved("me", gateN(1)).map(({ token, at }) => ({ token, at })), [{ token: "r0", at: 7 }], "the reservation is kept");
  assert.equal(store.post("me", gateN(1)), post(1));
  assert.equal(store.post("me", gateN(2)), null, "a used-up gate went instead");
  assert.equal(store.post("me", gateN(2 * MAX_KEPT_GATES - 1)), post(2 * MAX_KEPT_GATES - 1));
  // Gates that all still hold a token are all kept, past the bound.
  const spare = createWithdrawalTokens({ storage: memory() });
  for (let n = 0; n < 2 * MAX_KEPT_GATES; n++) spare.save("me", gateN(n), post(n), [`t${n}`], { now: n });
  for (let n = 0; n < 2 * MAX_KEPT_GATES; n++) assert.equal(spare.left("me", gateN(n)), 1);
});

// Recovery offers a gate's last token and, while the wallet is still
// answering, tokens are saved for enough other gates to drop used-up
// records. The token in flight is reserved and held, so its gate's record
// stays, and an answer that it was not given finds the record to give it
// back to, post and all.
test("a token offered in recovery keeps its gate's record until the wallet answers", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  const gateN = (n) => ({ ...gate, epoch: `e${n}`, key: "02aa" });
  const post = (n) => `https://x.com/me/status/${n}`;
  store.save("me", gateN(0), post(0), ["last"], { now: 1 });
  const waiting = { id: 1, bridge: "https://bridge.test", state: "unclaimed", needs_token: true, token_tried: false };
  const held = [];
  let answers = 0;
  const run = (answer) => claimWithdrawals({
    list: async (token) => {
      if (!token) return [waiting];
      answers++;
      assert.deepEqual(store.reserved("me", gateN(0)).map((r) => r.token), ["last"], "reserved while offered");
      assert.deepEqual(held, ["last"], "and held");
      for (let n = 1; n <= 2 * MAX_KEPT_GATES; n++) {
        store.save("me", gateN(n), post(n), [`t${n}`], { now: 10 + n });
        store.take("me", gateN(n));
      }
      return answer();
    },
    gate: async () => ({ gate: gateN(0), owner: "me" }),
    tokens: store,
    hold: async (token, fn) => {
      held.push(token);
      try { return await fn(); } finally { held.pop(); }
    },
  });
  // The wallet did not give the token to the withdrawal: it is unused again.
  await run(() => [waiting]);
  assert.equal(answers, 1);
  assert.deepEqual(held, []);
  assert.equal(store.left("me", gateN(0)), 1);
  assert.deepEqual(store.reserved("me", gateN(0)), []);
  assert.equal(store.post("me", gateN(0)), post(0));
  // The wallet does not answer: the token stays reserved, for the wallet's
  // record to settle, and the record with it.
  await assert.rejects(run(() => { throw new Error("no answer"); }), /no answer/);
  assert.deepEqual(held, []);
  assert.equal(store.left("me", gateN(0)), 0);
  assert.deepEqual(store.reserved("me", gateN(0)).map((r) => r.token), ["last"]);
  assert.equal(store.post("me", gateN(0)), post(0));
  await settleTokens({ tokens: store, owner: "me", gate: gateN(0), used: async () => false, held: async () => false });
  assert.equal(store.left("me", gateN(0)), 1);
  // The wallet gave it to the withdrawal: used, with no reservation left.
  await run(() => [{ ...waiting, state: "acknowledged", needs_token: false, token_tried: true }]);
  assert.equal(store.left("me", gateN(0)), 0);
  assert.deepEqual(store.reserved("me", gateN(0)), []);
});

// Two tabs share one gate's record. A write reads the record and writes it
// back whole, so each is made under the tabs' lock: another tab that takes
// a token while a claim is being settled, or a withdrawal finished, waits
// for that write, and its reservation is not written over.
test("settling a token does not write over a token another tab takes meanwhile", async () => {
  // The tabs' lock: one holder at a time, the rest in turn. A free lock
  // runs its holder at once, as a write outside any lock would run.
  const mutex = () => {
    let held = false;
    const queue = [];
    const next = () => {
      const job = queue.shift();
      if (job) job();
      else held = false;
    };
    return (fn) => new Promise((resolve, reject) => {
      const run = () => Promise.resolve().then(fn).then(resolve, reject).finally(next);
      const now = () => {
        let result;
        try { result = fn(); } catch (e) { reject(e); next(); return; }
        Promise.resolve(result).then(resolve, reject).finally(next);
      };
      if (held) queue.push(run);
      else { held = true; now(); }
    });
  };
  // The other tab takes a token just after this tab next reads the record,
  // before it can write back what it read.
  const shared = (onRead) => {
    const storage = memory();
    const getItem = (k) => {
      const value = storage.getItem(k);
      onRead.fire();
      return value;
    };
    return { ...storage, get length() { return storage.length; }, getItem };
  };
  const scenario = async (settle) => {
    const onRead = { armed: false, taken: null, fire() { if (this.armed) { this.armed = false; this.taken = this.take(); } } };
    const storage = shared(onRead);
    const lock = mutex();
    const mine = createWithdrawalTokens({ storage });
    const theirs = createWithdrawalTokens({ storage });
    mine.save("me", gate, POST, ["t0", "t1"]);
    onRead.take = () => lock(() => theirs.take("me", gate, { reserve: true, now: 5 }));
    await settle({ mine, lock, arm: () => { onRead.armed = true; } });
    assert.equal(await onRead.taken, "t1", "the other tab is given the next token");
    assert.deepEqual(mine.reserved("me", gate).map(({ token, at }) => ({ token, at })), [{ token: "t1", at: 5 }], "and keeps its reservation");
    assert.equal(mine.left("me", gate), 0);
    assert.equal(await lock(() => mine.take("me", gate)), null, "which is not handed out again");
  };
  const waiting = { id: 1, bridge: "https://bridge.test", state: "unclaimed", needs_token: true, token_tried: false };
  // A recovery claim the wallet gave the token to.
  await scenario(({ mine, lock, arm }) => claimWithdrawals({
    list: async (token) => {
      if (!token) return [waiting];
      arm();
      return [{ ...waiting, state: "acknowledged", needs_token: false, token_tried: true }];
    },
    gate: async () => ({ gate, owner: "me" }),
    tokens: mine,
    lock,
  }));
  // A withdrawal made with the token.
  await scenario(({ mine, lock, arm }) => withdrawWithTokens({
    withdraw: async () => (arm(), { id: 9 }),
    used: async () => true,
    tokens: mine,
    owner: "me",
    gate,
    lock,
  }));
  // The wallet's record settling a token it used.
  await scenario(async ({ mine, lock, arm }) => {
    assert.equal(await lock(() => mine.take("me", gate)), "t0");
    await settleTokens({ tokens: mine, owner: "me", gate, used: async (token) => token === "t0" && (arm(), true), lock, held: async () => true });
  });
});

// Another tab gives its reserved token to a withdrawal and closes before
// saying so, after this tab's first look at the wallet's record. The
// reservation is then idle, but the wallet is asked again before anything
// is given back, and the token it has recorded stays used.
test("a reservation is settled by what the wallet says after it is seen idle", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  assert.equal(store.take("me", gate, { reserve: true, now: 5 }), "t0");
  // The other tab: holding the token while the wallet is first asked, then
  // the wallet records it and the page is gone.
  let recorded = false;
  let asked = 0;
  const used = async (token) => {
    const answer = token === "t0" && recorded;
    if (token === "t1" && ++asked === 1) recorded = true;
    return answer;
  };
  await settleTokens({ tokens: store, owner: "me", gate, used, held: async () => !recorded });
  assert.deepEqual(store.reserved("me", gate), []);
  assert.equal(store.left("me", gate), 1, "the recorded token is not given back");
  assert.equal(store.take("me", gate), "t1");

  // A reservation made afresh while the wallet was being asked is another
  // reservation: an answer about the old one does not give it back.
  const again = createWithdrawalTokens({ storage: memory() });
  again.save("me", gate, POST, ["t0"]);
  assert.equal(again.take("me", gate, { reserve: true, now: 5 }), "t0");
  let calls = 0;
  let recordedAgain = false;
  await settleTokens({
    tokens: again, owner: "me", gate,
    used: async () => {
      const answer = recordedAgain;
      if (++calls === 2) {
        // The old read finishes after another tab reserves the token in
        // the same clock tick, persists its claim and closes.
        again.release("me", gate, "t0");
        again.take("me", gate, { reserve: true, now: 5 });
        recordedAgain = true;
      }
      return answer;
    },
    held: async () => false,
  });
  assert.equal(again.reserved("me", gate).length, 1);
  assert.equal(again.left("me", gate), 0);
});

// Two withdrawals wait at different bridges, each with tokens kept for its
// own gate: each is offered its own gate's token, not the other's.
test("recovery gives each waiting withdrawal a token of its own gate", async () => {
  const atA = { ...gate, issuer: "https://a.example", key: "aa" };
  const atB = { ...gate, issuer: "https://b.example", key: "bb" };
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", atA, POST, ["a0", "a1"]);
  store.save("me", atB, "https://x.com/b/status/2", ["b0", "b1"]);
  const bridges = { 4: "https://a.example", 5: "https://b.example" };
  const state = { 4: "unclaimed", 5: "unclaimed" };
  const offered = [];
  const list = await claimWithdrawals({
    list: async (token, id) => {
      if (token) {
        offered.push([token, id]);
        state[id] = "acknowledged";
      }
      return [4, 5].map((n) => ({ id: n, bridge: bridges[n], state: state[n], needs_token: state[n] === "unclaimed", token_tried: token != null && n === id }));
    },
    gate: async (withdrawal) => ({ gate: withdrawal.bridge === "https://a.example" ? atA : atB, owner: "me" }),
    tokens: store,
  });
  assert.deepEqual(offered, [["a0", 4], ["b0", 5]]);
  assert.ok(list.every((w) => w.state === "acknowledged"));
  assert.equal(store.left("me", atA), 1);
  assert.equal(store.left("me", atB), 1);
});

// Two withdrawals wait at different bridges: each is given tokens of its
// own bridge's gate, named, and the one whose bridge has none kept here
// costs nothing.
test("a kept token is offered to one named withdrawal, of its own bridge's gate", async () => {
  const atA = { ...gate, issuer: "https://a.example", key: "aa" };
  const atB = { ...gate, issuer: "https://b.example", key: "bb" };
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", atB, POST, ["b0", "b1"]);
  const offered = [];
  const state = { 4: "unclaimed", 5: "unclaimed" };
  const bridges = { 4: "https://a.example", 5: "https://b.example" };
  const list = await claimWithdrawals({
    list: async (token, id) => {
      offered.push([token ?? null, id ?? null]);
      // The wallet gives the token to the named withdrawal alone; B takes it.
      if (token) {
        assert.equal(bridges[id], "https://b.example", "only a withdrawal at B is offered B's token");
        state[id] = "acknowledged";
      }
      return [4, 5].map((id2) => ({ id: id2, bridge: bridges[id2], state: state[id2], needs_token: state[id2] === "unclaimed", token_tried: token != null && id2 === id }));
    },
    gate: async (withdrawal) => ({ gate: withdrawal.bridge === "https://a.example" ? atA : atB, owner: "me" }),
    tokens: store,
  });
  assert.deepEqual(offered, [[null, null], ["b0", 5]]);
  assert.equal(list.find((w) => w.id === 5).state, "acknowledged");
  assert.equal(list.find((w) => w.id === 4).needs_token, true);
  assert.equal(store.left("me", atB), 1);
});

test("the wallet is asked with the withdrawal named, as the wasm takes it", async () => {
  const installed = { wallet: { ...sdkWallet("wallet-a"), bridge_status: async (...args) => (installed.wallet.calls.push(["status", ...args]), { gate: null }) } };
  const withdrawals = createWithdrawals({ ...turns(installed), rails: { available: true } });
  const view = viewAt("wallet-a");
  await withdrawals.list(view, "t0", "4");
  await withdrawals.list(view, undefined, "4");
  await withdrawals.list(view);
  assert.equal((await withdrawals.status(view, "4")).payment, "4");
  assert.equal((await withdrawals.status(view)).payment, undefined);
  await withdrawals.tokens(view, gate, POST, "4");
  await withdrawals.tokens(view, gate, POST);
  assert.deepEqual(installed.wallet.calls, [
    ["withdrawals", "t0", 4n],
    ["withdrawals", undefined, undefined],
    ["withdrawals", undefined, undefined],
    ["status", 4n],
    ["status", undefined],
    ["tokens", gate, POST, 4n],
    ["tokens", gate, POST, undefined],
  ]);
});

// The gate's answer is also the wallet's check of the key kept with a
// withdrawal, so one withdrawal refused at an address (made under a key the
// bridge no longer reports) does not stand for another made there since.
test("a withdrawal refused its gate leaves another at the same address its token", async () => {
  const gate = { issuer: "bridge.test", epoch: "1", key: "02aa", tokens: 2 };
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  const waiting = (id, more = {}) => ({ id, bridge: "https://bridge.test", state: "unclaimed", needs_token: true, token_tried: false, ...more });
  const offered = [];
  const asked = [];
  const list = await claimWithdrawals({
    list: async (token, id) => {
      if (token) offered.push([token, id]);
      return [waiting(1), token && id === 2 ? waiting(2, { state: "acknowledged", needs_token: false, token_tried: true }) : waiting(2)];
    },
    gate: async (withdrawal) => {
      asked.push(withdrawal.id);
      if (withdrawal.id === 1) throw new Error("the bridge no longer reports the key");
      return { gate, owner: "me" };
    },
    tokens: store,
  });
  assert.deepEqual(asked, [1, 2], "each waiting withdrawal is asked for");
  assert.deepEqual(offered, [["t0", 2]]);
  assert.equal(list.find((w) => w.id === 1).needs_token, true);
  assert.equal(list.find((w) => w.id === 2).state, "acknowledged");
  assert.equal(store.left("me", gate), 1);
});

test("nothing is asked of the gate when no claim needs a token", async () => {
  let gated = 0;
  const list = await claimWithdrawals({
    list: async () => [{ id: 1, state: "acknowledged", needs_token: false, token_tried: false }],
    gate: async () => (gated++, null),
    tokens: createWithdrawalTokens({ storage: memory() }),
  });
  assert.equal(gated, 0);
  assert.equal(list.length, 1);
  assert.equal(unsettledWithdrawal("unclaimed"), true);
  assert.equal(unsettledWithdrawal("acknowledged"), true);
  assert.equal(unsettledWithdrawal("paid"), false);
  assert.equal(unsettledWithdrawal("rejected"), false);
});

test("expired and rejected withdrawals are still claimed again, less often", () => {
  assert.equal(retryableWithdrawal("expired"), true);
  assert.equal(retryableWithdrawal("rejected"), true);
  assert.equal(retryableWithdrawal("paid"), false);
  const at = 10 * WITHDRAWAL_RETRY_MS;
  const expired = [{ id: 1, state: "payout_recorded" }, { id: 2, state: "expired" }];
  assert.equal(withdrawalCheckDue(expired, at, { checked: at - WITHDRAWAL_CHECK_MS, retried: at - WITHDRAWAL_CHECK_MS }), false);
  assert.equal(withdrawalCheckDue(expired, at, { checked: at - WITHDRAWAL_RETRY_MS, retried: at - WITHDRAWAL_RETRY_MS }), true);
  // After a reload nothing has been asked yet: it is tried at once.
  assert.equal(withdrawalCheckDue(expired, at), true);
  assert.equal(withdrawalCheckDue([{ id: 3, state: "rejected" }], at), true);
  // Unsettled ones are followed closely; settled ones not at all.
  const open = [{ id: 1, state: "acknowledged" }];
  assert.equal(withdrawalCheckDue(open, at, { checked: at - WITHDRAWAL_CHECK_MS + 1 }), false);
  assert.equal(withdrawalCheckDue(open, at, { checked: at - WITHDRAWAL_CHECK_MS }), true);
  assert.equal(withdrawalCheckDue([{ id: 1, state: "paid" }], at), false);
  assert.equal(withdrawalCheckDue([], at), false);
});

test("the default post says what is done and where to, the code, the required words, and no amount", () => {
  const text = postText(gate, "shielded-0123456789ab");
  assert.equal(text, `Unshielding to mainnet from shielded-0123456789ab ${gate.require[0]}`);
  assert.doesNotMatch(text, /₿/);
  assert.equal(postText({ ...gate, require: [] }, "shielded-0123456789ab"), "Unshielding to mainnet from shielded-0123456789ab");
  // Only Bitcoin's own chain is called mainnet in a public post.
  assert.equal(l1Name("main"), "mainnet");
  assert.equal(l1Name("test"), "testnet");
  assert.equal(l1Name("local"), "testnet");
  assert.equal(postText(gate, "shielded-0123456789ab", l1Name("test")), `Unshielding to testnet from shielded-0123456789ab ${gate.require[0]}`);
  const intent = new URL(postIntent(gate, "shielded-0123456789ab", "mainnet"));
  assert.equal(intent.origin + intent.pathname, "https://x.com/intent/post");
  assert.equal(intent.searchParams.get("text"), text);
  assert.equal(intent.searchParams.has("url"), false);
  assert.equal(createWithdrawals({ serialized: (fn) => fn(), requireWallet: () => null, rails: { available: true }, chain: "main" }).l1, "mainnet");
});

const draftKey = (owner) => `glass_withdrawal_draft:${JSON.stringify([owner])}`;

test("a withdrawal kept at the post step is its wallet's alone, the latest only, and expires", () => {
  const storage = memory();
  const drafts = createWithdrawalDrafts({ storage });
  const now = 1_000_000;
  drafts.save("wallet-a", { to: "bc1-target", amount: 7, reuse: true, gate: {} }, { now });
  assert.ok(storage.getItem(draftKey("wallet-a")), "kept at once, before the caller goes on");
  assert.deepEqual(drafts.read("wallet-a", { now }), { to: "bc1-target", amount: 7 }, "only the destination and amount: no approval");
  assert.equal(drafts.read("wallet-b", { now }), null, "another wallet's is never read");
  drafts.save("wallet-b", { unlock: 41 }, { now });
  assert.deepEqual(drafts.read("wallet-b", { now }), { unlock: 41 });
  // A record under one wallet's name that says it is another's is not read.
  storage.setItem(draftKey("wallet-c"), JSON.stringify({ to: "bc1", amount: 1, owner: "wallet-a", at: now }));
  assert.equal(drafts.read("wallet-c", { now }), null);
  // A later one writes over it.
  drafts.save("wallet-a", { to: "bc1-other", amount: 9 }, { now: now + 1 });
  assert.deepEqual(drafts.read("wallet-a", { now: now + 1 }), { to: "bc1-other", amount: 9 });
  // It expires from when it was written, and is left as it is, for the
  // next to write over: one read never removes what another tab just kept.
  assert.equal(drafts.read("wallet-a", { now: now + 1 + WITHDRAWAL_DRAFT_MS }), null, "expired");
  assert.ok(storage.getItem(draftKey("wallet-a")), "not removed when read");
  // Cleared, it is gone; another wallet's stays.
  drafts.clear("wallet-b");
  assert.equal(drafts.read("wallet-b", { now }), null);
  assert.ok(storage.getItem(draftKey("wallet-c")));
  // Nothing half-formed is offered.
  drafts.save("wallet-a", { to: "bc1-target", amount: 0 }, { now });
  assert.equal(drafts.read("wallet-a", { now }), null);
  // Storage that refuses is ignored.
  const refusing = createWithdrawalDrafts({ storage: { getItem: () => { throw new Error("blocked"); }, setItem: () => { throw new Error("full"); }, removeItem: () => { throw new Error("blocked"); } } });
  refusing.save("wallet-a", { to: "bc1-target", amount: 7 });
  assert.equal(refusing.read("wallet-a"), null);
  refusing.clear("wallet-a");
});

test("a post address is recognised as the bridge reads one", () => {
  for (const good of ["https://x.com/jack/status/20", " https://twitter.com/a_b/status/123?s=20 ", "https://mobile.twitter.com/a/status/1"]) {
    assert.equal(isPostAddress(good), true, good);
  }
  for (const bad of ["http://x.com/jack/status/20", "https://x.com.evil.example/jack/status/20", "https://x.com/jack/likes/20", "x.com/jack/status/20", "https://x.com/jack/status/2a"]) {
    assert.equal(isPostAddress(bad), false, bad);
  }
});

test("an amount outside the bridge's limits is refused in words", () => {
  const status = { min_value: 800, max_value: 20000 };
  assert.match(withdrawalRefusal(status, 799), /at least 800/);
  assert.equal(withdrawalRefusal(status, 800), "");
  assert.match(withdrawalRefusal(status, 20001), /at most 20000/);
  assert.equal(withdrawalRefusal({ min_value: 800 }, 10 ** 9), "");
  assert.equal(withdrawalRefusal(null, 1), "");
});

test("no withdrawal starts outside the window the status names, its first and last days whole", () => {
  const at = (iso) => Date.parse(iso);
  const status = { opens: "2026-12-25", closes: "2026-12-31" };
  assert.equal(withdrawalWindowNotice(status, at("2026-12-24T23:59:59.999Z")), "Withdrawals open 25 December 2026");
  assert.equal(withdrawalWindowNotice(status, at("2026-12-25T00:00:00Z")), "");
  assert.equal(withdrawalWindowNotice(status, at("2026-12-31T23:59:59.999Z")), "");
  assert.equal(withdrawalWindowNotice(status, at("2027-01-01T00:00:00Z")), "Withdrawals closed on 31 December 2026");
  // Either bound alone, or none: open on its side.
  assert.equal(withdrawalWindowNotice({ opens: "2026-12-09" }, at("2030-01-01T00:00:00Z")), "");
  assert.equal(withdrawalWindowNotice({ opens: "2026-12-09", closes: null }, at("2026-12-08T12:00:00Z")), "Withdrawals open 9 December 2026");
  assert.equal(withdrawalWindowNotice({ min_value: 800 }, at("2026-12-08T12:00:00Z")), "");
  assert.equal(withdrawalWindowNotice(null), "");
});

test("a withdrawal's network fee is shown where the bridge names one for the address's type", () => {
  const status = { min_value: 800, fees: { p2tr: 154, p2wpkh: 142 } };
  const btc = (sats) => `${sats} sats`;
  // Nothing known: no line.
  assert.equal(withdrawalFee(null, "p2tr", 1000), "");
  assert.equal(withdrawalFee(status, undefined, 1000), "");
  assert.equal(withdrawalFee(status, null, 1000), "");
  assert.equal(withdrawalFee(status, "p2pkh", 1000), "", "a type the bridge names no fee for");
  assert.equal(withdrawalFee({ min_value: 800, fees: {} }, "p2tr", 1000), "");
  assert.equal(withdrawalFee({ min_value: 800 }, "p2tr", 1000), "");
  assert.equal(withdrawalFee({ fees: { p2tr: "154" } }, "p2tr", 1000), "", "only a number is a fee");
  // The fee alone while the amount does not exceed it.
  assert.equal(withdrawalFee(status, "p2tr", 0), "Network fee about 154");
  assert.equal(withdrawalFee(status, "p2tr", 100, btc), "Network fee about 154 sats");
  assert.equal(withdrawalFee(status, "p2tr", 154, btc), "Network fee about 154 sats");
  // Above it, what the address receives too.
  assert.equal(withdrawalFee(status, "p2tr", 155, btc), "Network fee about 154 sats · the address receives about 1 sats");
  assert.equal(withdrawalFee(status, "p2wpkh", 1000), "Network fee about 142 · the address receives about 858");
  // A free payout is still a known fee.
  assert.equal(withdrawalFee({ fees: { p2tr: 0 } }, "p2tr", 5), "Network fee about 0 · the address receives about 5");
});

// The wallet's turn as the app runs it: one at a time, first come first
// served, each taking whichever wallet is installed when its turn comes.
// `bound` is the driver's: a turn that runs only while the wallet
// installed is the one the view names.
const viewOf = (w) => makeView(w.identity(), w.instance(), 1);
const viewAt = (identity, instance = "copy-1") => makeView(identity, instance, 1);
function turns(installed) {
  let queue = Promise.resolve();
  const serialized = (fn) => {
    const run = queue.then(fn, fn);
    queue = run.catch(() => {});
    return run;
  };
  const bound = (view, fn) => {
    let expected;
    try { expected = requireView(view); } catch (e) { return Promise.reject(e); }
    return serialized(() => {
      if (!sameView(viewOf(installed.wallet), expected)) throw walletChanged();
      return fn(installed.wallet);
    });
  };
  // The driver's `attempt`, as `bound`, its failure carrying what it made.
  const attempt = async (view, call) => {
    let outcome = "not-made";
    try {
      return await bound(view, async (wallet) => {
        outcome = "unknown";
        try { const made = await call(wallet); outcome = "made"; return made; }
        catch (e) { outcome = e?.paymentOutcome ?? "unknown"; throw e; }
      });
    } catch (e) {
      throw Object.assign(new (e?.constructor ?? Error)(e?.message), { ...e, paymentOutcome: outcome });
    }
  };
  return { serialized, bound, attempt, viewOf, requireWallet: () => installed.wallet };
}

function sdkWallet(identity, instance = "copy-1") {
  const calls = [];
  return {
    calls,
    identity: () => identity,
    instance: () => instance,
    is_l1_address: () => true,
    l1_address_type: (to) => (to.startsWith("bc1p") ? "p2tr" : undefined),
    bridge_status: async () => ({ min_value: 800, fees: { p2tr: 154 }, gate: null }),
    withdraw: async (...args) => { calls.push(["withdraw", ...args]); return { id: 0 }; },
    withdrawals: async (...args) => { calls.push(["withdrawals", ...args]); return []; },
    withdrawal_states: () => { calls.push(["states"]); return []; },
    withdrawal_tokens: async (...args) => { calls.push(["tokens", ...args]); return ["t0"]; },
    withdrawal_token_used: async (token) => { calls.push(["used", token]); return false; },
    withdrawal_token_for_lightning: async () => false,
  };
}

test("a token is unused, used, or good for Lightning only, as the wallet says", async () => {
  const wallet = sdkWallet("wallet-a");
  const withdrawals = createWithdrawals({ ...turns({ wallet }), rails: { available: true } });
  const used = () => withdrawals.used(viewAt("wallet-a"), "t0");
  assert.equal(await used(), false);
  wallet.withdrawal_token_used = async () => true;
  assert.equal(await used(), true);
  wallet.withdrawal_token_for_lightning = async (token) => token === "t0";
  assert.equal(await used(), LIGHTNING_ONLY);
});

test("a withdrawal passes its amount as a bigint, asking the ledger for no wait", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const withdrawals = createWithdrawals({ ...turns(installed), rails: { available: true } });
  await withdrawals.withdraw(viewAt("wallet-a"), "bc1qexample", 12345, null);
  assert.deepEqual(installed.wallet.calls, [["withdraw", "bc1qexample", 12345n, undefined, 0, false]]);
});

test("an address's script type is the wallet's, and the bridge's fees come with its status", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const withdrawals = createWithdrawals({ ...turns(installed), rails: { available: true } });
  assert.equal(await withdrawals.addressType("bc1pexample"), "p2tr");
  assert.equal(await withdrawals.addressType("not-an-address"), undefined);
  assert.deepEqual((await withdrawals.status(viewAt("wallet-a"))).fees, { p2tr: 154 });
});

// Withdraw is offered where the network names a bridge, and goes only when
// the bridge answers without one of the two ways to withdraw; a bridge that
// cannot be reached, or answers an error, hides nothing.
// A stand-in for the wallet's reading of a status (`usable_bridge_status`):
// both named, and nothing more.
const named = (value) => typeof value === "string" && value.length > 0;
const usable = (body) => {
  const status = JSON.parse(body);
  return named(status?.bridge) && named(status?.lightning);
};

test("Withdraw is offered unless the bridge's status lacks a way to withdraw", async () => {
  const full = { bridge: "ab".repeat(32), lightning: "https://pay.test/lightning", depth: 1 };
  const answering = (answer) => async (url, options) => {
    assert.equal(url, "https://bridge.test/status");
    assert.ok(options.signal instanceof AbortSignal);
    return answer();
  };
  const json = (body, status = 200) => () => new Response(JSON.stringify(body), { status });
  for (const [name, answer, available] of [
    ["both named", json(full), true],
    ["no Lightning payout service", json({ ...full, lightning: undefined }), false],
    ["an empty Lightning payout service", json({ ...full, lightning: "" }), false],
    ["no bridge key", json({ ...full, bridge: undefined }), false],
    ["an error", json({ depth: 1 }, 503), true],
    ["not JSON", () => new Response("down"), true],
    ["unreachable", () => { throw new TypeError("fetch failed"); }, true],
  ]) {
    const rails = createWithdrawRails({ url: "https://bridge.test/", fetch: answering(answer), usable });
    let heard = 0;
    rails.subscribe(() => heard++);
    assert.equal(rails.available, true, `${name}: offered before the bridge answers`);
    await rails.check();
    assert.equal(rails.available, available, name);
    assert.equal(heard, available ? 0 : 1, name);
    // Both rails follow it, together.
    const turn = { serialized: (fn) => fn(), requireWallet: () => null };
    assert.equal(createWithdrawals({ ...turn, rails, chain: "test" }).available, available, name);
  }
  // No bridge named: nothing is offered and nothing is asked.
  const none = createWithdrawRails({ url: undefined, fetch: () => assert.fail("nothing to ask") });
  await none.check();
  assert.equal(none.available, false);
  // A bridge that names both again is offered again.
  let answer = json({ ...full, lightning: undefined });
  const rails = createWithdrawRails({ url: "https://bridge.test", fetch: (url, options) => answering(answer)(url, options), usable });
  await rails.check();
  assert.equal(rails.available, false);
  answer = json(full);
  await rails.check();
  assert.equal(rails.available, true);
});

// The browser offers Withdraw by the wallet's own reading of the status
// (`usable`, the wasm's `usable_bridge_status`), not by whether the
// Lightning URL is a non-empty string: a URL the wallet refuses for both
// routes stops Withdraw, and withdrawals already made are still followed.
test("a status the wallet refuses stops Withdraw, while withdrawals made are still followed", async () => {
  const status = { bridge: "ab".repeat(32), lightning: "https://#payout", depth: 1 };
  const read = [];
  const rails = createWithdrawRails({
    url: "https://bridge.test",
    fetch: async () => new Response(JSON.stringify(status)),
    usable: async (body) => (read.push(JSON.parse(body)), JSON.parse(body).lightning !== "https://#payout"),
  });
  await rails.check();
  assert.deepEqual(read, [status], "the wallet is given the status as the bridge sent it");
  assert.equal(rails.available, false);
  assert.equal(rails.configured, true);
  // The wallet's reader not to be had (its wasm did not load): as a bridge
  // not reached, nothing is hidden, and each way says so when used.
  const unloaded = createWithdrawRails({ url: "https://bridge.test", fetch: async () => new Response(JSON.stringify(status)), usable: async () => { throw new Error("no wasm"); } });
  await unloaded.check();
  assert.equal(unloaded.available, true);
  // With no reader given, no status counts as usable.
  const unread = createWithdrawRails({ url: "https://bridge.test", fetch: async () => new Response(JSON.stringify({ ...status, lightning: "https://pay.test" })) });
  await unread.check();
  assert.equal(unread.available, false);
});

// A bridge that answered with a status the wallet refuses is asked again
// while Withdraw is hidden, not more often than the recheck interval, and
// Withdraw comes back once its answer is usable; a bridge whose answer was
// usable is not asked again.
test("a bridge put right after a refused status brings Withdraw back without a reload", async () => {
  const good = { bridge: "ab".repeat(32), lightning: "https://pay.test/lightning", depth: 1 };
  let status = { bridge: "ab".repeat(32), depth: 1 };
  let asked = 0;
  let at = 1_000_000;
  const rails = createWithdrawRails({
    url: "https://bridge.test",
    fetch: async () => (asked++, new Response(JSON.stringify(status))),
    usable: async (body) => typeof JSON.parse(body).lightning === "string",
    clock: () => at,
  });
  let heard = 0;
  rails.subscribe(() => heard++);
  await rails.check();
  assert.equal(rails.available, false);
  assert.equal(heard, 1);
  // Still refused: asked once, then not again until the interval is over.
  await rails.recheck();
  await rails.recheck();
  assert.equal(asked, 2);
  assert.equal(rails.available, false);
  status = good;
  at += WITHDRAW_RECHECK_MS - 1;
  await rails.recheck();
  assert.equal(asked, 2, "not before the interval is over");
  at += 1;
  // Two at once ask once.
  await Promise.all([rails.recheck(), rails.recheck()]);
  assert.equal(asked, 3);
  assert.equal(rails.available, true);
  assert.equal(heard, 2, "the page is told Withdraw is back");
  // Offered again: nothing more is asked.
  at += 10 * WITHDRAW_RECHECK_MS;
  await rails.recheck();
  assert.equal(asked, 3);
  // A bridge that answered well from the start is never asked again, and
  // nor is anything asked where no bridge is named.
  const fine = createWithdrawRails({ url: "https://bridge.test", fetch: async () => (asked++, new Response(JSON.stringify(good))), usable: async () => true });
  await fine.check();
  await fine.recheck();
  assert.equal(asked, 4);
  await createWithdrawRails({ url: undefined, fetch: async () => assert.fail("nothing to ask") }).recheck();
});

test("a backwards wall-clock correction does not postpone bridge recovery", async (t) => {
  let wall = 100_000;
  let elapsed = 0;
  let usable = false;
  t.mock.method(Date, "now", () => wall);
  t.mock.method(performance, "now", () => elapsed);
  const rails = createWithdrawRails({
    url: "https://bridge.test",
    fetch: async () => new Response("{}"),
    usable: () => usable,
  });
  await rails.check();
  await rails.recheck();
  assert.equal(rails.available, false);
  wall -= 3_600_000;
  elapsed += WITHDRAW_RECHECK_MS;
  usable = true;
  await rails.recheck();
  assert.equal(rails.available, true);
});

// A status longer than the wallet reads is one every withdrawal refuses, so
// it stops Withdraw however well it parses, and it is read only as far as
// the limit; a status of exactly the limit is read and judged as any other.
test("a status longer than the wallet reads stops Withdraw without being read whole", async () => {
  const full = JSON.stringify({ bridge: "ab".repeat(32), lightning: "https://pay.test/lightning", depth: 1 });
  const encoder = new TextEncoder();
  // `full` with spaces before its closing brace, to `length` bytes, served
  // in 4 KiB chunks; `pulled` counts the bytes the reader asked for.
  const streamed = (length) => {
    const bytes = encoder.encode(`${full.slice(0, -1)}${" ".repeat(length - full.length)}}`);
    assert.equal(bytes.byteLength, length);
    const served = { pulled: 0, cancelled: false };
    let at = 0;
    const body = new ReadableStream({
      pull(controller) {
        if (at >= bytes.byteLength) return controller.close();
        const chunk = bytes.slice(at, at + 4096);
        at += chunk.byteLength;
        served.pulled += chunk.byteLength;
        controller.enqueue(chunk);
      },
      cancel() { served.cancelled = true; },
    }, { highWaterMark: 0 });
    return { response: new Response(body), served };
  };
  const judged = [];
  const railsFor = (response) => createWithdrawRails({
    url: "https://bridge.test",
    fetch: async () => response,
    usable: (body) => (judged.push(body.length), usable(body)),
  });
  const over = streamed(16 * MAX_BRIDGE_STATUS_BYTES);
  const refused = railsFor(over.response);
  await refused.check();
  assert.equal(refused.available, false);
  assert.equal(refused.configured, true);
  assert.deepEqual(judged, [], "the wallet is not asked about a status it would not read");
  assert.ok(over.served.pulled <= MAX_BRIDGE_STATUS_BYTES + 4096, `read ${over.served.pulled} bytes`);
  assert.ok(over.served.cancelled, "the rest of the body is let go");
  // One byte over the limit is over it.
  const just = railsFor(streamed(MAX_BRIDGE_STATUS_BYTES + 1).response);
  await just.check();
  assert.equal(just.available, false);
  // At the limit, the status is read and judged.
  const at = railsFor(streamed(MAX_BRIDGE_STATUS_BYTES).response);
  await at.check();
  assert.equal(at.available, true);
  assert.deepEqual(judged, [MAX_BRIDGE_STATUS_BYTES]);
  // A response without a body stream is not read at all, whatever length
  // it declares: nothing would bound the read. The bridge counts as not
  // having answered, so Withdraw stays and each way says so when used.
  for (const declared of [8, undefined]) {
    const rails = railsFor({
      ok: true,
      headers: new Headers(declared ? { "content-length": String(declared) } : {}),
      arrayBuffer: async () => assert.fail("a body with no stream is not read"),
      text: async () => assert.fail("a body with no stream is not read"),
      json: async () => assert.fail("a body with no stream is not read"),
    });
    await rails.check();
    assert.equal(rails.available, true, `declared: ${declared}`);
  }
  assert.deepEqual(judged, [MAX_BRIDGE_STATUS_BYTES], "the wallet is asked about none of them");
});

// Withdrawals already made are followed wherever the network names a
// bridge: a status without the Lightning payout service, or none at all,
// stops new withdrawals but not the claims of coins already spent.
test("withdrawals already made are followed while new ones are not offered", async () => {
  const lacking = async () => new Response(JSON.stringify({ bridge: "ab".repeat(32), depth: 1 }));
  const rails = createWithdrawRails({ url: "https://bridge.test", fetch: lacking, usable });
  assert.equal(rails.configured, true, "before the bridge answers");
  await rails.check();
  assert.equal(rails.available, false);
  assert.equal(rails.configured, true, "after an answer without Lightning");
  const turn = { serialized: (fn) => fn(), requireWallet: () => null };
  const withdrawals = createWithdrawals({ ...turn, rails, chain: "test" });
  assert.equal(withdrawals.available, false);
  assert.equal(withdrawals.configured, true);
  const silent = createWithdrawRails({ url: "https://bridge.test", fetch: () => { throw new TypeError("fetch failed"); } });
  await silent.check();
  assert.equal(silent.configured, true, "a bridge that cannot be reached");
  const none = createWithdrawRails({ url: undefined });
  assert.equal(none.configured, false, "no bridge named");
  assert.equal(createWithdrawals({ ...turn, rails: none, chain: "test" }).configured, false);
});

test("a withdrawal queued behind a restore does not spend from the replacement wallet", async () => {
  const a = sdkWallet("wallet-a");
  const b = sdkWallet("wallet-b");
  const installed = { wallet: a };
  const turn = turns(installed);
  const withdrawals = createWithdrawals({ ...turn, rails: { available: true } });
  const { serialized } = turn;

  // The user sees wallet A and slides. Another tab's restore is already
  // waiting for the wallet's turn, so it runs first and installs wallet B.
  const status = await withdrawals.status(viewAt("wallet-a"));
  assert.equal(status.owner, "wallet-a");
  assert.equal(status.view, viewAt("wallet-a"));
  const restore = serialized(async () => { installed.wallet = b; });
  const withdrawal = withdrawals.withdraw(status.view, "bc1qexample", 1000, "t0");
  await restore;
  await assert.rejects(withdrawal, (e) => e.walletChanged === true);
  assert.deepEqual(b.calls, [], "wallet B was not touched");
  assert.deepEqual(a.calls, [], "and wallet A was no longer there to spend");

  // Every other operation begun for A is refused the same way.
  const a1 = viewAt("wallet-a");
  await assert.rejects(withdrawals.tokens(a1, { issuer: "i" }, "https://x.com/a/status/1"), (e) => e.walletChanged === true);
  await assert.rejects(withdrawals.list(a1), (e) => e.walletChanged === true);
  await assert.rejects(withdrawals.states(a1), (e) => e.walletChanged === true);
  await assert.rejects(withdrawals.used(a1, "t0"), (e) => e.walletChanged === true);
  await assert.rejects(withdrawals.addressUsed(a1, "bc1qexample"), (e) => e.walletChanged === true);
  // An operation that names no wallet is a mistake, never run on whichever is there.
  await assert.rejects(withdrawals.withdraw(undefined, "bc1qexample", 1000, null), TypeError);
  assert.deepEqual(b.calls, []);

  // Begun for B, they run on B.
  await withdrawals.withdraw(viewAt("wallet-b"), "bc1qexample", 1000, null);
  assert.deepEqual(b.calls, [["withdraw", "bc1qexample", 1000n, undefined, 0, false]]);
  // Reuse of an address withdrawn to before is asked for only by `true`.
  await withdrawals.withdraw(viewAt("wallet-b"), "bc1qexample", 1000, null, "yes");
  await withdrawals.withdraw(viewAt("wallet-b"), "bc1qexample", 1000, null, true);
  assert.deepEqual(b.calls.slice(1), [["withdraw", "bc1qexample", 1000n, undefined, 0, false], ["withdraw", "bc1qexample", 1000n, undefined, 0, true]]);
  b.calls.length = 1;
  // Another copy of A's seed, restored from an older backup, is not A.
  const older = sdkWallet("wallet-a", "copy-2");
  installed.wallet = older;
  await assert.rejects(withdrawals.withdraw(a1, "bc1qexample", 1000, null), (e) => e.walletChanged === true);
  assert.deepEqual(older.calls, []);
  // A itself installed again is A.
  installed.wallet = sdkWallet("wallet-a");
  assert.deepEqual(await withdrawals.states(a1), []);
});

test("a withdrawal refused for a replaced wallet makes nothing and keeps its token reserved", async () => {
  const a = sdkWallet("wallet-a");
  const b = sdkWallet("wallet-b");
  const installed = { wallet: a };
  const turn = turns(installed);
  const withdrawals = createWithdrawals({ ...turn, rails: { available: true } });
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("wallet-a", gate, POST, ["t0"]);
  const restore = turn.serialized(async () => { installed.wallet = b; });
  const attempt = withdrawWithTokens({
    withdraw: (token) => withdrawals.withdraw(viewAt("wallet-a"), "bc1qexample", 1000, token),
    used: (token) => withdrawals.used(viewAt("wallet-a"), token),
    tokens: store, owner: "wallet-a", gate,
  });
  await restore;
  await assert.rejects(attempt, (e) => e.walletChanged === true && e.withdrawalMade === false);
  assert.deepEqual(b.calls, []);
  // Wallet A cannot be asked about its token now, so it stays taken for A,
  // to be settled when A is back; wallet B's tokens are another store entry.
  assert.deepEqual(store.reserved("wallet-a", gate).map((r) => r.token), ["t0"]);
  assert.equal(store.left("wallet-b", gate), 0);
});

// The browser's lock manager, as far as the tokens use it: named locks,
// first come first served, shared by every "tab" given the same manager.
// `ifAvailable` hands the callback null when the lock is taken.
function lockManager() {
  const tails = new Map();
  const taken = new Set();
  return {
    request(name, options, callback) {
      if (typeof options === "function") [options, callback] = [{}, options];
      if (options.ifAvailable && taken.has(name)) return Promise.resolve(callback(null));
      const before = tails.get(name) ?? Promise.resolve();
      const run = before.then(async () => {
        taken.add(name);
        try {
          return await callback({ name });
        } finally {
          taken.delete(name);
        }
      });
      tails.set(name, run.catch(() => {}));
      return run;
    },
  };
}

test("a slow withdrawal keeps its token however long it takes, and a finished one frees it at once", async () => {
  const locks = lockManager();
  const one = tokenLocks(locks);
  const two = tokenLocks(locks);
  const storage = memory();
  const store = createWithdrawalTokens({ storage });
  const other = createWithdrawalTokens({ storage });
  store.save("me", gate, POST, ["t0"]);
  const went = new Set();
  // The withdrawal is still at its early checks: no coin yet, and it stays
  // there until it is let go.
  let fail;
  const attempt = withdrawWithTokens({
    withdraw: () => new Promise((_, reject) => { fail = reject; }),
    used: async (token) => went.has(token),
    tokens: store, owner: "me", gate, lock: one.lock, hold: one.hold,
  });
  const failed = assert.rejects(attempt, (e) => e.withdrawalMade === false);
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(await two.held("t0"), true);
  // Another tab settles long after the old two-minute allowance: the token
  // is in hand, and is not given back or handed out again.
  await settleTokens({ tokens: other, owner: "me", gate, used: async () => false, lock: two.lock, held: two.held, now: Date.now() + 100 * RESERVED_MS });
  assert.equal(other.left("me", gate), 0);
  assert.equal(other.take("me", gate), null);
  // It fails without a coin: its own token comes back, and its lock is let go.
  fail(Object.assign(new Error("the publisher is out of reach"), { paymentOutcome: "not-made" }));
  await failed;
  assert.equal(await two.held("t0"), false);
  assert.equal(other.left("me", gate), 1);
});

test("a page that closed mid-withdrawal gives its token back as soon as its lock is gone", async () => {
  const locks = lockManager();
  const tab = tokenLocks(locks);
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0"]);
  // The page reserved the token and closed before any coin: the reservation
  // is seconds old, and no page holds the token's lock.
  assert.equal(store.take("me", gate, { reserve: true }), "t0");
  assert.equal(await tab.held("t0"), false);
  await settleTokens({ tokens: store, owner: "me", gate, used: async () => false, lock: tab.lock, held: tab.held });
  assert.equal(store.left("me", gate), 1, "back at once, not after two minutes");
  // Had the wallet made the coin before the page closed, it stays used.
  assert.equal(store.take("me", gate, { reserve: true }), "t0");
  await settleTokens({ tokens: store, owner: "me", gate, used: async (token) => token === "t0", lock: tab.lock, held: tab.held });
  assert.equal(store.left("me", gate), 0);
});

test("a token is taken hold of before any other tab can settle its reservation", async () => {
  const locks = lockManager();
  const one = tokenLocks(locks);
  const two = tokenLocks(locks);
  const storage = memory();
  const store = createWithdrawalTokens({ storage });
  const other = createWithdrawalTokens({ storage });
  store.save("me", gate, POST, ["t0"]);
  let finish;
  const attempt = withdrawWithTokens({
    withdraw: () => new Promise((resolve) => { finish = resolve; }),
    used: async () => false,
    tokens: store, owner: "me", gate, lock: one.lock, hold: one.hold,
  });
  // Settling from another tab is asked for in the same breath: it waits
  // its turn for the tabs' lock, by which time the token is held.
  const settling = settleTokens({ tokens: other, owner: "me", gate, used: async () => false, lock: two.lock, held: two.held });
  await settling;
  assert.equal(other.left("me", gate), 0);
  finish({ id: 1 });
  assert.deepEqual(await attempt, { id: 1 });
  assert.equal(other.left("me", gate), 0);
  assert.deepEqual(other.reserved("me", gate), []);
});

test("without a lock manager reservations are judged by their age", async () => {
  const none = tokenLocks(undefined);
  assert.equal(none.held, undefined);
  assert.equal(await none.lock(() => 5), 5);
  assert.equal(await none.hold("t0", () => 6), 6);
});

test("a withdrawal whose outcome the wallet could not read keeps its token reserved", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0"]);
  let asked = 0;
  await assert.rejects(withdrawWithTokens({
    withdraw: async () => { throw Object.assign(new Error("storage could not be confirmed"), { reviewPayment: true }); },
    // The live wallet is not asked: it may not be what storage holds.
    used: async () => { asked += 1; return false; },
    tokens: store, owner: "me", gate,
  }), (e) => e.reviewPayment === true && e.withdrawalMade === false);
  assert.equal(asked, 0);
  assert.deepEqual(store.reserved("me", gate).map((r) => r.token), ["t0"]);
  assert.equal(store.left("me", gate), 0);
});

test("a bridge status is asked only of the wallet a screen is pinned to", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const withdrawals = createWithdrawals({ ...turns(installed), rails: { available: true } });
  const pinned = viewAt("wallet-a");
  assert.equal((await withdrawals.status(pinned)).view, pinned);
  // Another copy of the seed is open now: its view is not taken up.
  installed.wallet = sdkWallet("wallet-a", "copy-2");
  await assert.rejects(withdrawals.status(pinned), (e) => e.walletChanged === true);
  await assert.rejects(withdrawals.status(), TypeError);
});

test("a withdrawal the wallet says it made spends its token and is not retried, whatever names it", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  // Its result could not be read back (no `withdrawalId`): made all the same.
  await assert.rejects(withdrawWithTokens({
    withdraw: async () => { throw Object.assign(new Error("serialize"), { paymentOutcome: "made" }); },
    used: async () => assert.fail("not asked: the wallet said"),
    tokens: store, owner: "me", gate,
  }), (e) => e.withdrawalMade === true && e.withdrawalOutcome === "made");
  assert.deepEqual(store.reserved("me", gate), []);
  assert.equal(store.left("me", gate), 1, "t0 went with the coin");
  // Unknown (this tab's turn failed after the wallet was asked): the token
  // stays reserved for settling, and nothing says it can be tried again.
  await assert.rejects(withdrawWithTokens({
    withdraw: async () => { throw Object.assign(new Error("turn failed"), { paymentOutcome: "unknown" }); },
    used: async () => assert.fail("not asked"),
    tokens: store, owner: "me", gate,
  }), (e) => e.withdrawalOutcome === "unknown" && e.withdrawalMade === false);
  assert.deepEqual(store.reserved("me", gate).map((r) => r.token), ["t1"]);
});

test("a withdrawal the wallet made stays made when the token store cannot be written", async () => {
  const store = createWithdrawalTokens({ storage: memory() });
  store.save("me", gate, POST, ["t0", "t1"]);
  // The browser's bookkeeping fails as the token would be spent.
  const broken = { ...store, spend: () => { throw new DOMException("Storage full", "QuotaExceededError"); } };
  await assert.rejects(withdrawWithTokens({
    withdraw: async () => { throw Object.assign(new Error("publishing failed"), { paymentOutcome: "made" }); },
    used: async () => assert.fail("not asked: the wallet said"),
    tokens: broken, owner: "me", gate,
  }), (e) => e.withdrawalMade === true && e.withdrawalOutcome === "made" && e.message === "publishing failed");
  // A withdrawal that succeeded returns, its token left reserved for
  // settling from the wallet's record.
  const made = await withdrawWithTokens({ withdraw: async (token) => ({ token }), used: async () => true, tokens: broken, owner: "me", gate });
  assert.equal(made.token, "t1");
  assert.deepEqual(store.reserved("me", gate).map((r) => r.token), ["t0", "t1"]);
});

// A routing fee quote asks the bridge afresh for the Lightning payout
// service it names, and takes it only from a status the wallet accepts.
test("the rails give the Lightning payout service the bridge's status names now", async () => {
  const full = { bridge: "ab".repeat(32), lightning: "https://pay.test/lightning", depth: 1 };
  let answer = () => new Response(JSON.stringify(full));
  const asked = [];
  const rails = createWithdrawRails({
    url: "https://bridge.test/",
    fetch: async (url, options) => { asked.push(url); assert.ok(options.signal instanceof AbortSignal); return answer(); },
    usable,
  });
  assert.equal(await rails.lightning(new AbortController().signal), "https://pay.test/lightning");
  assert.equal(await rails.lightning(), "https://pay.test/lightning");
  assert.deepEqual(asked, ["https://bridge.test/status", "https://bridge.test/status"], "asked each time");
  answer = () => new Response(JSON.stringify({ ...full, lightning: "" }));
  await assert.rejects(rails.lightning(), /names no usable Lightning payout service/);
  answer = () => new Response("down", { status: 503 });
  await assert.rejects(rails.lightning(), /did not answer/);
  await assert.rejects(createWithdrawRails({ url: undefined }).lightning(), /names no bridge/);
});
