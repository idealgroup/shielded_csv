import assert from "node:assert/strict";
import test from "node:test";

import {
  claim, claimingLine, claimLanded, claimRows, claimSummary, closedClaimRow, collecting, handleFromInput, normaliseHandle, isClaimLink, linkAndClaim, linkedTo, markTips, namesErrorMessage, NETWORK_CHANGED, payoutEntries, payoutSettled,
  notLinkedMessage, releases, RESTORE_ASKED, RESTORE_NONE, restoreAnswered, restoreAsked, restoreDone, restoredHandles, restoreOpen, restoreOwed, restoreQuestion, restoreRecovery, restoreSaved, restoreShown, settled, signInMessage, signInReturn, tipExpiry, tipFromLink, tipHandles, tipLinkHandle, tipLabel, tipRevocable, tipState, tipUrl, topUpLow, typedHandle, typedHandles, unlinked, WALLET_CHANGED, claimRowAfter, coinsToCheck, withPayouts, withReceived,
  afterBackgroundClaim, arrivingTipRows, markArrivingTips, BACKGROUND_CLAIM_TRIES, claimableTips, rowSettled, TIP_CHECK_MS, TIP_WATCH_FOR_MS, TIP_WATCH_MS, withClaim, withListedPayouts,
  CLAIMED_TIP, claimActivityNote, markReceivedTips, receivedTipLabel, FAUCET_AFTER_LINK, faucetAfterLink,
  prunedTipSentTimes, receivedTipSent, SENT_SKEW_S, sentTime, TIP_SENT_KEPT, TIP_SENT_PENDING_MS, tipSentTimes, withTipSentTimes,
  accountHandles, alreadyLinkedMessage, faucetNamesReturn, faucetOffer, faucetTipOffer, namesOrigin, OTHER_SERVICE_TIP, isAccountId, LINK_CAP_MESSAGE, linkFull, linkPrivacy, MAX_LINKED_HANDLES, overCapMessage, restoreOverCap, RESTORE_TOO_MANY, signInFragment, walletLinkUrl,
  beginSignIn, SIGN_IN_BEGUN_KEY, SIGN_IN_BEGUN_MS, takeSignInBegun, confirmedRoute,
} from "./tips.js";

// The route a tip is confirmed for is the one the check showed: escrow,
// the kept address, or the account and key of a registered handle whose
// bundle the tip takes.
test("a tip's confirmed route is what the handle's check showed", () => {
  assert.deepEqual(confirmedRoute({ registered: false, handle: "dave", address: null, exhausted: true }), { route: "escrow", address: null });
  assert.deepEqual(confirmedRoute({ registered: true, handle: "carol", address: "a".repeat(64), user_id: "9", key: "b".repeat(64), kept: true }), { route: "registered", address: "a".repeat(64) });
  assert.deepEqual(confirmedRoute({ registered: true, handle: "carol", address: null, user_id: "9", key: "b".repeat(64), kept: false }), { route: "account", address: null, user_id: "9", key: "b".repeat(64) });
});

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
  // Shown as the link writes it; read lowercased.
  assert.equal(tipLinkHandle("https://wallet.test/#tip=@MixedExample", base), "MixedExample");
  assert.equal(tipFromLink("https://wallet.test/#tip=@MixedExample", base), "mixedexample");
  assert.equal(tipLinkHandle(`https://wallet.test/#tip=@${longest}p`, base), null);
  assert.equal(tipLinkHandle("@MixedExample", base), null, "a handle typed is no link");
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
  assert.deepEqual(signInReturn("#names=signed_in&code=AbC-d_e012345678901&handle=Carol&id=42"), { outcome: "signed_in", code: "AbC-d_e012345678901", handle: "carol", id: "42", service: null });
  for (const outcome of ["denied", "expired", "failed"]) {
    assert.deepEqual(signInReturn(`#names=${outcome}`), { outcome, code: null, handle: null, id: null, service: null });
  }
  // The names service a link says issued the code, read as an origin.
  const named = (service) => signInReturn(`#names=signed_in&code=AbC-d_e012345678901&handle=carol&id=42&service=${encodeURIComponent(service)}`).service;
  assert.equal(named("https://Names.Example:443/faucet/names"), "https://names.example");
  for (const service of ["", "names.example", "javascript:alert(1)", "file:///x"]) assert.equal(named(service), null, service);
  assert.equal(namesOrigin("http://127.0.0.1:8080/names"), "http://127.0.0.1:8080");
  assert.equal(namesOrigin(undefined), null);
  // The account's id is required, and read only as 1 to 32 digits.
  for (const id of ["", "x1", "1.5", "-1", "1".repeat(33), "４２"]) {
    assert.equal(signInReturn(`#names=signed_in&code=AbC-d_e012345678901&handle=carol&id=${encodeURIComponent(id)}`).outcome, "failed", id);
  }
  assert.equal(signInReturn("#names=signed_in&code=AbC-d_e012345678901&handle=carol").outcome, "failed", "no id");
  assert.equal(signInReturn(`#names=signed_in&code=AbC-d_e012345678901&handle=carol&id=${"9".repeat(32)}`).id, "9".repeat(32));
  assert.equal(isAccountId("7"), true);
  assert.equal(isAccountId(7), false);
  assert.equal(signInReturn("#claim"), null);
  assert.equal(signInReturn(""), null);
  // A return that does not read is a failed sign-in, never a code.
  assert.equal(signInReturn("#names=signed_in&handle=carol").outcome, "failed");
  assert.equal(signInReturn("#names=signed_in&code=AbCdEfGhIj&handle=no%20handle").outcome, "failed");
  assert.equal(signInReturn("#names=signed_in&code=%3Cscript%3E123&handle=carol").outcome, "failed");
  assert.equal(signInReturn("#names=whatever").outcome, "failed");
  for (const outcome of ["denied", "expired", "failed", "other", "other_service", "not_started_here"]) assert.ok(signInMessage(outcome).length > 10);
});

// The browser-wide record of a sign-in begun here names only its names
// service, is read only by a return within its window, and is used once.
test("a sign-in begun in this browser is read once, by a return within its window", () => {
  const store = () => {
    const values = new Map();
    return { values, getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value), removeItem: key => values.delete(key) };
  };
  const now = 1_800_000_000_000;
  const names = "https://names.test";
  const storage = store();
  beginSignIn(storage, names, now);
  assert.deepEqual(JSON.parse(storage.values.get(SIGN_IN_BEGUN_KEY)), { names, at: now }, "nothing but the service and the time");
  // A load that is not a return leaves a fresh record, and reads nothing.
  assert.equal(takeSignInBegun(storage, now + 1000, false), null);
  assert.ok(storage.values.has(SIGN_IN_BEGUN_KEY), "kept for the return");
  // The return reads it, and removes it.
  assert.equal(takeSignInBegun(storage, now + SIGN_IN_BEGUN_MS, true), names);
  assert.equal(storage.values.has(SIGN_IN_BEGUN_KEY), false, "used once");
  assert.equal(takeSignInBegun(storage, now + SIGN_IN_BEGUN_MS, true), null);
  // Out of its window, from too far ahead, or malformed: read as none, and
  // removed by any load.
  for (const [label, raw] of [
    ["expired", JSON.stringify({ names, at: now - SIGN_IN_BEGUN_MS - 1 })],
    ["from the future", JSON.stringify({ names, at: now + 10 * 60 * 1000 })],
    ["no time", JSON.stringify({ names })],
    ["a time that is not a number", JSON.stringify({ names, at: String(now) })],
    ["no service", JSON.stringify({ at: now })],
    ["a service that is not a string", JSON.stringify({ names: 1, at: now })],
    ["an empty service", JSON.stringify({ names: "", at: now })],
    ["not JSON", "{"],
    ["null", "null"],
  ]) {
    for (const returning of [true, false]) {
      const bad = store();
      bad.values.set(SIGN_IN_BEGUN_KEY, raw);
      assert.equal(takeSignInBegun(bad, now, returning), null, label);
      assert.equal(bad.values.has(SIGN_IN_BEGUN_KEY), false, `${label} removed`);
    }
  }
  // A little ahead of the clock (another tab's read) still counts.
  const ahead = store();
  beginSignIn(ahead, names, now + 1000);
  assert.equal(takeSignInBegun(ahead, now, true), names);
  // Storage that cannot be read, written or cleared reads as none, and throws nothing.
  const broken = { getItem() { throw new Error("blocked"); }, setItem() { throw new Error("blocked"); }, removeItem() { throw new Error("blocked"); } };
  beginSignIn(broken, names, now);
  assert.equal(takeSignInBegun(broken, now, true), null);
});

test("names-service failures read as the app's words, by their code alone", () => {
  assert.match(namesErrorMessage({ namesCode: "unreachable", message: "fetch failed: 10.0.0.1" }, "carol"), /cannot be reached/);
  assert.match(namesErrorMessage({ namesCode: "exhausted" }, "carol"), /^@carol has no unique address .* Nothing was sent\. Try again later\.$/);
  assert.match(namesErrorMessage({ namesCode: "key_changed" }, "carol"), /^@carol's wallet changed/);
  assert.match(namesErrorMessage({ namesCode: "handle" }), /Not an X handle/);
  assert.match(namesErrorMessage({ namesCode: "landing" }, "carol"), /^Your tip to @carol has not landed yet/);
  assert.match(namesErrorMessage({ namesCode: "claimed" }), /claimed already/);
  assert.match(namesErrorMessage({ namesCode: "refused", message: "service words" }), /refused/);
  assert.equal(namesErrorMessage({ namesCode: "network", message: "the names service is on another network" }, "carol"), NETWORK_CHANGED);
  assert.match(NETWORK_CHANGED, /another network.*Nothing was sent, linked or claimed/);
  assert.equal(namesErrorMessage(new Error("plain")), "plain");
  // A call that met the site's restart answer, whatever code it came with.
  assert.equal(namesErrorMessage({ namesCode: "refused", restarting: true }, "carol"), "The service is restarting. Back in a minute.");
});

test("a sent tip's label and state, as Activity shows them", () => {
  // Local noon: the label is formatted in the local time zone, so it
  // reads 2 Dec in any zone.
  const expires = new Date(2026, 11, 2, 12).getTime() / 1000;
  assert.equal(tipLabel({ handle: "carol" }), "Tip to @carol");
  // Paid, not yet held by the tip service: not "waiting" for a claim.
  assert.equal(tipState({ handle: "carol", status: "landing" }), "On its way to the tip service");
  // Escrowed with another names service than the app's now: not handed
  // over, and it says so.
  assert.equal(tipState({ handle: "carol", status: "landing", other_service: "https://old.test" }), OTHER_SERVICE_TIP);
  assert.equal(markTips([{ id: 1, direction: "OUTGOING" }], [{ payment: 1, handle: "carol", status: "landing", escrow: "e", other_service: "https://old.test" }])[0].tip.other_service, "https://old.test");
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
    async keep(handle, id, link) {
      kept.push([handle, id, link]);
      if (keepFails) throw new DOMException("Storage write blocked", "QuotaExceededError");
    },
    async register(code, id, replace) {
      calls.push(["register", code, id, replace]);
      if (codeSpent) throw Object.assign(new Error("refused"), { namesCode: "code" });
      if (bound && !replace) throw Object.assign(new Error("refused"), { namesCode: "bound" });
      return { outcome: replace ? "rekeyed" : "registered", account: { handle: "carol", user_id: id, unused: 0 } };
    },
    async topUp(handle, id) { calls.push(["topUp", handle, id]); throw new Error("best effort"); },
    async waitingTips(handle, id) {
      calls.push(["waitingTips", handle, id]);
      if (failWaiting) throw failWaiting;
      return waiting;
    },
    async claimTips(handle, id) {
      calls.push(["claimTips", handle, id]);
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
  const entered = [];
  const done = await linkAndClaim(names, { code: "c0de", handle: "carol", id: "9" }, (s) => (states.push(s.step), entered.push(s)));
  assert.deepEqual(states, ["linking", "claiming", "claiming", "claimed"]);
  assert.equal(entered[1].rows, undefined, "nothing is listed yet");
  assert.deepEqual(entered[2].rows.map((r) => r.state), ["claiming", "claiming", "expired", "taken_back", "claiming"], "the tips listed show while they are claimed");
  assert.equal(claimingLine("carol", entered[1].rows), "Looking for tips to @carol…");
  assert.equal(claimingLine("carol", entered[2].rows), "Claiming 3 tips to @carol…");
  assert.deepEqual(names.calls.map((c) => c[0]), ["register", "topUp", "waitingTips", "claimTips"], "a failed top-up does not hold the claim up");
  assert.deepEqual(names.kept, [["carol", "9", true]], "the registered handle is saved as linked first, with its account");
  assert.ok(names.calls.slice(1).every((c) => c[2] === "9"), "every call after the registration names the account");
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
  await linkAndClaim(names, { code: "c0de", handle: "carol", id: "9" }, (s) => states.push(s));
  assert.ok(states.every((s) => s.handle === undefined || s.handle === "carol"), JSON.stringify(states));
  const cased = { ...fakeNames(), register: async () => ({ outcome: "registered", account: { handle: "CaRoL" } }) };
  assert.equal((await linkAndClaim(cased, { code: "c0de", handle: "x", id: "9" })).handle, "carol");
});

test("an account bound to another wallet is replaced only once asked", async () => {
  const names = fakeNames({ bound: true, waiting: [] });
  const asked = await linkAndClaim(names, { code: "c0de", handle: "carol", id: "9" });
  assert.deepEqual(asked, { step: "bound", handle: "carol", id: "9", code: "c0de" });
  assert.deepEqual(names.calls, [["register", "c0de", "9", false]], "nothing else is done before the answer");
  const done = await linkAndClaim(names, { code: asked.code, handle: asked.handle, id: asked.id, replace: true });
  assert.deepEqual(names.calls.at(-3), ["register", "c0de", "9", true]);
  assert.equal(done.step, "claimed");
  assert.deepEqual(done.rows, []);
  assert.equal(claimSummary("carol", done.rows), "No tips are waiting for @carol. A tip just sent can take a minute to show up; it will arrive here by itself.");
  assert.ok(!names.calls.some((c) => c[0] === "claimTips"), "with nothing waiting nothing is claimed");
});

test("a tip service of another network links nothing and offers no retry against it", async () => {
  const other = Object.assign(new Error("the names service is on another network"), { namesCode: "network" });
  const names = { ...fakeNames(), register: async () => { throw other; } };
  const refused = await linkAndClaim(names, { code: "c0de", handle: "carol", id: "9" });
  assert.equal(refused.step, "failed");
  assert.equal(refused.outcome, "network");
  assert.equal(refused.message, NETWORK_CHANGED);
  assert.equal(refused.retry, undefined);
});

test("a spent code asks for a new sign-in; other failures retry the step they failed at", async () => {
  const spent = await linkAndClaim(fakeNames({ codeSpent: true }), { code: "c0de", handle: "carol", id: "9" });
  assert.equal(spent.step, "failed");
  assert.equal(spent.outcome, "expired");
  const down = Object.assign(new Error("fetch failed"), { namesCode: "unreachable" });
  const unreachable = { ...fakeNames(), register: async () => { throw down; } };
  const failed = await linkAndClaim(unreachable, { code: "c0de", handle: "carol", id: "9" });
  assert.equal(failed.step, "error");
  assert.deepEqual(failed.retry, { code: "c0de", replace: false });
  assert.match(failed.message, /cannot be reached/);
  // Once linked, a failure retries the claim, not the registration.
  const afterLink = await linkAndClaim(fakeNames({ failWaiting: down }), { code: "c0de", handle: "carol", id: "9" });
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
    { escrow: "e1", amount: 10, state: "arriving", to: "addr-old" },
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
  const failed = await linkAndClaim(names, { code: "c0de", handle: "carol", id: "9" });
  assert.equal(failed.step, "error");
  assert.match(failed.message, /could not save @carol/);
  assert.deepEqual(failed.retry, { claim: true, link: true }, "the retry links again, and does not register again");
  assert.deepEqual(names.calls.map((c) => c[0]), ["register"], "nothing topped up, listed or claimed");
  const again = await claim(fakeNames({ keepFails: true }), "carol", () => {}, { linked: true, id: "9" });
  assert.deepEqual(again.retry, { claim: true, link: false });
  // A claim for the handle linked already only keeps it collected.
  const linked = fakeNames({ waiting: [] });
  await claim(linked, "carol", () => {}, { linked: true, id: "9" });
  assert.deepEqual(linked.kept, [["carol", "9", false]]);
});

const e = (handle, id) => ({ handle, id });
test("payouts are collected for every linked entry and every entry linked before, until none is owed", () => {
  const none = { links: [], owed: [] };
  assert.deepEqual(payoutEntries({ links: [e("max", "1")], owed: [e("old", "1"), e("max", "1"), e("bob", "2")] }), [e("max", "1"), e("old", "1"), e("bob", "2")]);
  assert.deepEqual(payoutEntries(none), []);
  // Read from what is saved; anything that is not an entry is left out,
  // and a value saved in another shape (one handle, handles alone) reads as none.
  assert.deepEqual(tipHandles(null, null), none);
  assert.deepEqual(tipHandles('"max"', '["old","old"]'), none, "an earlier single handle reads as none, without throwing");
  assert.deepEqual(tipHandles('[{"handle":"max","id":"1"},{"handle":"max","id":"1"},{"handle":"Bad","id":"2"},{"handle":"bob","id":"x"},7]', '[{"handle":"old","id":"1"},"old"]'),
    { links: [e("max", "1")], owed: [e("old", "1")] });
  assert.deepEqual(tipHandles("{", '"garbage"'), none);
  const six = JSON.stringify([1, 2, 3, 4, 5, 6].map((n) => e(`h${n}`, String(n))));
  assert.equal(tipHandles(six, null).links.length, MAX_LINKED_HANDLES, "no more than the cap is read");
  // Linking adds an entry; linking an account again under a new handle
  // (a rename) replaces its handle, the old one owed.
  const max = linkedTo(none, e("max", "1"));
  assert.deepEqual(max, { links: [e("max", "1")], owed: [] });
  const two = linkedTo(max, e("bob", "2"));
  assert.deepEqual(two, { links: [e("max", "1"), e("bob", "2")], owed: [] });
  assert.equal(linkedTo(two, e("max", "1")), two, "linked already: unchanged");
  assert.deepEqual(linkedTo(two, e("maxi", "1")), { links: [e("maxi", "1"), e("bob", "2")], owed: [e("max", "1")] }, "renamed");
  assert.deepEqual(linkedTo(two, e("max", "3")), { links: [e("bob", "2"), e("max", "3")], owed: [e("max", "1")] }, "the handle went to another account");
  // The cap: a sixth account is refused, a rename of one linked is not.
  let full = none;
  for (let n = 1; n <= MAX_LINKED_HANDLES; n++) full = linkedTo(full, e(`h${n}`, String(n)));
  assert.equal(full.links.length, MAX_LINKED_HANDLES);
  assert.equal(linkFull(full, "6"), true);
  assert.equal(linkFull(full, "3"), false);
  assert.equal(linkedTo(full, e("six", "6")), full, "a sixth is refused");
  assert.equal(linkedTo(full, e("h3new", "3")).links.length, MAX_LINKED_HANDLES);
  assert.equal(LINK_CAP_MESSAGE, "This wallet already receives tips for 5 X handles, the most it can. Nothing was linked.");
  // Unlinking: only the entry it was asked for, which becomes owed.
  assert.deepEqual(unlinked(two, e("max", "1")), { links: [e("bob", "2")], owed: [e("max", "1")] });
  assert.equal(unlinked(two, e("max", "9")), two, "another account under the handle by now stays linked");
  assert.equal(unlinked(none, e("max", "1")), none);
  // Collecting before a claim: owed unless linked.
  assert.deepEqual(collecting(two, e("new", "4")), { links: two.links, owed: [e("new", "4")] });
  assert.equal(collecting(two, e("max", "1")), two);
  // Released only by the service's word that this key is owed nothing there.
  assert.equal(releases({ namesCode: "key" }), true);
  assert.equal(releases({ namesCode: "not_registered" }), true);
  assert.equal(releases({ namesCode: "unreachable" }), false);
  assert.equal(releases(new Error("plain")), false);
  // Settling removes only that entry, from the list as saved by then.
  const owed = { links: [], owed: [e("max", "1"), e("old", "1")] };
  assert.deepEqual(settled(owed, e("max", "1")), { links: [], owed: [e("old", "1")] });
  assert.equal(settled(owed, e("max", "2")), owed, "another account's entry is not settled by this one");
  const linkedOwed = { links: [e("max", "1")], owed: [e("max", "1")] };
  assert.equal(settled(linkedOwed, e("max", "1")), linkedOwed, "never while it is linked here");
  // Each account's handle, for labels: a linked one's, else the owed one's.
  assert.deepEqual({ ...accountHandles({ links: [e("maxi", "1")], owed: [e("max", "1"), e("old", "5")] }) }, { 1: "maxi", 5: "old" });
});

test("no change to the tip handles ever leaves an entry in neither record but settling it", () => {
  const changes = [(h) => linkedTo(h, e("a", "1")), (h) => linkedTo(h, e("b", "2")), (h) => linkedTo(h, e("a2", "1")), (h) => linkedTo(h, e("a", "3")),
    (h) => unlinked(h, e("a", "1")), (h) => unlinked(h, e("b", "2")), (h) => collecting(h, e("c", "4"))];
  const kept = (h) => new Set([...h.links, ...h.owed].map((x) => `${x.handle}:${x.id}`));
  let states = [{ links: [], owed: [] }];
  for (let depth = 0; depth < 3; depth++) {
    states = states.flatMap((h) => changes.map((change) => {
      const next = change(h);
      for (const entry of kept(h)) assert.ok(kept(next).has(entry), `${JSON.stringify(h)} keeps ${entry}`);
      return next;
    }));
  }
});

test("a sixth account is refused before anything is registered", async () => {
  const names = { ...fakeNames(), full: async (id) => id === "6" };
  const states = [];
  const done = await linkAndClaim(names, { code: "c0de", handle: "six", id: "6" }, (s) => states.push(s.step));
  assert.deepEqual(done, { step: "full", handle: "six", id: "6", message: LINK_CAP_MESSAGE });
  assert.deepEqual(states, ["full"]);
  assert.deepEqual(names.calls, [], "nothing registered");
  // A save that finds the cap reached meanwhile claims nothing either.
  const late = { ...fakeNames({ waiting: [{ escrow: "e1", amount: 1, state: "waiting" }] }), keep: async () => { throw Object.assign(new Error("full"), { linkFull: true }); } };
  assert.equal((await linkAndClaim(late, { code: "c0de", handle: "six", id: "6" })).step, "full");
  assert.deepEqual(late.calls.map((c) => c[0]), ["register"]);
  // A code whose account is not the one named is a sign-in to make again.
  const mismatched = { ...fakeNames(), register: async () => { throw Object.assign(new Error("refused"), { namesCode: "account" }); } };
  const failed = await linkAndClaim(mismatched, { code: "c0de", handle: "carol", id: "9" });
  assert.equal(failed.step, "failed");
  assert.equal(failed.message, "That sign-in did not match its X account. Sign in again.");
  assert.equal(alreadyLinkedMessage("max"), "Tips to @max already arrive in this wallet. Nothing was changed.");
  assert.equal(linkPrivacy("max"), "The tip service will know this wallet belongs to @max.");
});

// A step refused because the wallet it was begun for is not installed now
// (the names calls' `walletChanged`): the claim says so, not that storage
// is full, offers no retry, and goes no further.
test("a claim refused for a changed wallet says so, retries nothing and goes no further", async () => {
  const changed = () => Object.assign(new Error("The wallet changed"), { walletChanged: true });
  const atKeep = { ...fakeNames({ waiting: [{ escrow: "e1", amount: 10, state: "waiting" }] }), keep: async () => { throw changed(); } };
  const kept = await linkAndClaim(atKeep, { code: "c0de", handle: "carol", id: "9" });
  assert.deepEqual(kept, { step: "changed", handle: "carol", message: WALLET_CHANGED });
  assert.doesNotMatch(kept.message, /storage/i);
  assert.deepEqual(atKeep.calls.map((c) => c[0]), ["register"], "nothing topped up, listed or claimed");
  const atRegister = { ...fakeNames(), register: async () => { throw changed(); } };
  assert.equal((await linkAndClaim(atRegister, { code: "c0de", handle: "carol", id: "9" })).step, "changed");
  const atWaiting = await claim(fakeNames({ failWaiting: changed() }), "carol", () => {}, { linked: true, id: "9" });
  assert.equal(atWaiting.step, "changed");
  assert.equal(atWaiting.retry, undefined);
  const atClaim = { ...fakeNames({ waiting: [{ escrow: "e1", amount: 10, state: "waiting" }] }), claimTips: async () => { throw changed(); } };
  assert.equal((await claim(atClaim, "carol")).step, "changed");
  assert.equal(namesErrorMessage(changed(), "carol"), WALLET_CHANGED);
  assert.match(signInMessage("other_wallet"), /another wallet, so nothing was linked/);
});

import { displayName, lookupProfile, noXAccount, pictureUrl, PROFILES_KEPT, profileUrl, rememberProfile, savedProfile, tippedHandles, tipProfile, tipProfiles, tipSuggestions } from "./tips.js";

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

test("a profile's name keeps its joiners inside and loses them at the ends", () => {
  const family = "\u{1F468}\u200d\u{1F469}\u200d\u{1F467}";
  const technologist = "\u{1F9D1}\u200d\u{1F4BB}";
  const persian = "\u0645\u06cc\u200c\u062e\u0648\u0627\u0647\u0645";
  for (const name of [family, technologist, persian]) assert.equal(displayName(name), name);
  assert.equal(displayName("\u200d\u200c\u202eCarol\u200c\ufeff\u200d"), "Carol");
  assert.equal(displayName("\u200b\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2066\u2067\u2068\u2069\ufeff"), "");
  assert.equal(displayName(`${"a".repeat(63)}\u200dx`), "a".repeat(63), "a cap just after a joiner leaves none at the end");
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

test("the restore's handles are typed as a pasted list is, at most the cap", () => {
  assert.deepEqual(typedHandles(" @Max, bob  carl,,max "), { handles: ["max", "bob", "carl"], invalid: [], tooMany: false });
  assert.deepEqual(typedHandles("max, a-b @@c"), { handles: ["max"], invalid: ["a-b", "@@c"], tooMany: false });
  assert.deepEqual(typedHandles(""), { handles: [], invalid: [], tooMany: false });
  assert.equal(typedHandles("a b c d e f").tooMany, true);
  assert.equal(RESTORE_TOO_MANY, "Enter at most 5 X handles.");
});

test("the restore's question reads only its own values, and is answered once", () => {
  const asked = restoreAsked("m1");
  assert.deepEqual(asked, { state: RESTORE_ASKED, install: "m1" });
  for (const question of [asked, { state: RESTORE_NONE, install: "m1" }, { state: "owed", handles: ["max", "bob"], install: "m1" }, restoreAsked(null)]) {
    assert.deepEqual(restoreQuestion(restoreSaved(question)), question, "read back as saved");
  }
  for (const saved of [null, "", "{", '"ask"', '"none"', '{"handle":"max"}', '{"state":"yes","install":"m1"}', '{"state":"ask"}', '{"state":"ask","install":7}',
    '{"state":"owed","handles":["a b"],"install":"m1"}', '{"state":"owed","handles":["Max"],"install":"m1"}', '{"state":"owed","install":"m1"}', '{"state":"owed","handles":[],"install":"m1"}',
    '{"state":"owed","handles":["a","a"],"install":"m1"}', '{"state":"owed","handle":"max","install":"m1"}', '{"state":"owed","handles":["a","b","c","d","e","f"],"install":"m1"}', "7"]) {
    assert.equal(restoreQuestion(saved), null, String(saved));
  }
  assert.equal(restoreOpen(asked), true);
  assert.deepEqual(restoreAnswered(asked, ["max", "bob"]), { state: "owed", handles: ["max", "bob"], install: "m1" }, "answered under the same restore");
  assert.deepEqual(restoreAnswered(asked, null), { state: RESTORE_NONE, install: "m1" });
  assert.deepEqual(restoreAnswered(asked, []), { state: RESTORE_NONE, install: "m1" });
  // Answered already (another tab), or never asked: left as it is.
  const none = { state: RESTORE_NONE, install: "m1" };
  assert.equal(restoreAnswered(none, ["max"]), none);
  const bob = { state: "owed", handles: ["bob"], install: "m1" };
  assert.equal(restoreAnswered(bob, ["max"]), bob);
  assert.equal(restoreAnswered(null, ["max"]), null);
  assert.deepEqual(restoreOwed({ state: "owed", handles: ["max", "bob"], install: "m1" }), ["max", "bob"]);
  for (const question of [asked, none, null]) assert.equal(restoreOwed(question), null);
  assert.equal(restoreDone({ state: "owed", handles: ["max", "bob"], install: "m1" }, ["max", "bob"]), null);
  assert.equal(restoreDone(bob, ["max"]), bob, "another answer is not finished by this one");
  assert.equal(restoreDone(asked, ["max"]), asked);
  // Either answer has the sync recover the accounts the keyfile saved: none
  // typed is no handle to look up, and done once that recovery is.
  assert.deepEqual(restoreRecovery(bob), ["bob"]);
  assert.deepEqual(restoreRecovery(none), []);
  for (const question of [asked, null]) assert.equal(restoreRecovery(question), null);
  assert.equal(restoreDone(none, []), null);
  assert.equal(restoreDone(none, ["max"]), none);
  assert.equal(restoreDone(asked, []), asked);
});

// A question the page holds unsaved (the restore could not save it) is the
// newest restore's: an answer saved by an earlier restore of the same
// wallet does not settle it; that same restore's question, saved or
// answered since, does. With none held, what is saved stands only under
// the keyfile instance of the wallet open now.
test("an answer settles only the question of the restore that asked it", () => {
  const held = restoreAsked("m2");
  assert.equal(restoreShown(null, held), held);
  assert.equal(restoreShown({ state: RESTORE_NONE, install: "m1" }, held), held, "an earlier restore's answer");
  assert.equal(restoreShown({ state: RESTORE_NONE, install: null }, held), held, "an answer under no marker");
  assert.equal(restoreShown({ state: "owed", handles: ["max"], install: "m1" }, held), held);
  const answered = { state: RESTORE_NONE, install: "m2" };
  assert.equal(restoreShown(answered, held), answered, "this restore's answer");
  assert.equal(restoreShown(restoreAsked("m2"), held).install, "m2");
  assert.equal(restoreShown(answered, held, "m3"), answered, "the held restore's own, whatever is asked");
  assert.equal(restoreShown(answered, null, "m2"), answered, "with nothing held, what is saved under the wallet installed now");
  assert.equal(restoreShown(answered, null, "m3"), null, "an earlier restore's, the wallet installed again since");
  assert.equal(restoreShown({ state: "owed", handles: ["max"], install: "m1" }, null, "m2"), null, "its recovery too");
  assert.equal(restoreShown(answered, null, null), null, "under no marker known");
  assert.equal(restoreShown(answered, null), null);
  assert.equal(restoreShown({ state: RESTORE_NONE, install: null }, null, null), null, "no marker matches no marker");
  assert.equal(restoreShown(null, null, "m2"), null);
  assert.equal(restoreShown({ state: RESTORE_NONE, install: null }, restoreAsked(null)).state, RESTORE_ASKED, "no marker matches no marker");
});

test("typed handles are linked only where the service names a key of this wallet's for them", () => {
  const none = { links: [], owed: [] };
  assert.deepEqual(restoredHandles(none, [e("max", "1"), e("bob", "2")]), { links: [e("max", "1"), e("bob", "2")], owed: [] });
  assert.deepEqual(restoredHandles(none, []), none, "a handle no key of this wallet's holds is not in found, and not linked");
  assert.deepEqual(restoredHandles({ links: [e("max", "1")], owed: [] }, [e("max", "1")]), { links: [e("max", "1")], owed: [] });
  const payouts = [
    { handle: "old", account: "1", state: "arriving" }, { handle: "gone", account: "1", state: "credited", acknowledged: true },
    { handle: "bad", account: "2", state: "failed" }, { handle: "max", account: "1", state: "arriving" }, { handle: "no-t", account: "1", state: "arriving" },
    { handle: "told", account: "1", state: "credited", acknowledged: false }, { handle: "noid", state: "arriving" },
  ];
  assert.deepEqual(restoredHandles(none, [e("max", "1")], payouts), { links: [e("max", "1")], owed: [e("old", "1"), e("bad", "2"), e("told", "1")] }, "a payout not settled keeps its handle collected on, under its account");
  // Past the cap the rest are collected on, and said so.
  let four = none;
  for (let n = 1; n <= 4; n++) four = linkedTo(four, e(`h${n}`, String(n)));
  const found = [e("a", "7"), e("b", "8")];
  assert.deepEqual(restoredHandles(four, found).links.map((x) => x.handle), ["h1", "h2", "h3", "h4", "a"]);
  assert.deepEqual(restoredHandles(four, found).owed, [e("b", "8")]);
  assert.deepEqual(restoreOverCap(four, found), ["b"]);
  assert.deepEqual(restoreOverCap(none, found), []);
  assert.equal(notLinkedMessage("max"), "@max is not linked to this wallet. Sign in with X to link it.");
  assert.equal(notLinkedMessage(["max"]), "@max is not linked to this wallet. Sign in with X to link it.");
  assert.equal(notLinkedMessage(["max", "bob", "eve"]), "@max, @bob and @eve are not linked to this wallet. Sign in with X to link them.");
  assert.equal(overCapMessage(["b"]), "@b was not linked: this wallet already receives tips for 5 X handles. Tips claimed before still arrive.");
});

// Recovery that answers late never undoes a link made meanwhile.
test("a recovery that answers after another handle was linked keeps the newer link", () => {
  assert.deepEqual(restoredHandles({ links: [e("bob", "2")], owed: [] }, [e("max", "1")]), { links: [e("bob", "2"), e("max", "1")], owed: [] });
});

test("a payout is settled only once credited and its acknowledgement confirmed", () => {
  assert.equal(payoutSettled({ state: "credited", acknowledged: true }), true);
  for (const payout of [{ state: "credited", acknowledged: false }, { state: "credited" }, { state: "arriving" }, { state: "failed" }, null]) {
    assert.equal(payoutSettled(payout), false, JSON.stringify(payout));
  }
  assert.equal(notLinkedMessage("max"), "@max is not linked to this wallet. Sign in with X to link it.");
});

// The background claim of the linked handle's tips (main.jsx,
// `claimInBackground`): what is due, what a claim's answers leave to try
// again and when, and how its rows join those shown.
test("the background claim is due only for waiting tips not left alone or waiting out a failure", () => {
  const now = 1_000_000;
  const waiting = [
    { escrow: "w", state: "waiting", expires_at: now / 1000 + 60 },
    { escrow: "x", state: "waiting", expires_at: now / 1000 - 1 },
    { escrow: "c", state: "claimed", payout: { to: "a", amount: 1 } },
    { escrow: "e", state: "expired" },
    { escrow: "t", state: "taken_back" },
    { escrow: "later", state: "waiting" },
    { escrow: "done", state: "waiting" },
  ];
  const tried = { later: { tries: 1, next: now + 1, done: false }, done: { tries: 1, next: Infinity, done: true } };
  assert.deepEqual(claimableTips(waiting, tried, now).map((t) => t.escrow), ["w"]);
  assert.deepEqual(claimableTips(waiting, tried, now + 1).map((t) => t.escrow), ["w", "later"]);
  assert.deepEqual(claimableTips(null, {}, now), []);
});

test("a background claim forgets what it claimed, leaves final refusals alone and backs off the rest", () => {
  const now = 0;
  const due = [{ escrow: "ok" }, { escrow: "gone" }, { escrow: "lost" }, { escrow: "skipped" }];
  const claims = { attempts: [
    { escrow: "ok", claimed: 5 },
    { escrow: "gone", claimed: null, namesCode: "expired" },
    { escrow: "lost", claimed: null, namesCode: "refused", error: "The tip service failed" },
  ], payouts: [] };
  const before = { ok: { tries: 2, next: 0, done: false } };
  const after = afterBackgroundClaim(before, claims, due, now);
  assert.deepEqual(before, { ok: { tries: 2, next: 0, done: false } }, "the tries given are left as they were");
  assert.equal(after.ok, undefined);
  assert.equal(after.gone.done, true);
  assert.deepEqual(after.lost, { tries: 1, next: 2 * TIP_CHECK_MS, done: false });
  assert.deepEqual(after.skipped, { tries: 1, next: 2 * TIP_CHECK_MS, done: false }, "a tip the claim did not get to counts a try");
  for (const code of ["claimed", "taken_back", "key", "not_registered", "handle", "signature"]) {
    assert.equal(afterBackgroundClaim({}, { attempts: [{ escrow: "e", claimed: null, namesCode: code }] }, [], now).e.done, true, code);
  }
  // Every other failure doubles the wait, and gives up after a few.
  let tried = {};
  const waits = [];
  for (let i = 0; i < BACKGROUND_CLAIM_TRIES; i++) {
    tried = afterBackgroundClaim(tried, { attempts: [{ escrow: "e", claimed: null, error: "no answer" }] }, [{ escrow: "e" }], now);
    waits.push(tried.e.next / TIP_CHECK_MS);
  }
  assert.deepEqual(waits, [2, 4, 8, 16, 32]);
  assert.equal(tried.e.done, true);
  // A claim that failed whole counts a try for every tip it was made for.
  assert.deepEqual(afterBackgroundClaim({}, null, [{ escrow: "a" }], now), { a: { tries: 1, next: 2 * TIP_CHECK_MS, done: false } });
});

test("a background claim's rows join those shown through the row state machine", () => {
  const shown = [
    { escrow: "old", amount: 3, state: "confirmed" },
    { escrow: "lost", amount: 4, state: "failed", message: "Not claimed: try again" },
  ];
  const waiting = [{ escrow: "lost", amount: 4, state: "waiting" }, { escrow: "new", amount: 5, state: "waiting" }, { escrow: "gone", amount: 1, state: "expired" }];
  const claims = { attempts: [{ escrow: "lost", amount: 4, claimed: 4, coin: "c1" }, { escrow: "new", amount: 5, claimed: 5 }], payouts: [{ escrow: "old", amount: 3, state: "arriving" }] };
  const rows = withClaim(shown, waiting, claims);
  assert.deepEqual(rows, [
    { escrow: "old", amount: 3, state: "confirmed" },
    { escrow: "lost", amount: 4, coin: "c1", state: "arriving" },
    { escrow: "new", amount: 5, state: "arriving" },
    { escrow: "gone", amount: null, state: "expired" },
  ]);
  assert.equal(claimSummary("max", rows), "3 tips, 12, arriving");
  assert.equal(withClaim(rows, [], { attempts: [], payouts: [] }), rows, "unchanged rows are the same array");
  assert.deepEqual(rows.filter(rowSettled).map((r) => r.escrow), ["old", "gone"]);
});

test("a received payment is labelled a tip by the address it paid, under the handle kept for its account", () => {
  assert.equal(receivedTipLabel({ handle: "carol" }), "Tip via @carol");
  assert.equal(receivedTipLabel({ handle: null }), "Tip via X", "an account no longer kept here");
  assert.equal(CLAIMED_TIP, "Claimed");
  const accounts = accountHandles({ links: [e("carol", "9")], owed: [e("olddave", "4")] });
  const transfers = [
    { id: "1", direction: "INCOMING", tipVia: { account: "9", claimed: true } },
    { id: "2", direction: "INCOMING", tipVia: null },
    { id: "3", direction: "OUTGOING", tipVia: { account: "9", claimed: false } },
    { id: "4", direction: "INCOMING", tipVia: { account: "4", claimed: false } },
    { id: "5", direction: "INCOMING", tipVia: { account: "77", claimed: true } },
    { id: "6", direction: "INCOMING", tipVia: { account: "__proto__", claimed: true } },
  ];
  const marked = markReceivedTips(transfers, accounts);
  assert.deepEqual(marked[0].receivedTip, { handle: "carol", claimed: true });
  assert.equal(marked[1], transfers[1]);
  assert.equal(marked[2], transfers[2]);
  assert.deepEqual(marked[3].receivedTip, { handle: "olddave", claimed: false }, "a direct tip");
  assert.deepEqual(marked[4].receivedTip, { handle: null, claimed: true });
  assert.equal(marked[5], transfers[5], "not an account id");
  const plain = [transfers[1], transfers[2]];
  assert.equal(markReceivedTips(plain, accounts), plain);
});

test("the faucet's opt-in reads its names return and links to the wallet app with it", () => {
  const signIn = faucetNamesReturn("#names=signed_in&code=AbC-d_e012345678901&handle=Max&id=42");
  assert.deepEqual(signIn, { outcome: "signed_in", code: "AbC-d_e012345678901", handle: "max", id: "42", service: null });
  for (const hash of ["", "#names=denied", "#names=signed_in&code=AbC-d_e012345678901&handle=max", "#session=1&wallet=x"]) assert.equal(faucetNamesReturn(hash), null, hash);
  // Offered only for a code labelled as issued by the names service the
  // page is configured with.
  assert.equal(faucetOffer(signIn, "https://faucet.test/faucet/names"), null, "labelled with none");
  const labelled = faucetNamesReturn("#names=signed_in&code=AbC-d_e012345678901&handle=Max&id=42&service=https%3A%2F%2Ffaucet.test");
  assert.equal(faucetOffer(labelled, null), null);
  assert.equal(faucetOffer(labelled, "not a url"), null);
  assert.equal(faucetOffer(labelled, "https://other.test/faucet/names"), null);
  assert.equal(faucetOffer(null, "https://faucet.test"), null);
  const offer = faucetOffer(labelled, "https://Faucet.test/faucet/names");
  assert.equal(offer.service, "https://faucet.test");
  const link = walletLinkUrl("https://wallet.test", offer);
  assert.equal(link, "https://wallet.test/#names=signed_in&code=AbC-d_e012345678901&handle=max&id=42&service=https%3A%2F%2Ffaucet.test");
  assert.deepEqual(signInReturn(new URL(link).hash), offer, "the wallet reads the link as a names sign-in, with its service");
  assert.equal(new URL(link).search, "", "the code is in the fragment alone");
  assert.equal(signInFragment(signIn), "names=signed_in&code=AbC-d_e012345678901&handle=max&id=42");
  assert.equal(faucetTipOffer("max"), "Also receive tips sent to @max here?");
});

test("a settled or empty claim points to Activity for the tips received", () => {
  const note = "Received tips show in Activity.";
  assert.equal(claimActivityNote([]), note);
  assert.equal(claimActivityNote([{ escrow: "e", state: "confirmed", amount: 1 }, { escrow: "f", state: "expired", amount: null }]), note);
  assert.equal(claimActivityNote([{ escrow: "e", state: "arriving", amount: 1 }]), "");
  assert.equal(claimActivityNote([{ escrow: "e", state: "failed", amount: 1 }]), "");
});

// After a link, the claim's outcome points to the faucet (web/README.md,
// Claim): only for a registration's outcome, while a campaign that takes
// X sign-ins runs, and for a wallet with no faucet claim of its own.
test("the faucet is offered after a link only while a campaign takes X sign-ins, to a wallet with no claim", () => {
  const status = { issuer: "https://faucet.test", today: 20771, campaign: { start: 20771, days: 14 }, token_keys: [{ day: 0, key: "k0" }], places: 3 };
  const claims = { claimable: false, enrolled: false };
  const linked = { step: "claimed", handle: "dave", rows: [], registered: true };
  const offer = (state, changes = {}) => faucetAfterLink(state, { faucet: "/faucet", status, providers: ["github", "x"], claims, asks: [], ...changes });
  assert.equal(offer(linked), true);
  assert.equal(offer({ ...linked, rows: [{ escrow: "e", amount: 35, state: "arriving" }] }), true, "with tips arriving too");
  assert.match(FAUCET_AFTER_LINK, /^Linking doesn't pay coins\. You can get coins from the faucet with this X account\.$/);
  assert.doesNotMatch(FAUCET_AFTER_LINK, /₿|\d/, "no amount is promised");
  for (const [why, state, changes] of [
    ["a check of a handle linked before", { ...linked, registered: undefined }, {}],
    ["a claim still in flight", { ...linked, step: "claiming" }, {}],
    ["a failed link", { step: "error", handle: "dave", message: "x", registered: true }, {}],
    ["a failed sign-in", { step: "failed", outcome: "denied", message: "x" }, {}],
    ["no faucet", linked, { faucet: null }],
    ["no status read", linked, { status: null }],
    ["no sign-in claims", linked, { status: { ...status, token_keys: [] } }],
    ["no campaign", linked, { status: { ...status, campaign: null } }],
    ["a campaign over", linked, { status: { ...status, today: 20771 + 14 } }],
    ["no places today", linked, { status: { ...status, places: 0 } }],
    ["no X sign-in", linked, { providers: ["github"] }],
    ["claims not known yet", linked, { claims: null }],
    ["signed in for the campaign", linked, { claims: { ...claims, enrolled: true } }],
    ["a claim to spend", linked, { claims: { ...claims, claimable: true } }],
    ["an ask on record", linked, { asks: [{ faucet: true }] }],
  ]) assert.equal(offer(state, changes), false, why);
});

test("contactHandle reads an @handle, an X profile link or a tip link, and nothing else", async () => {
  const { contactHandle } = await import("./tips.js");
  const base = "https://wallet.test/";
  assert.deepEqual(contactHandle(" @Erin_X ", base), { handle: "erin_x", shown: "Erin_X" });
  assert.deepEqual(contactHandle("https://x.com/Erin_X", base), { handle: "erin_x", shown: "Erin_X" });
  assert.deepEqual(contactHandle("twitter.com/erin/", base), { handle: "erin", shown: "erin" });
  assert.deepEqual(contactHandle("https://mobile.twitter.com/erin?s=20", base), { handle: "erin", shown: "erin" });
  assert.deepEqual(contactHandle("https://other.test/#tip=@Dana", base), { handle: "dana", shown: "Dana" });
  for (const text of ["erin", "@", "@two words", "@sixteen_letters_", "https://x.com/home", "https://x.com/erin/status/1", "https://example.com/erin", "scsv:tscsv1card", "https://wallet.test/#contact=tscsv1card"]) {
    assert.equal(contactHandle(text, base), null, text);
  }
});

test("xContacts starts with the starters, keeps the saved case, and refuses what it cannot read", async () => {
  const { savedXContacts, STARTER_X_HANDLES, withXContacts, withoutXContact, xContacts } = await import("./tips.js");
  const starters = xContacts(null);
  assert.deepEqual(starters.map((c) => c.shown), [...STARTER_X_HANDLES]);
  assert.deepEqual(starters[2], { handle: "liameagen", shown: "liameagen", name: "" });
  assert.equal(xContacts("[]"), null, "text is no list");
  assert.equal(xContacts({}), null);
  assert.deepEqual(xContacts([{ handle: "Erin" }, { handle: "erin" }, { handle: "no good" }, 7]), [{ handle: "erin", shown: "Erin", name: "" }]);
  const added = withXContacts(starters, [{ handle: "erin_x", shown: "Erin_X", name: "Erin" }, { handle: "liameagen", shown: "liameagen" }]);
  assert.equal(added.length, 5, "a saved handle is not added twice");
  assert.equal(withXContacts(added, [{ handle: "erin_x", shown: "erin_x" }]), added, "nothing new: the list itself");
  const removed = withoutXContact(added, "LiamEagen");
  assert.deepEqual(savedXContacts(removed), [{ handle: "therealyingtong" }, { handle: "robin_linus" }, { handle: "lucidLuckyLee" }, { handle: "Erin_X", name: "Erin" }]);
  assert.equal(withoutXContact(removed, "nobody"), removed);
  assert.deepEqual(xContacts(savedXContacts(removed)), removed, "what is kept reads back the same");
});

test("xContactBook keeps the contacts, the handles removed until saved again, and a tip list answered, in one value", async () => {
  const { changedXContactBook, savedXContactBook, withXContacts, withoutXContact, xContactBook, xContacts } = await import("./tips.js");
  const none = xContactBook(null);
  assert.deepEqual(none, { contacts: xContacts(null), removed: [], list: null }, "nothing kept: the starters, none removed, no list");
  assert.equal(xContactBook("{not json"), null);
  assert.equal(xContactBook("[]"), null, "a bare list is not read");
  assert.equal(xContactBook("{}"), null, "nor an object without its contacts");
  assert.equal(xContactBook('{"removed":["dave"],"list":null}'), null);
  assert.deepEqual(xContactBook('{"contacts":[{"handle":"Erin"}],"removed":["Dave","dave","no good",7],"list":5}'), { contacts: [{ handle: "erin", shown: "Erin", name: "" }], removed: ["dave"], list: null });
  const after = withoutXContact(none.contacts, "robin_linus");
  const removed = changedXContactBook(none, after);
  assert.deepEqual(removed, { contacts: after, removed: ["robin_linus"], list: null });
  assert.equal(changedXContactBook(removed, removed.contacts), removed, "nothing changed: the book itself");
  const back = withXContacts(after, [{ handle: "robin_linus", shown: "robin_linus" }]);
  assert.deepEqual(changedXContactBook(removed, back), { contacts: back, removed: [], list: null }, "saved again, no longer removed");
  const answered = changedXContactBook(none, none.contacts, "f".repeat(32));
  assert.deepEqual(answered, { contacts: none.contacts, removed: [], list: "f".repeat(32) }, "a list answered alone changes the book");
  const kept = JSON.stringify(savedXContactBook(removed));
  assert.deepEqual(JSON.parse(kept), { contacts: [{ handle: "therealyingtong" }, { handle: "liameagen" }, { handle: "lucidLuckyLee" }], removed: ["robin_linus"], list: null });
  assert.deepEqual(xContactBook(kept), removed, "what is kept reads back the same");
  assert.deepEqual(xContactBook(JSON.parse(kept)), removed, "as text or as parsed");
});

test("a claim's tips on their way show in Activity until each is credited", () => {
  const coin = "c0ffee";
  // Right after a claim: one arriving, one closed, one not claimed.
  const rows = claimRows([{ escrow: "e1", amount: 30, state: "waiting" }, { escrow: "e2", amount: 9, state: "expired" }, { escrow: "e3", amount: 4, state: "waiting" }], {
    attempts: [{ escrow: "e1", amount: 30, claimed: 30, coin }, { escrow: "e3", amount: 4, claimed: null, error: "no answer" }],
  });
  const view = { step: "claimed", handle: "alice", id: "1", rows };
  assert.deepEqual(arrivingTipRows(view), [{ id: "arriving-tip:e1", amount: 30, arrivingTip: { handle: "alice", escrow: "e1" } }]);
  // Once the wallet holds its coin the row is confirmed, and nothing is arriving.
  assert.deepEqual(arrivingTipRows({ ...view, rows: withReceived(rows, [coin]) }), []);
  // Only a claim's outcome has rows to show.
  assert.deepEqual(arrivingTipRows({ step: "claiming", handle: "alice" }), []);
  assert.deepEqual(arrivingTipRows(null), []);
});

test("a payout the wallet already lists is the tip's one row, marked as the tip", () => {
  // Each claim names an address of its own; the wallet's history names a
  // coin by another value than a payout does, so the address joins them.
  const rows = claimRows([{ escrow: "e1", amount: 30, state: "waiting" }, { escrow: "e2", amount: 7, state: "waiting" }], {
    attempts: [{ escrow: "e1", amount: 30, claimed: 30, coin: "c0ffee", address: "AB12" }, { escrow: "e2", amount: 7, claimed: 7, address: "cd34" }],
  });
  assert.deepEqual(rows.map((r) => r.to), ["AB12", "cd34"]);
  const view = { step: "claimed", handle: "alice", id: "1", rows };
  // Handed over, kept until its sigil lands: the wallet's own row for it.
  const kept = { id: "incoming-1d", coin: "1d", direction: "INCOMING", status: "PRECONFIRMED", amount: 30, counterparty: "ab12", memo: "Not yet in balance" };
  const other = { id: "incoming-beef", coin: "beef", direction: "INCOMING", status: "PRECONFIRMED", amount: 2, counterparty: "ee55" };
  const sent = { id: "3", coin: "9a", direction: "OUTGOING", status: "COMPLETED", amount: 30, counterparty: "ab12" };
  const transfers = [kept, other, sent];
  // That tip has no row of its own; one whose payment is not listed has.
  assert.deepEqual(arrivingTipRows(view, transfers).map((r) => r.id), ["arriving-tip:e2"]);
  assert.deepEqual(arrivingTipRows(view, [other, sent]).map((r) => r.id), ["arriving-tip:e1", "arriving-tip:e2"]);
  assert.deepEqual(arrivingTipRows(view).map((r) => r.id), ["arriving-tip:e1", "arriving-tip:e2"]);
  assert.deepEqual(markArrivingTips(transfers, view), [{ ...kept, receivedTip: { handle: "alice", claimed: true } }, other, sent]);
  // Credited a moment before the claim's row hears of it: the history's
  // own row, already marked, is the one row too.
  const credited = { id: "9", coin: "1d", direction: "INCOMING", status: "COMPLETED", amount: 30, counterparty: "ab12", receivedTip: { handle: "alice", claimed: true } };
  assert.deepEqual(arrivingTipRows(view, [credited]).map((r) => r.id), ["arriving-tip:e2"]);
  assert.equal(markArrivingTips([credited], view)[0], credited);
  // Nothing of the claim's among them, or no claim's outcome: as they are.
  const plain = [other, sent];
  assert.equal(markArrivingTips(plain, view), plain);
  assert.equal(markArrivingTips(transfers, null), transfers);
  assert.equal(markArrivingTips(transfers, { step: "claiming", handle: "alice" }), transfers);
  // A row with no address known (a claim's answer that named none) matches nothing.
  const bare = { ...view, rows: rows.map(({ to, ...row }) => row) };
  assert.equal(arrivingTipRows(bare, transfers).length, 2);
  assert.equal(markArrivingTips(transfers, bare), transfers);
  // Once confirmed, nothing is marked from the claim: the history's own mark stands.
  assert.equal(markArrivingTips(transfers, { ...view, rows: withReceived(rows, ["c0ffee"]) }), transfers);
});

test("a listing that claimed nothing shows the payouts the service still lists as arriving", () => {
  const entry = { handle: "alice", id: "1" };
  const payout = { to: "aa", amount: 30, coin: "c1" };
  const waiting = [{ escrow: "e1", amount: 30, state: "claimed", payout }, { escrow: "e2", amount: 5, state: "waiting" }];
  // After a reload: no claim shown, so the listed payout becomes one; a tip
  // still waiting is left to the claim, not shown as not claimed.
  const fresh = withListedPayouts(null, entry, waiting);
  assert.deepEqual(fresh, { step: "claimed", handle: "alice", id: "1", linked: true, rows: [{ escrow: "e1", amount: 30, state: "arriving", coin: "c1", to: "aa" }] });
  assert.equal(arrivingTipRows(fresh).length, 1);
  // Nothing listed with a payout: nothing changes.
  assert.equal(withListedPayouts(null, entry, [waiting[1]]), null);
  // This claim's rows shown already gain only what they lack.
  const same = withListedPayouts(fresh, entry, waiting, { same: true });
  assert.equal(same, fresh);
  const more = withListedPayouts(fresh, entry, [...waiting, { escrow: "e3", amount: 7, state: "claimed", payout: { ...payout, amount: 7, coin: "c3" } }], { same: true });
  assert.deepEqual(more.rows.map((r) => [r.escrow, r.state]), [["e1", "arriving"], ["e3", "arriving"]]);
  // Another handle's claim still on its way, or the dialog open on another
  // claim, is left as it is; a settled one gives way.
  const other = { step: "claimed", handle: "bob", id: "2", rows: [{ escrow: "b1", amount: 3, state: "arriving", coin: "b" }] };
  assert.equal(withListedPayouts(other, entry, waiting), other);
  assert.equal(withListedPayouts(null, entry, waiting, { open: true }), null);
  const settledOther = { ...other, rows: [{ ...other.rows[0], state: "confirmed" }] };
  assert.equal(withListedPayouts(settledOther, entry, waiting).handle, "alice");
});

test("the tips' sync watches a claim on a quicker clock for a while", () => {
  assert.ok(TIP_WATCH_MS < TIP_CHECK_MS);
  assert.ok(TIP_WATCH_FOR_MS >= 60 * 1000);
});

// Received tips show when they were sent (web/README.md, Activity): the
// service's `tipped_at`, kept in this browser by the payout's address.
test("a sent time is taken only as a positive number of seconds no later than the arrival, give or take the skew", () => {
  const arrival = 1_700_000_000_000;
  assert.equal(sentTime(1_699_000_000, arrival), 1_699_000_000);
  assert.equal(sentTime(arrival / 1000 + SENT_SKEW_S, arrival), arrival / 1000 + SENT_SKEW_S, "within the skew");
  assert.equal(sentTime(arrival / 1000 + SENT_SKEW_S + 1, arrival), null, "after the payout arrived");
  for (const bad of [0, -5, NaN, Infinity, "1699000000", null, undefined, {}]) assert.equal(sentTime(bad, arrival), null, String(bad));
  assert.equal(sentTime(1_699_000_000, NaN), null, "no arrival to check it against");
});

test("a claim's rows carry each listed tip's sent time, and the payout's address with it", () => {
  const rows = claimRows([{ escrow: "e1", amount: 30, state: "waiting", tipped_at: 1_699_000_000 }, { escrow: "e2", amount: 7, state: "waiting", tipped_at: "soon" }], {
    attempts: [{ escrow: "e1", amount: 30, claimed: 30, address: "AB12" }, { escrow: "e2", amount: 7, claimed: 7, address: "cd34" }],
  });
  assert.deepEqual(rows.map((r) => [r.to, r.sentAt]), [["AB12", 1_699_000_000], ["cd34", undefined]]);
  // A row first heard of from a payout gains it from a later listing.
  const bare = claimRows([], { payouts: [{ escrow: "e3", amount: 5, address: "ef56", state: "arriving" }] });
  assert.equal(bare[0].sentAt, undefined);
  const listed = withClaim(bare, [{ escrow: "e3", amount: 5, state: "claimed", tipped_at: 1_698_000_000 }]);
  assert.equal(listed[0].sentAt, 1_698_000_000);
  assert.equal(withClaim(listed, [{ escrow: "e3", amount: 5, state: "claimed", tipped_at: 1_698_000_000 }]), listed, "nothing new: the rows themselves");
});

test("sent times are kept by payout address, bounded, and read back only as they were kept", () => {
  const now = 1_700_000_000_000;
  const rows = [
    { escrow: "e1", to: "AB12", sentAt: 1_699_000_000, state: "arriving" },
    { escrow: "e2", to: "cd34", sentAt: now / 1000 + SENT_SKEW_S + 60, state: "arriving" },
    { escrow: "e3", sentAt: 1_699_000_000, state: "arriving" },
    { escrow: "e4", to: "not hex", sentAt: 1_699_000_000, state: "arriving" },
  ];
  const none = tipSentTimes(null);
  const times = withTipSentTimes(none, rows, now);
  assert.deepEqual({ ...times }, { ab12: { at: 1_699_000_000, saved: now } }, "a future time, no address or no hex address is not kept");
  assert.equal(Object.getPrototypeOf(times), null);
  assert.equal(withTipSentTimes(times, rows, now + 1), times, "kept already: unchanged");
  assert.deepEqual(tipSentTimes(JSON.stringify(times)), times, "what is kept reads back the same");
  const odd = tipSentTimes('{"__proto__":{"at":1,"saved":1},"AB":{"at":1,"saved":1},"cd":{"at":-1,"saved":1},"ef":{"at":5,"saved":"x"},"0a":{"at":5,"saved":2}}');
  assert.deepEqual({ ...odd }, { "0a": { at: 5, saved: 2 } });
  assert.deepEqual({ ...tipSentTimes("not json") }, {});
  assert.deepEqual({ ...tipSentTimes([1, 2]) }, {});
  // At most TIP_SENT_KEPT, the newest kept.
  let many = none;
  for (let i = 0; i < TIP_SENT_KEPT + 5; i++) many = withTipSentTimes(many, [{ to: i.toString(16).padStart(4, "0"), sentAt: 1_699_000_000 }], now + i);
  assert.equal(Object.keys(many).length, TIP_SENT_KEPT);
  assert.equal(Object.hasOwn(many, "0000"), false, "the oldest dropped");
  assert.equal(Object.hasOwn(many, (TIP_SENT_KEPT + 4).toString(16).padStart(4, "0")), true);
});

test("sent times no listed payment needs are dropped once past the wait for a payout on its way", () => {
  const now = 1_700_000_000_000;
  const times = tipSentTimes({ ab12: { at: 1, saved: now - TIP_SENT_PENDING_MS - 1 }, cd34: { at: 2, saved: now - TIP_SENT_PENDING_MS - 1 }, ef56: { at: 3, saved: now - 1000 }, "0a0a": { at: 4, saved: now - TIP_SENT_PENDING_MS - 1 } });
  const transfers = [{ direction: "INCOMING", counterparty: "AB12" }, { direction: "OUTGOING", counterparty: "cd34" }];
  const left = prunedTipSentTimes(times, transfers, { keep: ["0A0A"], now });
  assert.deepEqual(Object.keys(left).sort(), ["0a0a", "ab12", "ef56"], "listed, still arriving, or saved lately");
  assert.equal(prunedTipSentTimes(left, transfers, { keep: ["0a0a"], now }), left, "nothing to drop: unchanged");
});

test("a claimed tip's row shows its sent time where kept and valid, its arrival otherwise", () => {
  const now = 1_700_000_000_000;
  const accounts = accountHandles({ links: [e("carol", "9")], owed: [] });
  const times = tipSentTimes({ ab12: { at: 1_699_000_000, saved: now }, cd34: { at: 1_700_500_000, saved: now }, ef56: { at: 1_699_000_000, saved: now } });
  const created = new Date(1_699_900_000_000).toISOString();
  const transfers = [
    { id: "1", direction: "INCOMING", counterparty: "AB12", created, tipVia: { account: "9", claimed: true } },
    { id: "2", direction: "INCOMING", counterparty: "cd34", created, tipVia: { account: "9", claimed: true } },
    { id: "3", direction: "INCOMING", counterparty: "ef56", created, tipVia: { account: "9", claimed: false } },
    { id: "4", direction: "INCOMING", counterparty: "9999", created, tipVia: { account: "9", claimed: true } },
  ];
  const marked = markReceivedTips(transfers, accounts, times, now);
  assert.deepEqual(marked[0].receivedTip, { handle: "carol", claimed: true, sent: new Date(1_699_000_000_000).toISOString() });
  assert.deepEqual(marked[1].receivedTip, { handle: "carol", claimed: true }, "sent after it arrived: ignored");
  assert.deepEqual(marked[2].receivedTip, { handle: "carol", claimed: false }, "a direct tip arrives when sent");
  assert.deepEqual(marked[3].receivedTip, { handle: "carol", claimed: true }, "none kept");
  assert.equal(marked[0].created, created, "still placed by its arrival");
  // One not timed yet is checked against now.
  assert.equal(receivedTipSent(times, { counterparty: "ab12", created: null }, now), new Date(1_699_000_000_000).toISOString());
  assert.equal(receivedTipSent(times, { counterparty: "cd34", created: null }, now), null);
  assert.equal(receivedTipSent(null, transfers[0], now), null);
});

test("a tip on its way, and its payout's row before it is credited, show the claim's sent time", () => {
  const now = 1_700_000_000_000;
  const rows = claimRows([{ escrow: "e1", amount: 30, state: "waiting", tipped_at: 1_699_000_000 }, { escrow: "e2", amount: 7, state: "waiting", tipped_at: now / 1000 + 3600 }], {
    attempts: [{ escrow: "e1", amount: 30, claimed: 30, address: "ab12" }, { escrow: "e2", amount: 7, claimed: 7, address: "cd34" }],
  });
  const view = { step: "claimed", handle: "alice", id: "1", rows };
  const sent = new Date(1_699_000_000_000).toISOString();
  assert.deepEqual(arrivingTipRows(view, [], now).map((r) => r.arrivingTip), [{ handle: "alice", escrow: "e1", sent }, { handle: "alice", escrow: "e2" }]);
  const kept = { id: "incoming-1d", direction: "INCOMING", status: "PRECONFIRMED", amount: 30, counterparty: "AB12", created: null };
  assert.deepEqual(markArrivingTips([kept], view, now)[0].receivedTip, { handle: "alice", claimed: true, sent });
});
