import assert from "node:assert/strict";
import test from "node:test";
import { ACTIVITY_CHIPS, activityChip, activityChips, activityKind, activityMatches } from "./activity-view.js";

const alice = { id: 1, name: "Alice", card: "alice-card" };
// The contact a transfer is named for, as the App's `contactOfTransfer`.
const contactOf = (tx) => (tx.payee === alice.id || tx.counterparty === "alice-address" ? alice : undefined);

const sent = (fields = {}) => ({ id: "s", direction: "OUTGOING", status: "COMPLETED", amount: 3, counterparty: "someone", ...fields });
const received = (fields = {}) => ({ id: "r", direction: "INCOMING", status: "COMPLETED", amount: 4, counterparty: "mine", ...fields });

test("each row is in one segment: requests, received or sent", () => {
  assert.equal(activityKind({ asked: {} }), "requests");
  assert.equal(activityKind({ contactRequest: {} }), "requests");
  assert.equal(activityKind({ introduced: {} }), "requests");
  assert.equal(activityKind(received()), "received");
  assert.equal(activityKind(sent()), "sent");
  assert.equal(activityKind({ direction: "OUTGOING", status: "GIFT", gift: {} }), "sent");
  assert.equal(activityKind({ direction: "OUTGOING", status: "QUEUED", queued: {} }), "sent");
});

test("each sent row lands under exactly one type chip", () => {
  const rows = [
    [sent({ payee: alice.id }), "contacts"],
    [sent({ payAgainTo: alice.id }), "contacts"],
    [sent({ paidRequest: { name: "Alice", kind: "received" } }), "contacts"],
    // A contact's request paid whose payment names nobody (two contacts sent it).
    [sent({ paidRequest: { name: null, kind: "received" } }), "contacts"],
    [{ direction: "OUTGOING", status: "QUEUED", queued: { address: alice.card }, queuedTo: "Alice" }, "contacts"],
    [{ direction: "OUTGOING", status: "QUEUED", queued: { address: "scsv:somewhere" } }, "other"],
    [{ direction: "OUTGOING", status: "GIFT", gift: { address: "g" } }, "gifts"],
    [sent({ tip: { handle: "bob" } }), "tips"],
    [sent({ tip: { handle: "bob", status: "waiting" }, payee: alice.id }), "tips"],
    [sent({ withdrawal: { address: "bc1q" }, payee: alice.id }), "other"],
    [sent({ lightning: { state: "paid" } }), "other"],
    [sent(), "other"],
    [sent({ counterparty: null, payee: undefined }), "other"],
  ];
  for (const [row, chip] of rows) assert.equal(activityChip(row, contactOf), chip, JSON.stringify(row));
});

test("each received row lands under exactly one type chip", () => {
  const rows = [
    [received({ counterparty: "alice-address" }), "contacts"],
    [received({ paidRequest: { name: "Alice", kind: "sent" } }), "contacts"],
    [received({ giftClaimed: true }), "gifts"],
    [received({ giftReturned: true }), "gifts"],
    [received({ receivedTip: { handle: "me", claimed: false } }), "tips"],
    [received({ receivedTip: { handle: null, claimed: true } }), "tips"],
    // Faucet coins and a payment to the wallet's own payment link.
    [received({ ownRequest: { request: "r" } }), "other"],
    [received(), "other"],
    [{ ...received(), status: "PRECONFIRMED" }, "other"],
  ];
  for (const [row, chip] of rows) assert.equal(activityChip(row, contactOf), chip, JSON.stringify(row));
  // Every chip a row can land under is one of the chips offered.
  const values = new Set(ACTIVITY_CHIPS.map((c) => c.value));
  for (const [row] of rows) assert.ok(values.has(activityChip(row, contactOf)));
});

test("request rows land under a chip too: a contact's under Contacts, the rest under Other", () => {
  assert.equal(activityChip({ contactRequest: { kind: "received" } }, contactOf), "contacts");
  assert.equal(activityChip({ asked: { request: "r" } }, contactOf), "other");
  assert.equal(activityChip({ asked: { faucet: true } }, contactOf), "other");
  assert.equal(activityChip({ introduced: { request: {} } }, contactOf), "other");
});

test("only Sent and Received offer chips, and only those with rows there", () => {
  const rows = [sent({ payee: alice.id }), sent({ tip: { handle: "bob" } }), received(), { asked: {} }];
  assert.deepEqual(activityChips(rows, "sent", contactOf).map((c) => c.value), ["all", "contacts", "tips"]);
  assert.deepEqual(activityChips(rows, "received", contactOf).map((c) => c.value), ["all", "other"]);
  assert.deepEqual(activityChips(rows, "all", contactOf), []);
  assert.deepEqual(activityChips(rows, "requests", contactOf), []);
  assert.deepEqual(activityChips([], "sent", contactOf).map((c) => c.value), ["all"]);
  assert.deepEqual(activityChips([], "received", contactOf, ["tips"]).map((c) => c.value), ["all", "tips"], "a kept chip is offered with no rows");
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
