import assert from "node:assert/strict";
import test from "node:test";

import {
  claim, claimLanded, claimRows, claimSummary, closedClaimRow, collecting, escrowNotice, handleFromInput, normaliseHandle, isClaimLink, linkAndClaim, linkedTo, markTips, namesErrorMessage, payoutHandles, payoutSettled,
  notLinkedMessage, releases, RESTORE_ASKED, RESTORE_NONE, restoreAnswered, restoreAsked, restoreDone, restoredHandles, restoreOpen, restoreOwed, restoreQuestion, restoreSaved, restoreShown, settled, signInMessage, signInReturn, tipExpiry, tipFromLink, tipHandles, tipLabel, tipRevocable, tipState, tipUrl, topUpLow, typedHandle, unlinked, WALLET_CHANGED, claimRowAfter, coinsToCheck, withPayouts, withReceived,
} from "./tips.js";

const base = "https://wallet.test/";

test("a handle is taken only written @handle, as X spells one, lowercased", () => {
  assert.equal(handleFromInput("@Alice_1"), "alice_1");
  assert.equal(handleFromInput("  @bob  "), "bob");
  assert.equal(handleFromInput("@abcdefghijklmno"), "abcdefghijklmno");
  for (const value of ["alice", "@", "@abcdefghijklmnop", "@a b", "@ünï", "@al-ice", "", null, "tscsv1qq…"]) {
    assert.equal(handleFromInput(value), null, String(value));
  }
});

// Every way a handle comes in is read by one function: the `@` taken off
// first, then the rest checked whole. Too long, or anything else in it, is
// refused, never cut down to a handle someone else may hold.
test("every handle is read once, its @ taken off before its length is checked, and never shortened", () => {
  const longest = "abcdefghijklmno";
  for (const value of [longest, `@${longest}`, `  @${longest} `, "ABCDEFGHIJKLMNO"]) assert.equal(normaliseHandle(value), longest, value);
  for (const value of [`${longest}p`, `@${longest}p`, "@@max", "ma x", "max!", "", "@", null]) assert.equal(normaliseHandle(value), null, String(value));
  for (const read of [handleFromInput, typedHandle]) {
    assert.equal(read(`@${longest}`), longest);
    assert.equal(read(`@${longest}p`), null);
  }
  assert.equal(typedHandle(`${longest}p`), null);
  assert.equal(tipFromLink(`https://wallet.test/#tip=@${longest}p`, base), null);
  assert.equal(tipFromLink(`https://wallet.test/#tip=${longest}`, base), longest);
  assert.equal(signInReturn(`#names=signed_in&code=AbC-d_e012345678901&handle=${longest}p`).handle, null);
  // One `@` and the space around the whole come off, once: a second `@`,
  // or a space inside, is no handle, however it comes in.
  for (const value of ["@@max", "@ max", " @ max", "max ax", "@max@", "@@"]) {
    assert.equal(normaliseHandle(value), null, value);
    assert.equal(handleFromInput(value.trim().startsWith("@") ? value : `@${value}`), null, value);
    assert.equal(typedHandle(value), null, value);
    assert.equal(tipFromLink(`https://wallet.test/#tip=${encodeURIComponent(value)}`, base), null, value);
  }
  assert.equal(normaliseHandle(" @Max "), "max");
});

test("a tip link names its handle in the fragment, with or without @", () => {
  assert.equal(tipFromLink("https://wallet.test/#tip=@Carol", base), "carol");
  assert.equal(tipFromLink("https://other.example/app#tip=carol", base), "carol");
  assert.equal(tipFromLink("#tip=%40dave", base), "dave");
  assert.equal(tipFromLink("https://wallet.test/#tip=@not a handle", base), null);
  assert.equal(tipFromLink("https://wallet.test/#pay=tscsv1x", base), null);
  assert.equal(tipFromLink("https://wallet.test/?tip=@carol", base), null, "only the fragment, which reaches no server");
  assert.equal(tipUrl("https://wallet.test/", "carol"), "https://wallet.test/#tip=@carol");
});

test("the claim link and the sign-in's return are read from the fragment", () => {
  assert.equal(isClaimLink("#claim"), true);
  assert.equal(isClaimLink(""), false);
  assert.equal(isClaimLink("#pay=x"), false);
  assert.deepEqual(signInReturn("#names=signed_in&code=AbC-d_e012345678901&handle=Carol"), { outcome: "signed_in", code: "AbC-d_e012345678901", handle: "carol" });
  for (const outcome of ["denied", "expired", "failed"]) {
    assert.deepEqual(signInReturn(`#names=${outcome}`), { outcome, code: null, handle: null });
  }
  assert.equal(signInReturn("#claim"), null);
  assert.equal(signInReturn(""), null);
  // A return that does not read is a failed sign-in, never a code.
  assert.equal(signInReturn("#names=signed_in&handle=carol").outcome, "failed");
  assert.equal(signInReturn("#names=signed_in&code=AbCdEfGhIj&handle=no%20handle").outcome, "failed");
  assert.equal(signInReturn("#names=signed_in&code=%3Cscript%3E123&handle=carol").outcome, "failed");
  assert.equal(signInReturn("#names=whatever").outcome, "failed");
  for (const outcome of ["denied", "expired", "failed", "other"]) assert.ok(signInMessage(outcome).length > 10);
});

test("names-service failures read as the app's words, by their code alone", () => {
  assert.match(namesErrorMessage({ namesCode: "unreachable", message: "fetch failed: 10.0.0.1" }, "carol"), /cannot be reached/);
  assert.match(namesErrorMessage({ namesCode: "exhausted" }, "carol"), /^@carol has no unique address .* Nothing was sent\. Try again later\.$/);
  assert.match(namesErrorMessage({ namesCode: "key_changed" }, "carol"), /^@carol's wallet changed/);
  assert.match(namesErrorMessage({ namesCode: "handle" }), /Not an X handle/);
  assert.match(namesErrorMessage({ namesCode: "landing" }, "carol"), /^Your tip to @carol has not landed yet/);
  assert.match(namesErrorMessage({ namesCode: "claimed" }), /claimed already/);
  assert.match(namesErrorMessage({ namesCode: "refused", message: "service words" }), /refused/);
  assert.equal(namesErrorMessage(new Error("plain")), "plain");
  assert.equal(escrowNotice("carol"), "@carol has no wallet yet. They can claim this by signing in with X. Until they do, you can take it back, and this network's tip service holds it.");
});

test("a sent tip's label and state, as Activity shows them", () => {
  const expires = Date.UTC(2026, 11, 2) / 1000;
  assert.equal(tipLabel({ handle: "carol" }), "Tip to @carol");
  // Paid, not yet held by the tip service: not "waiting" for a claim.
  assert.equal(tipState({ handle: "carol", status: "landing" }), "On its way to the tip service");
  assert.equal(tipState({ handle: "carol", status: "waiting" }), "Waiting for @carol to claim");
  assert.equal(tipState({ handle: "carol", status: "spent" }), "Claimed or taken back");
  assert.equal(tipState({ handle: "carol", status: "taken_back" }), "Taken back");
  assert.equal(tipState({ handle: "carol", status: "refunded" }), "Refunded (expired)");
  assert.equal(tipState({ handle: "carol" }), "", "a direct tip is an ordinary payment");
  assert.equal(tipExpiry({ handle: "carol", status: "waiting", expires_at: expires }), "Back to you on 2 Dec unless claimed");
  assert.equal(tipExpiry({ handle: "carol", status: "landing", expires_at: expires }), "Back to you on 2 Dec unless claimed");
  assert.equal(tipExpiry({ handle: "carol", status: "spent", expires_at: expires }), "");
  assert.deepEqual(["landing", "waiting", "spent", "taken_back", "refunded", undefined].map((status) => tipRevocable({ status })), [true, true, false, false, false, false]);
});

test("Activity's sent payments are marked as tips by escrow and by the handle each payment recorded", () => {
  const transfers = [
    { id: "1", direction: "OUTGOING", counterparty: "e1", tipHandle: "dave" },
    { id: "2", direction: "OUTGOING", counterparty: "b1", tipHandle: "carol" },
    { id: "3", direction: "INCOMING", counterparty: "b1", tipHandle: null },
    { id: "4", direction: "OUTGOING", counterparty: "x", tipHandle: null },
  ];
  const marked = markTips(transfers, [{ payment: 1, handle: "dave", status: "waiting", expires_at: 9, escrow: "e1" }]);
  assert.deepEqual(marked[0].tip, { handle: "dave", status: "waiting", expires_at: 9, escrow: "e1" });
  assert.deepEqual(marked[1].tip, { handle: "carol" });
  assert.equal(marked[2].tip, undefined, "only sent payments are tips");
  assert.equal(marked[3], transfers[3]);
  const plain = transfers.map(({ tipHandle, ...tx }) => tx);
  assert.equal(markTips(plain, []), plain, "nothing to mark keeps the array");
  assert.equal(topUpLow(50), 25);
  assert.equal(topUpLow(3), 2);
  assert.equal(topUpLow(2), 1);
  assert.equal(topUpLow(undefined), 1);
});

// A names service's wallet side, as client-wallet.js gives it, scripted.
// `kept` lists each `keep(handle, link)`; `keepFails` makes it fail.
function fakeNames({ bound = false, waiting = [], claims = {}, payouts = [], failWaiting = null, codeSpent = false, keepFails = false } = {}) {
  const calls = [];
  const kept = [];
  return {
    calls, kept,
    async keep(handle, link) {
      kept.push([handle, link]);
      if (keepFails) throw new DOMException("Storage write blocked", "QuotaExceededError");
    },
    async register(code, replace) {
      calls.push(["register", code, replace]);
      if (codeSpent) throw Object.assign(new Error("refused"), { namesCode: "code" });
      if (bound && !replace) throw Object.assign(new Error("refused"), { namesCode: "bound" });
      return { outcome: replace ? "rekeyed" : "registered", account: { handle: "carol", unused: 0 } };
    },
    async topUp(handle) { calls.push(["topUp", handle]); throw new Error("best effort"); },
    async waitingTips(handle) {
      calls.push(["waitingTips", handle]);
      if (failWaiting) throw failWaiting;
      return waiting;
    },
    async claimTips(handle) {
      calls.push(["claimTips", handle]);
      const attempts = waiting.filter((t) => t.state === "waiting").map((t) => claims[t.escrow] ?? { escrow: t.escrow, amount: t.amount, address: `addr-${t.escrow}`, claimed: t.amount, error: null, namesCode: null });
      return { attempts, payouts };
    },
  };
}

test("the claim links the account, then claims every waiting tip and lists the rest", async () => {
  const waiting = [
    { escrow: "e1", amount: 10, state: "waiting" },
    { escrow: "e2", amount: 20, state: "waiting" },
    { escrow: "e3", amount: 5, state: "expired" },
    { escrow: "e4", amount: 7, state: "taken_back" },
    { escrow: "e5", amount: 3, state: "waiting" },
  ];
  const names = fakeNames({ waiting, claims: { e5: { escrow: "e5", amount: 3, address: "addr-e5", claimed: null, error: "gone", namesCode: "taken_back" } } });
  const states = [];
  const done = await linkAndClaim(names, { code: "c0de", handle: "carol" }, (s) => states.push(s.step));
  assert.deepEqual(states, ["linking", "claiming", "claimed"]);
  assert.deepEqual(names.calls.map((c) => c[0]), ["register", "topUp", "waitingTips", "claimTips"], "a failed top-up does not hold the claim up");
  assert.deepEqual(names.kept, [["carol", true]], "the registered handle is saved as linked first");
  assert.equal(done.linked, true);
  assert.deepEqual(done.rows.map((r) => r.state), ["arriving", "arriving", "expired", "taken_back", "taken_back"]);
  // A closed tip is a line of its own, with no amount, and not counted.
  assert.deepEqual(done.rows.map((r) => r.amount), [10, 20, null, null, null]);
  assert.deepEqual(done.rows.map(closedClaimRow), [undefined, undefined, "A tip expired", "A tip was taken back by its sender", "A tip was taken back by its sender"]);
  assert.equal(claimSummary("carol", done.rows, (n) => `₿ ${n}`), "2 tips, ₿ 30, arriving");
  // Each turns confirmed as its payout is credited, by its escrow; then the
  // backup is asked for.
  const one = withPayouts(done.rows, [{ escrow: "e1", state: "credited" }, { escrow: "e2", state: "arriving" }]);
  assert.deepEqual(one.map((r) => r.state).slice(0, 2), ["confirmed", "arriving"]);
  assert.equal(claimLanded(done.rows), false);
  assert.equal(claimLanded(one), true);
  const both = withPayouts(one, [{ escrow: "e2", state: "credited" }]);
  assert.equal(claimSummary("carol", both, (n) => `₿ ${n}`), "2 tips, ₿ 30, arrived");
  assert.equal(withPayouts(both, []), both, "nothing new keeps the rows");
  assert.equal(withPayouts(both, [{ escrow: "e1", state: "arriving" }]), both, "a confirmed row stays confirmed");
});

test("a linked handle the service names is shown only as a handle", async () => {
  const names = { ...fakeNames(), register: async () => ({ outcome: "registered", account: { handle: "\u202ecarol" } }) };
  const states = [];
  await linkAndClaim(names, { code: "c0de", handle: "carol" }, (s) => states.push(s));
  assert.ok(states.every((s) => s.handle === undefined || s.handle === "carol"), JSON.stringify(states));
  const cased = { ...fakeNames(), register: async () => ({ outcome: "registered", account: { handle: "CaRoL" } }) };
  assert.equal((await linkAndClaim(cased, { code: "c0de", handle: "x" })).handle, "carol");
});

test("an account bound to another wallet is replaced only once asked", async () => {
  const names = fakeNames({ bound: true, waiting: [] });
  const asked = await linkAndClaim(names, { code: "c0de", handle: "carol" });
  assert.deepEqual(asked, { step: "bound", handle: "carol", code: "c0de" });
  assert.deepEqual(names.calls, [["register", "c0de", false]], "nothing else is done before the answer");
  const done = await linkAndClaim(names, { code: asked.code, handle: asked.handle, replace: true });
  assert.deepEqual(names.calls.at(-3), ["register", "c0de", true]);
  assert.equal(done.step, "claimed");
  assert.deepEqual(done.rows, []);
  assert.equal(claimSummary("carol", done.rows), "No tips are waiting for @carol");
  assert.ok(!names.calls.some((c) => c[0] === "claimTips"), "with nothing waiting nothing is claimed");
});

test("a spent code asks for a new sign-in; other failures retry the step they failed at", async () => {
  const spent = await linkAndClaim(fakeNames({ codeSpent: true }), { code: "c0de", handle: "carol" });
  assert.equal(spent.step, "failed");
  assert.equal(spent.outcome, "expired");
  const down = Object.assign(new Error("fetch failed"), { namesCode: "unreachable" });
  const unreachable = { ...fakeNames(), register: async () => { throw down; } };
  const failed = await linkAndClaim(unreachable, { code: "c0de", handle: "carol" });
  assert.equal(failed.step, "error");
  assert.deepEqual(failed.retry, { code: "c0de", replace: false });
  assert.match(failed.message, /cannot be reached/);
  // Once linked, a failure retries the claim, not the registration.
  const afterLink = await linkAndClaim(fakeNames({ failWaiting: down }), { code: "c0de", handle: "carol" });
  assert.equal(afterLink.step, "error");
  assert.deepEqual(afterLink.retry, { claim: true });
  assert.equal(afterLink.linked, true);
  const again = await claim(fakeNames({ waiting: [{ escrow: "e1", amount: 0, state: "claimed" }] }), "carol");
  assert.deepEqual(again.rows, [{ escrow: "e1", amount: null, state: "claimed" }]);
  assert.equal(closedClaimRow(again.rows[0]), "A tip was claimed before");
  assert.equal(claimSummary("carol", again.rows), "No tips are waiting for @carol now");
});

test("a tip this wallet claimed before, its payout not in yet, is arriving and collected by the claim", async () => {
  const waiting = [
    { escrow: "e1", amount: 10, state: "claimed", payout: { to: "addr-old", amount: 10 } },
    { escrow: "e2", amount: 4, state: "claimed" },
  ];
  const names = fakeNames({ waiting, payouts: [{ escrow: "e1", amount: 10, state: "arriving" }] });
  const done = await claim(names, "carol");
  assert.ok(names.calls.some((c) => c[0] === "claimTips"), "the claim collects the payout");
  assert.deepEqual(done.rows, [
    { escrow: "e1", amount: 10, state: "arriving" },
    { escrow: "e2", amount: null, state: "claimed" },
  ]);
  assert.equal(claimSummary("carol", done.rows, (n) => `₿ ${n}`), "1 tip, ₿ 10, arriving");
  const landed = withPayouts(done.rows, [{ escrow: "e1", amount: 10, state: "credited" }]);
  assert.equal(landed[0].state, "confirmed");
  // Credited by the claim's own collection, it is in at once.
  const credited = await claim(fakeNames({ waiting, payouts: [{ escrow: "e1", amount: 10, state: "credited" }] }), "carol");
  assert.equal(credited.rows[0].state, "confirmed");
  // A payment to the address the claim named is no sign of the tip:
  // another copy of the wallet may have issued that address too.
  assert.equal(withPayouts(done.rows, [{ escrow: "addr-old", amount: 10, state: "credited" }]), done.rows);
  assert.equal(withReceived(done.rows, ["addr-old"]), done.rows);
});

// The row state machine (`claimRowAfter`): a credit the wallet verified
// wins over whatever the claim said, and nothing moves a confirmed row.
test("a verified credit confirms a tip whatever its claim said, and is final", () => {
  const coin = "c".repeat(64);
  // The claim's answer was lost: not claimed, as far as the claim knows.
  const lost = claimRows([{ escrow: "e1", amount: 35, state: "waiting" }], { attempts: [{ escrow: "e1", amount: 35, claimed: null, error: "no answer" }] });
  assert.deepEqual(lost, [{ escrow: "e1", amount: 35, state: "failed", message: "no answer" }]);
  assert.equal(claimSummary("max", lost, (n) => `₿ ${n}`), "No tips are waiting for @max now");
  // A later listing shows its payout: it was this wallet's claim after all.
  const listed = withPayouts(lost, [{ escrow: "e1", amount: 35, coin, state: "arriving" }]);
  assert.deepEqual(listed, [{ escrow: "e1", amount: 35, coin, state: "arriving" }]);
  assert.deepEqual(coinsToCheck(listed), [coin]);
  // The wallet holds its coin (credited in another tab, say).
  const held = withReceived(listed, [coin]);
  assert.equal(held[0].state, "confirmed");
  assert.equal(claimSummary("max", held, (n) => `₿ ${n}`), "1 tip, ₿ 35, arrived");
  assert.deepEqual(coinsToCheck(held), [], "nothing more to ask once settled");
  // Straight from failed, by a credited payout, too.
  assert.equal(withPayouts(lost, [{ escrow: "e1", amount: 35, state: "credited" }])[0].state, "confirmed");
  // A closed row (claimed before) whose payout is credited is in too.
  const closed = claimRows([{ escrow: "e2", amount: 9, state: "claimed" }]);
  assert.deepEqual(closed, [{ escrow: "e2", amount: null, state: "claimed" }]);
  assert.deepEqual(withPayouts(closed, [{ escrow: "e2", amount: 9, state: "credited" }]), [{ escrow: "e2", amount: 9, state: "confirmed" }]);
  // Terminal: no later event moves a confirmed row.
  for (const event of [{ type: "claiming" }, { type: "claimed", attempt: { claimed: null, error: "x" } }, { type: "unclaimed" }, { type: "payout", payout: { amount: 1, state: "arriving" } }]) {
    assert.equal(claimRowAfter(held[0], event), held[0], event.type);
  }
  // An accepted claim names its payout's coin, so the wallet can be asked.
  const accepted = claimRows([{ escrow: "e3", amount: 4, state: "waiting" }], { attempts: [{ escrow: "e3", amount: 4, claimed: 4, coin }] });
  assert.deepEqual(accepted, [{ escrow: "e3", amount: 4, coin, state: "arriving" }]);
});

test("the claim's rows hold every escrow its own read claimed or collected", () => {
  // Listed: e1. The claim's own listing also found e2 waiting, and the
  // payout of e3, an earlier claim's.
  const rows = claimRows([{ escrow: "e1", amount: 4, state: "waiting" }], {
    attempts: [{ escrow: "e1", amount: 4, claimed: 4 }, { escrow: "e2", amount: 5, claimed: 5 }],
    payouts: [{ escrow: "e3", amount: 6, state: "credited" }],
  });
  assert.deepEqual(rows, [
    { escrow: "e1", amount: 4, state: "arriving" },
    { escrow: "e2", amount: 5, state: "arriving" },
    { escrow: "e3", amount: 6, state: "confirmed" },
  ]);
  assert.equal(claimSummary("carol", rows, (n) => `₿ ${n}`), "3 tips, ₿ 15, arriving");
});

test("many tips from one sender are a row each", () => {
  const waiting = [1, 2, 3].map((n) => ({ escrow: `e${n}`, amount: n, state: "waiting" }));
  const rows = claimRows(waiting, { attempts: waiting.map((t) => ({ escrow: t.escrow, claimed: t.amount, address: `addr-${t.escrow}` })) });
  assert.deepEqual(rows.map((r) => [r.amount, r.state]), [[1, "arriving"], [2, "arriving"], [3, "arriving"]]);
  assert.equal(claimSummary("carol", rows, (n) => `₿ ${n}`), "3 tips, ₿ 6, arriving");
});

test("claim rows say why a waiting tip was not claimed", () => {
  const rows = claimRows(
    [{ escrow: "a", amount: 1, state: "waiting" }, { escrow: "b", amount: 2, state: "waiting" }, { escrow: "c", amount: 3, state: "waiting" }, { escrow: "d", amount: 4, state: "waiting" }],
    { attempts: [{ escrow: "a", claimed: null, namesCode: "expired" }, { escrow: "b", claimed: null, error: "the names service refused (502): failed", namesCode: "refused" }, { escrow: "d", claimed: null, namesCode: "claimed" }] },
  );
  assert.deepEqual(rows.map((r) => r.state), ["expired", "failed", "failed", "claimed"]);
  assert.match(rows[1].message, /refused/);
  assert.match(rows[2].message, /try again/);
});

test("a claim is made only for a handle saved with the wallet, and its retry saves it again", async () => {
  const names = fakeNames({ keepFails: true, waiting: [{ escrow: "e1", amount: 10, state: "waiting" }] });
  const failed = await linkAndClaim(names, { code: "c0de", handle: "carol" });
  assert.equal(failed.step, "error");
  assert.match(failed.message, /could not save @carol/);
  assert.deepEqual(failed.retry, { claim: true, link: true }, "the retry links again, and does not register again");
  assert.deepEqual(names.calls.map((c) => c[0]), ["register"], "nothing topped up, listed or claimed");
  const again = await claim(fakeNames({ keepFails: true }), "carol", () => {}, { linked: true });
  assert.deepEqual(again.retry, { claim: true, link: false });
  // A claim for the handle linked already only keeps it collected.
  const linked = fakeNames({ waiting: [] });
  await claim(linked, "carol", () => {}, { linked: true });
  assert.deepEqual(linked.kept, [["carol", false]]);
});

test("payouts are collected for the linked handle and every handle linked before, until none is owed", () => {
  assert.deepEqual(payoutHandles("max", ["old", "max", "", null]), ["max", "old"]);
  assert.deepEqual(payoutHandles(null, ["old"]), ["old"]);
  assert.deepEqual(payoutHandles(null, "garbage"), []);
  // Read from what is saved; anything that is not a handle is left out.
  assert.deepEqual(tipHandles(null, null), { link: null, owed: [] });
  assert.deepEqual(tipHandles('"max"', '["old","old",7,"bad handle!"]'), { link: "max", owed: ["old"] });
  assert.deepEqual(tipHandles("{", '"garbage"'), { link: null, owed: [] });
  const none = { link: null, owed: [] };
  // Linking: the handle linked before becomes owed.
  assert.deepEqual(linkedTo(none, "max"), { link: "max", owed: [] });
  assert.deepEqual(linkedTo({ link: "old", owed: [] }, "max"), { link: "max", owed: ["old"] });
  assert.deepEqual(linkedTo({ link: "old", owed: ["old", "max"] }, "max"), { link: "max", owed: ["old", "max"] }, "nothing leaves the owed list");
  const max = { link: "max", owed: ["old"] };
  assert.equal(linkedTo(max, "max"), max, "linked already: unchanged");
  // Unlinking: only the handle it was asked for, which becomes owed.
  assert.deepEqual(unlinked(max, "max"), { link: null, owed: ["old", "max"] });
  assert.deepEqual(unlinked({ link: "max", owed: ["max"] }, "max"), { link: null, owed: ["max"] });
  assert.equal(unlinked(max, "bob"), max, "another handle linked by now stays linked");
  assert.equal(unlinked(none, "max"), none);
  // Collecting before a claim: owed unless linked.
  assert.deepEqual(collecting(max, "new"), { link: "max", owed: ["old", "new"] });
  assert.equal(collecting(max, "max"), max);
  assert.equal(collecting(max, "old"), max);
  // Released only by the service's word that this key is owed nothing there.
  assert.equal(releases({ namesCode: "key" }), true);
  assert.equal(releases({ namesCode: "not_registered" }), true);
  assert.equal(releases({ namesCode: "unreachable" }), false);
  assert.equal(releases(new Error("plain")), false);
  // Settling removes only that handle, from the list as saved by then.
  assert.deepEqual(settled({ link: null, owed: ["max", "old"] }, "max"), { link: null, owed: ["old"] });
  assert.deepEqual(settled({ link: null, owed: ["max"] }, "max"), { link: null, owed: [] });
  assert.deepEqual(settled({ link: null, owed: ["old", "new"] }, "old"), { link: null, owed: ["new"] }, "a handle saved meanwhile stays");
  // Never while it is linked here.
  const linkedOwed = { link: "max", owed: ["max"] };
  assert.equal(settled(linkedOwed, "max"), linkedOwed);
  const other = { link: null, owed: ["old"] };
  assert.equal(settled(other, "max"), other);
});

test("no change to the tip handles ever leaves a handle in neither record but settling it", () => {
  const changes = [(h) => linkedTo(h, "a"), (h) => linkedTo(h, "b"), (h) => unlinked(h, "a"), (h) => unlinked(h, "b"), (h) => collecting(h, "c")];
  const kept = (h) => new Set([h.link, ...h.owed].filter(Boolean));
  let states = [{ link: null, owed: [] }];
  for (let depth = 0; depth < 4; depth++) {
    states = states.flatMap((h) => changes.map((change) => {
      const next = change(h);
      for (const handle of kept(h)) assert.ok(kept(next).has(handle), `${JSON.stringify(h)} keeps @${handle}`);
      return next;
    }));
  }
});

// A step refused because the wallet it was begun for is not installed now
// (the names calls' `walletReplaced`): the claim says so, not that storage
// is full, offers no retry, and goes no further.
test("a claim refused for a changed wallet says so, retries nothing and goes no further", async () => {
  const changed = () => Object.assign(new Error("The wallet changed"), { walletReplaced: true, walletChanged: true });
  const atKeep = { ...fakeNames({ waiting: [{ escrow: "e1", amount: 10, state: "waiting" }] }), keep: async () => { throw changed(); } };
  const kept = await linkAndClaim(atKeep, { code: "c0de", handle: "carol" });
  assert.deepEqual(kept, { step: "changed", handle: "carol", message: WALLET_CHANGED });
  assert.doesNotMatch(kept.message, /storage/i);
  assert.deepEqual(atKeep.calls.map((c) => c[0]), ["register"], "nothing topped up, listed or claimed");
  const atRegister = { ...fakeNames(), register: async () => { throw changed(); } };
  assert.equal((await linkAndClaim(atRegister, { code: "c0de", handle: "carol" })).step, "changed");
  const atWaiting = await claim(fakeNames({ failWaiting: changed() }), "carol", () => {}, { linked: true });
  assert.equal(atWaiting.step, "changed");
  assert.equal(atWaiting.retry, undefined);
  const atClaim = { ...fakeNames({ waiting: [{ escrow: "e1", amount: 10, state: "waiting" }] }), claimTips: async () => { throw changed(); } };
  assert.equal((await claim(atClaim, "carol")).step, "changed");
  assert.equal(namesErrorMessage(changed(), "carol"), WALLET_CHANGED);
  assert.match(signInMessage("other_wallet"), /another wallet, so nothing was linked/);
});

import { displayName, lookupProfile, noXAccount, pictureUrl, PROFILE_UNCHECKED, PROFILES_KEPT, profileUrl, rememberProfile, savedProfile, tippedHandles, tipProfile, tipProfiles, tipSuggestions } from "./tips.js";

const answering = (status, body) => async (url, init) => {
  answering.last = { url, init };
  return { status, ok: status >= 200 && status < 300, json: async () => { if (body instanceof Error) throw body; return body; } };
};

test("a profile is looked up at the tip service, never at X, and read into three outcomes", async () => {
  const base = "https://faucet.test/faucet/names/";
  assert.equal(profileUrl(base, "carol"), "https://faucet.test/faucet/names/profile/carol");
  assert.equal(pictureUrl(base, "carol"), "https://faucet.test/faucet/names/profile/carol/picture");

  const found = await lookupProfile(base, "carol", { fetch: answering(200, { handle: "CaRol", name: "Carol & co", picture: true }) });
  assert.deepEqual(found, { state: "found", handle: "CaRol", name: "Carol & co", picture: "https://faucet.test/faucet/names/profile/carol/picture" });
  assert.equal(answering.last.url, "https://faucet.test/faucet/names/profile/carol");
  assert.equal(answering.last.init.credentials, "omit");
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: answering(200, { handle: "carol", name: "C", picture: false }) }),
    { state: "found", handle: "carol", name: "C", picture: null });

  assert.deepEqual(await lookupProfile(base, "ghost", { fetch: answering(404, { error: "not_found" }) }), { state: "missing", handle: "ghost" });
  const unavailable = { state: "unavailable", handle: "carol" };
  // A service without the route: its 404 says nothing about X.
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: answering(404, new SyntaxError("not JSON")) }), unavailable);
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: answering(503, { error: "unavailable" }) }), unavailable);
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: async () => { throw new TypeError("offline"); } }), unavailable);
  // An answer about another handle, or one that is not a handle, is not taken.
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: answering(200, { handle: "mallory", name: "M", picture: true }) }), unavailable);
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: answering(200, { handle: "car ol", name: "M" }) }), unavailable);
  // Off: no service, or no handle.
  assert.deepEqual(await lookupProfile(null, "carol", { fetch: answering(200, {}) }), unavailable);
  assert.deepEqual(await lookupProfile(base, "no!", { fetch: answering(200, {}) }), { state: "unavailable", handle: "no!" });
  // No answer in time.
  const slow = (url, { signal }) => new Promise((_, reject) => signal.addEventListener("abort", () => reject(new Error("aborted"))));
  assert.deepEqual(await lookupProfile(base, "carol", { fetch: slow, timeoutMs: 5 }), unavailable);

  assert.equal(noXAccount("ghost"), "No X account called @ghost");
  assert.equal(PROFILE_UNCHECKED, "Couldn't check this handle on X");
});

test("a profile's name, however it comes, loses controls and direction overrides", async () => {
  const base = "https://faucet.test/faucet/names/";
  const evil = "\u202eCa\u200brol\u2066\u200f\ufeff\n";
  const found = await lookupProfile(base, "carol", { fetch: answering(200, { handle: "carol", name: evil, picture: false }) });
  assert.equal(found.name, "Carol");
  assert.equal(tipProfile({ registered: true, handle: "carol", name: evil }, null).name, "Carol");
  assert.equal(savedProfile(rememberProfile({}, { state: "found", handle: "carol", name: evil }), "carol").name, "Carol");
  assert.equal(savedProfile(tipProfiles(JSON.stringify({ carol: { handle: "carol", name: evil, picture: false, at: 1 } })), "carol").name, "Carol");
  assert.equal(displayName("é".repeat(70)), "é".repeat(64), "at most 64 characters");
});

// A profiles object as a plain one, for comparing: they have no prototype.
const plain = (profiles) => ({ ...profiles });

test("the profiles kept are read strictly and changed only by rememberProfile", () => {
  assert.deepEqual(plain(tipProfiles(null)), {});
  assert.deepEqual(plain(tipProfiles("not json")), {});
  assert.deepEqual(plain(tipProfiles("[1]")), {});
  const saved = JSON.stringify({
    carol: { handle: "CaRol", name: "Carol", picture: true, at: 5 },
    Bob: { handle: "Bob", name: "Bob", picture: true, at: 1 },
    dave: { handle: "mallory", name: "M", picture: true, at: 1 },
    erin: { handle: "erin", name: 3 },
  });
  assert.deepEqual(plain(tipProfiles(saved)), { carol: { handle: "CaRol", name: "Carol", picture: true, at: 5 } });

  const none = {};
  const one = rememberProfile(none, { state: "found", handle: "CaRol", name: "Carol", picture: "https://x/p" }, 10);
  assert.deepEqual(plain(one), { carol: { handle: "CaRol", name: "Carol", picture: true, at: 10 } });
  assert.equal(none, rememberProfile(none, { state: "missing", handle: "ghost" }, 11), "only a found or registered profile is kept");
  assert.equal(none, rememberProfile(none, { state: "unavailable", handle: "dave" }, 11));
  assert.equal(one, rememberProfile(one, { state: "found", handle: "CaRol", name: "Carol", picture: "https://x/p" }, 20), "unchanged: not written again");
  const renamed = rememberProfile(one, { state: "found", handle: "carol", name: "Carol B", picture: null }, 30);
  assert.deepEqual(plain(renamed), { carol: { handle: "carol", name: "Carol B", picture: false, at: 30 } });

  let many = {};
  for (let i = 0; i < PROFILES_KEPT + 3; i++) many = rememberProfile(many, { state: "found", handle: `h${i}`, name: "", picture: null }, i);
  assert.equal(Object.keys(many).length, PROFILES_KEPT);
  assert.equal(many.h0, undefined, "the oldest go first");
  assert.ok(many[`h${PROFILES_KEPT + 2}`]);
});

test("profiles keyed by any handle, __proto__ and constructor included, are kept and read as their own", () => {
  let profiles = tipProfiles(null);
  assert.equal(savedProfile(profiles, "constructor"), undefined, "nothing inherited reads as a saved profile");
  assert.deepEqual(tipSuggestions(["constructor"], profiles, "con").rows, [{ handle: "constructor", shown: "constructor", name: "", picture: false }]);
  profiles = rememberProfile(profiles, { state: "found", handle: "__proto__", name: "Proto", picture: null }, 1);
  profiles = rememberProfile(profiles, { state: "found", handle: "Constructor", name: "Builder", picture: "https://x/p" }, 2);
  // Saved as JSON and read back, as the browser keeps them.
  const reread = tipProfiles(JSON.stringify(profiles));
  assert.deepEqual(Object.keys(reread).sort(), ["__proto__", "constructor"]);
  assert.equal(savedProfile(reread, "__proto__").name, "Proto");
  assert.deepEqual(tippedHandles([], reread), ["constructor", "__proto__"]);
  assert.deepEqual(tipSuggestions(["__proto__", "constructor"], reread, "").rows.map((r) => r.name), ["Proto", "Builder"]);
  assert.equal(Object.getPrototypeOf(reread), null);
});

test("a registered handle shows the account its address pays, never the handle's live profile", () => {
  const live = { state: "found", handle: "CaRol", name: "Whoever holds @carol now", picture: "https://names.test/profile/carol/picture" };
  assert.deepEqual(tipProfile({ registered: true, handle: "carol", name: "Carol (registered)" }, live), { state: "registered", handle: "carol", name: "Carol (registered)", picture: null });
  assert.deepEqual(tipProfile({ registered: true, handle: "carol" }, live), { state: "registered", handle: "carol", name: "", picture: null });
  // Escrowed, the tip goes to whoever holds the handle: its live profile.
  assert.equal(tipProfile({ registered: false, handle: "carol" }, live), live);
  assert.deepEqual(tipProfile({ registered: false, handle: "dave" }, live), { state: "unavailable", handle: "dave" }, "another handle's profile is not this one's");
  assert.deepEqual(tipProfile({ registered: false, handle: "carol" }, { state: "unavailable", handle: "carol" }), { state: "unavailable", handle: "carol" });
  // A handle X has no account for is not paid either way.
  for (const registered of [true, false]) {
    assert.deepEqual(tipProfile({ registered, handle: "ghost", name: "G" }, { state: "missing", handle: "ghost" }), { state: "missing", handle: "ghost" });
  }
  // A registered name is kept as the handle's, with no picture.
  const kept = rememberProfile(tipProfiles(null), tipProfile({ registered: true, handle: "carol", name: "Carol (registered)" }, live), 1);
  assert.deepEqual(plain(kept), { carol: { handle: "carol", name: "Carol (registered)", picture: false, at: 1 } });
});

test("Tip on X suggests the handles tipped before by prefix, any case, and the handle typed", () => {
  const transfers = [
    { direction: "OUTGOING", tip: { handle: "carmen" } },
    { direction: "INCOMING" },
    { direction: "OUTGOING", tip: { handle: "bob" } },
    { direction: "OUTGOING", tip: { handle: "carmen" } },
  ];
  const profiles = { carl: { handle: "Carl", name: "Carl", picture: true, at: 9 }, carmen: { handle: "CarMen", name: "Carmen M", picture: false, at: 1 } };
  const handles = tippedHandles(transfers, profiles);
  assert.deepEqual(handles, ["carmen", "bob", "carl"]);

  assert.deepEqual(tipSuggestions(handles, profiles, "@CAR"), {
    rows: [
      { handle: "carmen", shown: "CarMen", name: "Carmen M", picture: false },
      { handle: "carl", shown: "Carl", name: "Carl", picture: true },
    ],
    typed: "car",
  });
  assert.deepEqual(tipSuggestions(handles, profiles, "bo"), { rows: [{ handle: "bob", shown: "bob", name: "", picture: false }], typed: "bo" });
  assert.deepEqual(tipSuggestions(handles, profiles, "zed"), { rows: [], typed: "zed" });
  assert.deepEqual(tipSuggestions(handles, profiles, "a-b"), { rows: [], typed: null });
  assert.deepEqual(tipSuggestions(handles, profiles, "").typed, null);
  assert.equal(tipSuggestions(handles, profiles, "").rows.length, 3, "an empty field lists the handles tipped");
  assert.equal(tipSuggestions(handles, profiles, "", 2).rows.length, 2);
  // The handle typed is read whole: one too long is no handle, never the
  // first 15 of it.
  assert.equal(tipSuggestions(handles, profiles, "@abcdefghijklmno").typed, "abcdefghijklmno");
  assert.equal(tipSuggestions(handles, profiles, "abcdefghijklmnop").typed, null);
  // The field's text is read once, as typed: what it offers to tip is the
  // handle the validator reads, or none.
  for (const typed of ["@@car", "@ car", "car men", "@car@"]) {
    assert.deepEqual(tipSuggestions(handles, profiles, typed), { rows: [], typed: null }, typed);
  }
  assert.equal(tipSuggestions(handles, profiles, " @Carmen ").typed, "carmen");
});

// A restored wallet's question about its X handle (web/README.md, Tips).
test("the restore's handle is typed with or without @, as X spells one", () => {
  assert.equal(typedHandle("Max_1"), "max_1");
  assert.equal(typedHandle(" @Max "), "max");
  for (const value of ["", "@", "max-1", "a b", "abcdefghijklmnop", "@@max", null]) assert.equal(typedHandle(value), null, String(value));
});

test("the restore's question reads only its own values, and is answered once", () => {
  const asked = restoreAsked("m1");
  assert.deepEqual(asked, { state: RESTORE_ASKED, install: "m1" });
  for (const question of [asked, { state: RESTORE_NONE, install: "m1" }, { state: "owed", handle: "max", install: "m1" }, restoreAsked(null)]) {
    assert.deepEqual(restoreQuestion(restoreSaved(question)), question, "read back as saved");
  }
  for (const saved of [null, "", "{", '"ask"', '"none"', '{"handle":"max"}', '{"state":"yes","install":"m1"}', '{"state":"ask"}', '{"state":"ask","install":7}',
    '{"state":"owed","handle":"a b","install":"m1"}', '{"state":"owed","handle":"Max","install":"m1"}', '{"state":"owed","install":"m1"}', "7"]) {
    assert.equal(restoreQuestion(saved), null, String(saved));
  }
  assert.equal(restoreOpen(asked), true);
  assert.deepEqual(restoreAnswered(asked, "max"), { state: "owed", handle: "max", install: "m1" }, "answered under the same restore");
  assert.deepEqual(restoreAnswered(asked, null), { state: RESTORE_NONE, install: "m1" });
  // Answered already (another tab), or never asked: left as it is.
  const none = { state: RESTORE_NONE, install: "m1" };
  assert.equal(restoreAnswered(none, "max"), none);
  const bob = { state: "owed", handle: "bob", install: "m1" };
  assert.equal(restoreAnswered(bob, "max"), bob);
  assert.equal(restoreAnswered(null, "max"), null);
  assert.equal(restoreOwed({ state: "owed", handle: "max", install: "m1" }), "max");
  for (const question of [asked, none, null]) assert.equal(restoreOwed(question), null);
  assert.equal(restoreDone({ state: "owed", handle: "max", install: "m1" }, "max"), null);
  assert.equal(restoreDone(bob, "max"), bob, "another answer is not finished by this one");
  assert.equal(restoreDone(asked, "max"), asked);
});

// A question the page holds unsaved (the restore could not save it) is the
// newest restore's: an answer saved by an earlier restore of the same
// wallet does not settle it; that same restore's question, saved or
// answered since, does. With none held, what is saved stands only under
// the install marker of the wallet installed now.
test("an answer settles only the question of the restore that asked it", () => {
  const held = restoreAsked("m2");
  assert.equal(restoreShown(null, held), held);
  assert.equal(restoreShown({ state: RESTORE_NONE, install: "m1" }, held), held, "an earlier restore's answer");
  assert.equal(restoreShown({ state: RESTORE_NONE, install: null }, held), held, "an answer under no marker");
  assert.equal(restoreShown({ state: "owed", handle: "max", install: "m1" }, held), held);
  const answered = { state: RESTORE_NONE, install: "m2" };
  assert.equal(restoreShown(answered, held), answered, "this restore's answer");
  assert.equal(restoreShown(restoreAsked("m2"), held).install, "m2");
  assert.equal(restoreShown(answered, held, "m3"), answered, "the held restore's own, whatever is asked");
  assert.equal(restoreShown(answered, null, "m2"), answered, "with nothing held, what is saved under the wallet installed now");
  assert.equal(restoreShown(answered, null, "m3"), null, "an earlier restore's, the wallet installed again since");
  assert.equal(restoreShown({ state: "owed", handle: "max", install: "m1" }, null, "m2"), null, "its recovery too");
  assert.equal(restoreShown(answered, null, null), null, "under no marker known");
  assert.equal(restoreShown(answered, null), null);
  assert.equal(restoreShown({ state: RESTORE_NONE, install: null }, null, null), null, "no marker matches no marker");
  assert.equal(restoreShown(null, null, "m2"), null);
  assert.equal(restoreShown({ state: RESTORE_NONE, install: null }, restoreAsked(null)).state, RESTORE_ASKED, "no marker matches no marker");
});

test("a typed handle is linked only where the service says the key holds it", () => {
  const none = { link: null, owed: [] };
  assert.deepEqual(restoredHandles(none, "max", true), { link: "max", owed: [] });
  assert.deepEqual(restoredHandles(none, "max", false), { link: null, owed: ["max"] }, "collected on until the service says nothing is owed");
  assert.deepEqual(restoredHandles({ link: "bob", owed: [] }, "max", false), { link: "bob", owed: ["max"] }, "the link stays");
  assert.deepEqual(restoredHandles({ link: "max", owed: [] }, "max", true), { link: "max", owed: [] });
  const payouts = [
    { handle: "old", state: "arriving" }, { handle: "gone", state: "credited", acknowledged: true },
    { handle: "bad", state: "failed" }, { handle: "max", state: "arriving" }, { handle: "no-t", state: "arriving" },
    { handle: "told", state: "credited", acknowledged: false },
  ];
  assert.deepEqual(restoredHandles(none, "max", true, payouts), { link: "max", owed: ["old", "bad", "told"] }, "a payout not settled keeps its handle collected on");
  assert.equal(notLinkedMessage("max"), "@max is not linked to this wallet. Sign in with X to link it.");
});

// Recovery that answers late never undoes a link made meanwhile: a handle
// linked by the time the result is written stays linked, and the typed one
// is collected on as owed instead.
test("a recovery that answers after another handle was linked keeps the newer link", () => {
  assert.deepEqual(restoredHandles({ link: "bob", owed: [] }, "max", true), { link: "bob", owed: ["max"] });
  assert.deepEqual(restoredHandles({ link: "bob", owed: ["max"] }, "max", true), { link: "bob", owed: ["max"] });
});

test("a payout is settled only once credited and its acknowledgement confirmed", () => {
  assert.equal(payoutSettled({ state: "credited", acknowledged: true }), true);
  for (const payout of [{ state: "credited", acknowledged: false }, { state: "credited" }, { state: "arriving" }, { state: "failed" }, null]) {
    assert.equal(payoutSettled(payout), false, JSON.stringify(payout));
  }
  assert.equal(notLinkedMessage("max"), "@max is not linked to this wallet. Sign in with X to link it.");
});
