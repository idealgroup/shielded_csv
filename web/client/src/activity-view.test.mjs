import assert from "node:assert/strict";
import test from "node:test";
import { ACTIVITY_CHIPS, activityRowTypes, activityTabLabel, activityChips, activityFilterValue, activityKind, activityMatches, activityTyped, faucetAskState, pendingGroup, pendingRows, sendingLabel, waitingOnYou } from "./activity-view.js";

const alice = { id: 1, name: "Alice", card: "alice-card" };
// The contact a transfer is named for, as the App's `contactOfTransfer`.
const contactOf = (tx) => (tx.payee === alice.id || tx.counterparty === "alice-address" ? alice : undefined);

const sent = (fields = {}) => ({ id: "s", direction: "OUTGOING", status: "COMPLETED", amount: 3, counterparty: "someone", ...fields });
const received = (fields = {}) => ({ id: "r", direction: "INCOMING", status: "COMPLETED", amount: 4, counterparty: "mine", ...fields });

test("each row is in one segment: requests, received or sent", () => {
  assert.equal(activityKind({ asked: {} }), "requests");
  assert.equal(activityKind({ contactRequest: {} }), "requests");
  assert.equal(activityKind({ introduced: {} }), "requests");
  // A request closed unpaid is All's alone.
  for (const state of ["open", "declined", "cancelled", "dismissed"]) {
    for (const kind of ["sent", "received"]) assert.equal(activityKind({ contactRequest: { kind, state } }), "requests", `${kind} ${state}`);
  }
  assert.equal(activityKind(received()), "received");
  assert.equal(activityKind(sent()), "sent");
  assert.equal(activityKind({ failedIncoming: true }), "received");
  assert.equal(activityKind({ id: "arriving-tip:e1", amount: 5, arrivingTip: { handle: "bob", escrow: "e1" } }), "received");
  assert.equal(activityKind({ direction: "OUTGOING", status: "GIFT", gift: {} }), "sent");
  assert.equal(activityKind({ direction: "OUTGOING", status: "QUEUED", queued: {} }), "sent");
});

test("a paid request is listed with the payments: Sent for one this wallet paid, Received for one it asked", () => {
  assert.equal(activityKind({ contactRequest: { kind: "received", state: "paid" } }), "sent");
  assert.equal(activityKind({ contactRequest: { kind: "sent", state: "paid" } }), "received");
  assert.equal(activityKind({ introducedPaid: { hash: "h" } }), "sent");
  // Closed, none waits on anyone.
  assert.equal(pendingGroup({ contactRequest: { kind: "received", state: "paid" } }), null);
  assert.equal(pendingGroup({ contactRequest: { kind: "sent", state: "paid" } }), null);
  assert.equal(pendingGroup({ introducedPaid: { hash: "h" } }), null);
});

test("each sent row lands under its type chips", () => {
  const rows = [
    [sent({ payee: alice.id }), ["contacts"]],
    [sent({ payAgainTo: alice.id }), ["contacts"]],
    [sent({ paidRequest: { name: "Alice", kind: "received" } }), ["contacts", "requests"]],
    // A contact's request paid whose payment names nobody (two contacts sent it).
    [sent({ paidRequest: { name: null, kind: "received" } }), ["contacts", "requests"]],
    // A payment of a request an introduction carried.
    [sent({ paidIntroduced: true }), ["requests"]],
    [{ direction: "OUTGOING", status: "QUEUED", queued: { address: alice.card }, queuedTo: "Alice" }, ["contacts"]],
    [{ direction: "OUTGOING", status: "QUEUED", queued: { address: "scsv:somewhere" } }, ["other"]],
    [{ direction: "OUTGOING", status: "GIFT", gift: { address: "g" } }, ["gifts"]],
    [sent({ tip: { handle: "bob" } }), ["tips"]],
    [sent({ tip: { handle: "bob", status: "waiting" }, payee: alice.id }), ["tips"]],
    [sent({ withdrawal: { address: "bc1q" }, payee: alice.id }), ["other"]],
    [sent({ lightning: { state: "paid" } }), ["other"]],
    [sent(), ["other"]],
    [sent({ counterparty: null, payee: undefined }), ["other"]],
  ];
  for (const [row, types] of rows) assert.deepEqual(activityRowTypes(row, contactOf), types, JSON.stringify(row));
});

test("each received row lands under its type chips", () => {
  const rows = [
    [received({ counterparty: "alice-address" }), ["contacts"]],
    [received({ paidRequest: { name: "Alice", kind: "sent" } }), ["contacts", "requests"]],
    [received({ giftClaimed: true }), ["gifts"]],
    [received({ giftReturned: true }), ["gifts"]],
    [received({ receivedTip: { handle: "me", claimed: false } }), ["tips"]],
    [received({ receivedTip: { handle: null, claimed: true } }), ["tips"]],
    [{ id: "arriving-tip:e1", amount: 5, arrivingTip: { handle: "me", escrow: "e1" } }, ["tips"]],
    // A payment to the wallet's own payment link paid a request of its own.
    [received({ ownRequest: { request: "r" } }), ["requests"]],
    // Faucet coins.
    [received(), ["other"]],
    [{ ...received(), status: "PRECONFIRMED" }, ["other"]],
  ];
  for (const [row, types] of rows) assert.deepEqual(activityRowTypes(row, contactOf), types, JSON.stringify(row));
  // Every chip a row can land under is one of the chips offered.
  const values = new Set(ACTIVITY_CHIPS.map((c) => c.value));
  for (const [row] of rows) for (const type of activityRowTypes(row, contactOf)) assert.ok(values.has(type));
});

test("request rows land under Requests, a contact's under Contacts too; a faucet ask under Other", () => {
  for (const state of ["open", "paid", "declined"]) {
    assert.deepEqual(activityRowTypes({ contactRequest: { kind: "received", state } }, contactOf), ["contacts", "requests"]);
    assert.deepEqual(activityRowTypes({ contactRequest: { kind: "sent", state } }, contactOf), ["contacts", "requests"]);
  }
  assert.deepEqual(activityRowTypes({ asked: { request: "r" } }, contactOf), ["requests"]);
  assert.deepEqual(activityRowTypes({ asked: { faucet: true } }, contactOf), ["other"]);
  assert.deepEqual(activityRowTypes({ introduced: { request: {} } }, contactOf), ["requests"]);
  assert.deepEqual(activityRowTypes({ introducedPaid: { hash: "h" } }, contactOf), ["requests"]);
});

test("a row counts under each of its types: a paid contact's request and its payment under Contacts and Requests alike", () => {
  const request = { contactRequest: { kind: "received", state: "paid" } };
  const payment = sent({ paidRequest: { name: "Alice", kind: "received" } });
  const plain = sent({ payee: alice.id });
  const rows = [request, payment, plain, sent()];
  const shown = (types) => rows.filter((row) => activityTyped(row, types, contactOf));
  assert.deepEqual(shown(["requests"]), [request, payment]);
  assert.deepEqual(shown(["contacts"]), [request, payment, plain]);
  assert.deepEqual(shown(["contacts", "requests"]), [request, payment, plain], "a row of both is listed once");
  assert.deepEqual(shown([]), rows, "none chosen lists every row");
});

test("Requests lists paid requests and their payments under Sent and Received, and open requests under Pending", () => {
  const paidHere = { contactRequest: { kind: "received", state: "paid" } };
  const introducedPaid = { introducedPaid: { hash: "h" } };
  const paidThere = { contactRequest: { kind: "sent", state: "paid" } };
  const openHere = { contactRequest: { kind: "received", state: "open" } };
  const declined = { contactRequest: { kind: "received", state: "dismissed" } };
  const introduced = { introduced: { request: {} } };
  const paying = sent({ paidIntroduced: true });
  const paidIn = received({ paidRequest: { name: "Alice", kind: "sent" } });
  const rows = [paidHere, introducedPaid, paidThere, openHere, declined, introduced, paying, paidIn, sent(), received()];
  const listed = (segment) => rows.filter((row) => (segment === "pending" ? pendingGroup(row) !== null : activityKind(row) === segment) && activityTyped(row, ["requests"], contactOf));
  assert.deepEqual(listed("sent"), [paidHere, introducedPaid, paying]);
  assert.deepEqual(listed("received"), [paidThere, paidIn]);
  assert.deepEqual(listed("pending"), [openHere, introduced]);
  for (const segment of ["sent", "received", "pending"]) assert.ok(activityChips(rows, segment, contactOf).some((c) => c.value === "requests"), segment);
  // A request declined is under no segment but All.
  assert.equal(activityKind(declined), "requests");
});

test("Sent, Received and Pending offer every type, with rows of it or none; All offers none", () => {
  const every = ["all", "contacts", "requests", "gifts", "tips", "other"];
  const rows = [sent({ payee: alice.id }), sent({ tip: { handle: "bob" } }), received(), { asked: {} }];
  for (const segment of ["sent", "received", "pending"]) {
    assert.deepEqual(activityChips(rows, segment, contactOf).map((c) => c.value), every, segment);
    assert.deepEqual(activityChips([], segment, contactOf).map((c) => c.value), every, `${segment}, with no rows`);
  }
  assert.deepEqual(activityChips([], "received", contactOf, ["tips"]).map((c) => c.value), every, "a kept chip changes nothing");
  assert.deepEqual(activityChips(rows, "all", contactOf), []);
  assert.deepEqual(activityChips(rows, "requests", contactOf), []);
  assert.equal(activityChips(rows, "sent", contactOf).find((c) => c.value === "tips").label, "X tips");
});

test("search matches the label, names, handles and memo anywhere, case aside", () => {
  const fields = { texts: ["Paid Alice", "Alice", "@Bob_X", "Lunch money"], amount: 1500, addresses: ["abcdef0123"] };
  for (const query of ["paid", "ALICE", "lice", "@bob_x", "bob", "lunch", "  money  "]) assert.ok(activityMatches(fields, query), query);
  for (const query of ["carol", "@alice", "dinner"]) assert.ok(!activityMatches(fields, query), query);
  assert.ok(activityMatches({ texts: [null, undefined, "x"] }, "x"), "missing texts are skipped");
});

test("search matches an amount by its leading digits, separators aside", () => {
  const fields = { texts: [], amount: 12500, addresses: [] };
  for (const query of ["12500", "125", "1", "12,500", "12 500", "12.500", "12’500"]) assert.ok(activityMatches(fields, query), query);
  for (const query of ["2500", "500", "125001", "1,3"]) assert.ok(!activityMatches(fields, query), query);
  assert.ok(!activityMatches({ texts: [], amount: null }, "0"), "no amount, no match");
  assert.ok(activityMatches({ texts: [], amount: "7" }, "7"), "an amount kept as a string");
});

test("search matches an address from its start only", () => {
  const fields = { texts: [], amount: null, addresses: ["BC1QXYZ", null, "f00d"] };
  assert.ok(activityMatches(fields, "bc1q"));
  assert.ok(activityMatches(fields, "F00"));
  assert.ok(!activityMatches(fields, "xyz"), "not from the middle");
});

test("an empty search matches every row", () => {
  assert.ok(activityMatches({ texts: [] }, ""));
  assert.ok(activityMatches({ texts: [] }, "   "));
  assert.ok(activityMatches({}, undefined));
});

test("Requests, which Pending replaced, reads as Pending; an unknown segment as All", () => {
  assert.equal(activityFilterValue("requests"), "pending");
  for (const value of ["all", "sent", "received", "pending"]) assert.equal(activityFilterValue(value), value);
  for (const value of [null, undefined, "", "gifts", "Requests"]) assert.equal(activityFilterValue(value), "all");
});

test("a payment still being sent reads Sending, to whom where known", () => {
  assert.equal(sendingLabel("Alice"), "Sending to Alice");
  assert.equal(sendingLabel("1234567890…0987654321"), "Sending to 1234567890…0987654321");
  assert.equal(sendingLabel(""), "Sending");
  assert.equal(sendingLabel(undefined), "Sending");
});

// One row of each kind, and the group Pending lists it in.
const gift = (fields = {}) => ({ direction: "OUTGOING", status: "GIFT", gift: { address: "g", status: "ready" }, giftHere: true, giftFunded: true, giftRefused: false, canTakeBack: true, giftGiving: false, giftTakingBack: false, ...fields });
const status = { "paid-link": { status: "paid" }, "open-link": { status: "open" }, "part-link": { status: "partly_paid", received: "2" } };
// A browser that can submit faucet asks, one submission under way.
const context = { requestStatus: status, faucet: { coordinationAvailable: true, welcomeAvailable: true, busy: true } };
const withdrawal = (state, fields = {}) => ({ direction: "OUTGOING", status: "COMPLETED", withdrawal: { state, address: "bc1q" }, ...fields });
const lightning = (state, fields = {}) => ({ direction: "OUTGOING", status: "COMPLETED", lightning: { state }, ...fields });
const cases = [
  ["a queued payment", { direction: "OUTGOING", status: "QUEUED", queued: { address: "a" } }, "you"],
  ["a request an introduction carried", { introduced: { introduction: {}, request: {} } }, "you"],
  ["a contact's open request", { contactRequest: { kind: "received", state: "open" } }, "you"],
  ["a contact's request declined here", { contactRequest: { kind: "received", state: "dismissed" } }, null],
  ["a contact's request they took back", { contactRequest: { kind: "received", state: "cancelled" } }, null],
  ["a contact's request paid", { contactRequest: { kind: "received", state: "paid" } }, null],
  ["a failed faucet ask", { asked: { faucet: true, state: "failed" } }, "you"],
  ["an interrupted faucet ask", { asked: { faucet: true, state: "interrupted" } }, "you"],
  ["a faucet ask under way", { asked: { faucet: true, state: "asked" } }, "others"],
  ["a queued faucet ask", { asked: { faucet: true, state: "queued" } }, "others"],
  ["a faucet ask in recovery", { asked: { faucet: true, state: "recovering" } }, "others"],
  ["an open request to a contact", { contactRequest: { kind: "sent", state: "open" } }, "others"],
  ["a request to a contact they declined", { contactRequest: { kind: "sent", state: "declined" } }, null],
  ["a request to a contact cancelled here", { contactRequest: { kind: "sent", state: "cancelled" } }, null],
  ["an open payment link", { asked: { request: "open-link" } }, "others"],
  ["a payment link part paid", { asked: { request: "part-link" } }, "others"],
  ["a payment link not read yet", { asked: { request: "unread-link" } }, "others"],
  ["a paid payment link", { asked: { request: "paid-link" } }, null],
  ["a gift link not claimed", gift(), "others"],
  ["a gift link whose payment is still being sent", gift({ giftFunded: false, canTakeBack: false, giftGiving: true }), "others"],
  ["a gift being taken back", gift({ giftTakingBack: true }), "others"],
  ["a gift claimed", gift({ gift: { address: "g", status: "claimed" }, canTakeBack: false }), null],
  ["a gift from another network", gift({ giftHere: false, canTakeBack: false }), null],
  ["a gift the wallet never paid", gift({ giftFunded: false, canTakeBack: false, giftRefused: true }), null],
  ["a gift whose payment is unknown here", gift({ giftFunded: false, canTakeBack: false }), null],
  ["a tip on its way to the tip service", { direction: "OUTGOING", status: "PENDING", tip: { handle: "bob", status: "landing" } }, "others"],
  ["a tip waiting for its claim", { direction: "OUTGOING", status: "COMPLETED", tip: { handle: "bob", status: "waiting" } }, "others"],
  ["a tip claimed", { direction: "OUTGOING", status: "COMPLETED", tip: { handle: "bob", status: "spent" } }, null],
  ["a tip refunded", { direction: "OUTGOING", status: "COMPLETED", tip: { handle: "bob", status: "refunded" } }, null],
  ["a direct tip", { direction: "OUTGOING", status: "COMPLETED", tip: { handle: "bob" } }, null],
  ["a payment preconfirmed, not in the balance", { direction: "INCOMING", status: "PRECONFIRMED" }, "others"],
  ["a payment received", { direction: "INCOMING", status: "COMPLETED" }, null],
  ["an incoming payment that failed", { failedIncoming: true }, "others"],
  ["a claimed tip whose payout is on its way", { amount: 5, arrivingTip: { handle: "bob", escrow: "e1" } }, "others"],
  ["a payment still being sent", { direction: "OUTGOING", status: "PENDING" }, "others"],
  ["a payment sent", { direction: "OUTGOING", status: "COMPLETED" }, null],
  ["a withdrawal still being sent", withdrawal("unclaimed", { status: "PENDING" }), "others"],
  ["a withdrawal landed, its payout asked for", withdrawal("unclaimed"), "others"],
  ["a withdrawal waiting for its payout", withdrawal("acknowledged"), "others"],
  ["a withdrawal expired, asked for again", withdrawal("expired"), "others"],
  ["a withdrawal rejected, asked for again", withdrawal("rejected"), "others"],
  ["a withdrawal waiting for a post", withdrawal("unclaimed", { withdrawal: { state: "unclaimed", needsToken: true } }), "you"],
  ["a withdrawal paid out", withdrawal("payout_recorded"), null],
  ["a Lightning payment still being sent", lightning("recorded", { status: "PENDING" }), "others"],
  ["a Lightning payment landed, not paid yet", lightning("recorded"), "others"],
  ["a Lightning payment being paid", lightning("sending"), "others"],
  ["a Lightning payment failed, its coins coming back", lightning("refunding"), "others"],
  ["a Lightning payment paid", lightning("paid"), null],
  ["a Lightning payment refunded", lightning("refunded"), null],
  ["a Lightning payment whose coin was lost", lightning("lost"), null],
  ["a Lightning payment whose coins the service held", lightning("kept"), null],
];

test("each row is pending on you, on others, or settled", () => {
  for (const [what, row, group] of cases) assert.equal(pendingGroup(row, context), group, what);
});

test("Pending lists what waits on you first, then on others, each in Activity's order, and the badge counts the first", () => {
  const rows = cases.map(([what, row]) => ({ ...row, what }));
  const { you, others } = pendingRows(rows, context);
  assert.deepEqual(you.map((r) => r.what), cases.filter(([, , g]) => g === "you").map(([what]) => what));
  assert.deepEqual(others.map((r) => r.what), cases.filter(([, , g]) => g === "others").map(([what]) => what));
  assert.equal(waitingOnYou(rows, context), you.length);
  assert.equal(waitingOnYou([], {}), 0);
  assert.equal(waitingOnYou([{ direction: "INCOMING", status: "COMPLETED" }]), 0, "no context needed");
});

test("a faucet ask waits on you exactly while its row offers Retry or Ask again as its next step", () => {
  const can = { coordinationAvailable: true, welcomeAvailable: true, busy: false };
  const asks = [
    ["failed", { state: "failed" }, can, "you", "Retry"],
    ["failed, where this browser cannot submit", { state: "failed" }, { ...can, coordinationAvailable: false }, null, null],
    ["failed, the faucet closed to new asks", { state: "failed", unavailable: true }, { ...can, welcomeAvailable: false }, null, null],
    ["failed, the faucet open again", { state: "failed", unavailable: true }, can, "you", "Retry"],
    ["interrupted", { state: "interrupted" }, can, "you", "Retry"],
    ["interrupted, where this browser cannot submit", { state: "interrupted" }, { ...can, coordinationAvailable: false }, "others", null],
    // Asked, and no submission under way in any tab: its row reads Check request.
    ["asked, idle", { state: "asked" }, can, "you", "Retry"],
    // Its sign-in left unfinished: Sign-in not finished, Ask again.
    ["asked at a sign-in, idle", { state: "asked", provider: "github" }, can, "you", "Ask again"],
    ["asked, a submission under way", { state: "asked" }, { ...can, busy: true }, "others", null],
    ["asked, where this browser cannot submit", { state: "asked" }, { ...can, coordinationAvailable: false }, "others", null],
    // Retry is offered, should the payment not come, but the faucet has it.
    ["queued", { state: "queued" }, can, "others", "Retry"],
    ["in recovery", { state: "recovering" }, can, "others", "Retry"],
  ];
  for (const [what, ask, faucet, group, action] of asks) {
    const row = { asked: { faucet: true, ...ask } };
    assert.equal(pendingGroup(row, { faucet }), group, what);
    const state = faucetAskState(row.asked, faucet);
    assert.equal(state.retryable ? (state.restart ? "Ask again" : "Retry") : null, action, `${what}: its row's action`);
    assert.equal(waitingOnYou([row], { faucet }), group === "you" ? 1 : 0, `${what}: the badge`);
  }
  assert.equal(pendingGroup({ asked: { faucet: true, state: "failed" } }), null, "with nothing known of this browser, nothing is offered");
});

test("Pending's tab names what waits on you while anything does; no other tab does", () => {
  const pending = { value: "pending", label: "Pending" };
  assert.equal(activityTabLabel(pending, 2), "Pending, 2 waiting on you");
  assert.equal(activityTabLabel(pending, 0), "Pending");
  assert.equal(activityTabLabel({ value: "sent", label: "Sent" }, 2), "Sent");
});
