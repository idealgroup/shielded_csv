import assert from "node:assert/strict";
import { makeView, requireView, sameView, walletChanged } from "./wallet-view.js";
import test from "node:test";

import {
  RESERVED_MS, WITHDRAWAL_CHECK_MS, WITHDRAWAL_RETRY_MS, claimWithdrawals, createWithdrawalTokens, createWithdrawals, isPostAddress, l1Name, postIntent, postText,
  retryableWithdrawal, settleTokens, tokenLocks, unsettledWithdrawal, withdrawWithTokens, withdrawPrompt, withdrawalCheckDue, withdrawalFee, withdrawalLabel, withdrawalMemo, withdrawalRefusal,
} from "./withdraw.js";

function memory() {
  const map = new Map();
  return { getItem: (k) => map.get(k) ?? null, setItem: (k, v) => map.set(k, v) };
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
  const intent = new URL(postIntent(gate, "shielded-0123456789ab", "https://wallet.example/", "mainnet"));
  assert.equal(intent.origin + intent.pathname, "https://x.com/intent/post");
  assert.equal(intent.searchParams.get("text"), text);
  assert.equal(intent.searchParams.get("url"), "https://wallet.example/");
  assert.equal(createWithdrawals({ serialized: (fn) => fn(), requireWallet: () => null, available: true, chain: "main" }).l1, "mainnet");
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
    withdrawal_token_used: (token) => { calls.push(["used", token]); return false; },
  };
}

test("a withdrawal passes its amount as a bigint, asking the ledger for no wait", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const withdrawals = createWithdrawals({ ...turns(installed), available: true });
  await withdrawals.withdraw(viewAt("wallet-a"), "bc1qexample", 12345, null);
  assert.deepEqual(installed.wallet.calls, [["withdraw", "bc1qexample", 12345n, undefined, 0, false]]);
});

test("an address's script type is the wallet's, and the bridge's fees come with its status", async () => {
  const installed = { wallet: sdkWallet("wallet-a") };
  const withdrawals = createWithdrawals({ ...turns(installed), available: true });
  assert.equal(await withdrawals.addressType("bc1pexample"), "p2tr");
  assert.equal(await withdrawals.addressType("not-an-address"), undefined);
  assert.deepEqual((await withdrawals.status(viewAt("wallet-a"))).fees, { p2tr: 154 });
});

test("Withdraw asks for the destinations the network pays out to", () => {
  assert.equal(withdrawPrompt({ onchain: true, lightning: true }), "Enter a Bitcoin address, Lightning invoice or Lightning address");
  assert.equal(withdrawPrompt({ onchain: true, lightning: false }), "Enter a Bitcoin address");
  assert.equal(withdrawPrompt({ onchain: false, lightning: true }), "Enter a Lightning invoice or Lightning address");
});

test("a withdrawal queued behind a restore does not spend from the replacement wallet", async () => {
  const a = sdkWallet("wallet-a");
  const b = sdkWallet("wallet-b");
  const installed = { wallet: a };
  const turn = turns(installed);
  const withdrawals = createWithdrawals({ ...turn, available: true });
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
  const withdrawals = createWithdrawals({ ...turn, available: true });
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
  const withdrawals = createWithdrawals({ ...turns(installed), available: true });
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
