import assert from "node:assert/strict";
import test from "node:test";
import { contactRequestRows, paidIntroducedRows, requestMeta, requestTitle } from "./contact-requests.js";

const sent = (hash, state, extra = {}) => ({
  contact: 1, contact_name: "Alice", request: `request-${hash}`, hash, address: `address-${hash}`,
  amount: 500, memo: "Rent", created: 1000, state, changed_at: 1000, ...extra,
});
const received = (hash, state, extra = {}) => ({
  id: `${hash}-${extra.contact ?? 1}`, contact: 1, contact_name: "Alice", hash, amount: 700, memo: "Pizza", received: 2000, state, changed_at: 2000, ...extra,
});
const rows = (input) => contactRequestRows(input).rows;

test("a sent request reads You asked <Name> and shows how it ended", () => {
  const [open, paid, declined, cancelled] = ["open", "paid", "declined", "cancelled"].map((state) => rows({ sent: [sent(state, state)] })[0]);
  assert.equal(requestTitle(open), "You asked Alice");
  assert.deepEqual([open.label, open.muted], ["Open", false]);
  assert.equal(requestTitle(paid), "You asked Alice", "its payment's row says who paid");
  assert.deepEqual([paid.label, paid.muted], ["Paid", false]);
  assert.equal(requestTitle(declined), "Alice deleted your request");
  assert.deepEqual([declined.label, declined.muted], ["Deleted", true]);
  assert.equal(requestTitle(cancelled), "You asked Alice");
  assert.equal(requestMeta(declined), "Never paid · Rent");
  assert.deepEqual([cancelled.label, cancelled.muted], ["Cancelled", true]);
  assert.equal(requestMeta(cancelled), "Never paid · Rent");
  assert.equal(requestMeta(open), "Rent");
});

test("a received request reads <Name> requests and shows how it ended", () => {
  const [open, paid, dismissed, cancelled] = ["open", "paid", "dismissed", "cancelled"].map((state) => rows({ received: [received(state, state)] })[0]);
  assert.equal(requestTitle(open), "Alice requests");
  assert.deepEqual([open.label, open.muted, paid.label, paid.muted], ["Open", false, "Paid", false]);
  assert.deepEqual([dismissed.label, dismissed.muted], ["Declined", true]);
  assert.equal(requestMeta(dismissed), "Never paid · Pizza");
  assert.equal(requestTitle(dismissed), "Alice requests");
  assert.equal(requestTitle(cancelled), "Alice deleted their request");
  assert.deepEqual([cancelled.label, cancelled.muted], ["Deleted", true]);
  assert.equal(requestMeta(cancelled), "Never paid · Pizza");
});

test("rows are newest first and an open received request takes its request to pay from the listing", () => {
  const result = rows({
    sent: [sent("a", "open")],
    received: [received("b", "open")],
    requested: [{ id: "b-1", hash: "b", request: "pay-b", fromName: "Alice", paid: false }],
  });
  assert.deepEqual(result.map((r) => r.id), ["from-b-1", "to-a"]);
  assert.equal(result[0].request, "pay-b");
});

test("a listed request the wallet has no record of yet shows as open, whatever was paid to its mailbox", () => {
  const listed = (hash, paid) => ({ id: `${hash}-1`, hash, request: `pay-${hash}`, from: 1, fromName: "Alice", amount: 3, memo: "", created: "2026-01-01T00:00:00.000Z", paid });
  const result = rows({ requested: [listed("x", false), listed("y", true)] });
  assert.deepEqual(result.map((r) => [r.id, r.state]).sort(), [["from-x-1", "open"], ["from-y-1", "open"]]);
});

test("a contact's new request to a mailbox paid before stays open and payable, apart from that payment", () => {
  // Alice asks again on the card this wallet paid: its listing says a
  // payment went to that mailbox, and the record says the request is open.
  const earlier = { id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-card", recipientMailbox: "mailbox-card", payee: 1 };
  const listing = { id: "z-1", hash: "z", request: "pay-z", from: 1, fromName: "Alice", amount: 700, memo: "Again", paid: true };
  const result = contactRequestRows({ received: [received("z", "open", { mailbox: "mailbox-card", memo: "Again" })], requested: [listing], transfers: [earlier] });
  assert.deepEqual(result.rows.map((r) => [r.id, r.state, r.label, r.request]), [["from-z-1", "open", "Open", "pay-z"]]);
  assert.deepEqual(result.paid, {}, "its message is not the earlier payment's");
  // Once paid, its record says so and labels the payment to that mailbox.
  const settled = contactRequestRows({ received: [received("z", "paid", { mailbox: "mailbox-card", memo: "Again" })], transfers: [earlier] });
  assert.deepEqual(settled.paid, { 9: { name: "Alice", memo: "Again", kind: "received" } });
});

test("one request two contacts sent is a row each, keyed by the wallet's id for who asked", () => {
  const carol = { contact: 2, contact_name: "Carol" };
  const listing = (contact, fromName) => ({ id: `h-${contact}`, hash: "h", request: "pay-h", from: contact, fromName, amount: 700, memo: "Pizza", paid: false });
  const result = rows({
    received: [received("h", "open"), received("h", "open", carol)],
    requested: [listing(2, "Carol"), listing(1, "Alice")],
  });
  assert.deepEqual(result.map((r) => [r.id, r.contact, r.name, r.request, r.state]).sort(), [
    ["from-h-1", 1, "Alice", "pay-h", "open"],
    ["from-h-2", 2, "Carol", "pay-h", "open"],
  ]);
  // Carol takes hers back: Alice's stays open and payable.
  const after = rows({
    received: [received("h", "open"), received("h", "cancelled", carol)],
    requested: [listing(1, "Alice")],
  });
  assert.deepEqual(after.map((r) => [r.id, r.state, r.request]).sort(), [
    ["from-h-1", "open", "pay-h"],
    ["from-h-2", "cancelled", null],
  ]);
});

test("a paid sent request keeps its row beside the payment to its address, which it labels and names", () => {
  const payment = { id: "7", direction: "INCOMING", status: "COMPLETED", counterparty: "address-p" };
  const result = contactRequestRows({ sent: [sent("p", "paid")], transfers: [payment] });
  assert.deepEqual(result.rows.map((r) => [r.id, r.label, r.payment]), [["to-p", "Paid", "7"]]);
  assert.deepEqual(result.paid, { 7: { name: "Alice", memo: "Rent", kind: "sent" } });
  // Without the payment on hand the request still reads Paid, naming none.
  assert.deepEqual(rows({ sent: [sent("p", "paid")], transfers: [] }).map((r) => [r.label, r.payment]), [["Paid", null]]);
  // Another address, an outgoing payment, or a preconfirmed one answers nothing.
  for (const other of [{ ...payment, counterparty: "other" }, { ...payment, direction: "OUTGOING" }, { ...payment, status: "PRECONFIRMED" }]) {
    assert.deepEqual(rows({ sent: [sent("p", "paid")], transfers: [other] }).map((r) => r.payment), [null]);
  }
});

test("only a request that ended unpaid can be hidden, by its row's marker", () => {
  const input = {
    sent: [sent("d", "declined"), sent("c", "cancelled"), sent("o", "open"), sent("p", "paid")],
    received: [received("m", "dismissed"), received("n", "cancelled"), received("q", "open")],
    hidden: ["d", "c", "o", "p", "m-1", "n-1", "q-1"],
  };
  assert.deepEqual(rows(input).map((r) => r.hash).sort(), ["o", "p", "q"]);
  const all = rows({ ...input, hidden: [] });
  assert.equal(all.length, 7);
  // A sent request's marker is its hash, a received one's the wallet's id.
  assert.deepEqual(all.map((r) => r.marker).sort(), ["c", "d", "m-1", "n-1", "o", "p", "q-1"]);
  // A received request's hash, as markers named it before, still hides it.
  assert.deepEqual(rows({ ...input, hidden: ["m", "n"] }).map((r) => r.hash).sort(), ["c", "d", "o", "p", "q"]);
});

test("removing one contact's row of a request two contacts sent leaves the other's", () => {
  const carol = { contact: 2, contact_name: "Carol" };
  const settled = [received("h", "dismissed"), received("h", "dismissed", carol)];
  const [alices] = rows({ received: settled }).filter((r) => r.contact === 1);
  assert.equal(alices.marker, "h-1");
  const left = rows({ received: settled, hidden: [alices.marker] });
  assert.deepEqual(left.map((r) => [r.id, r.name]), [["from-h-2", "Carol"]]);
});

test("a payment that paid two contacts' requests names neither", () => {
  // The wallet records it went to nobody: either could have passed it on.
  const payment = { id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-h", recipientMailbox: "mailbox-h", payee: null };
  const paidBy = (extra) => received("h", "paid", { mailbox: "mailbox-h", ...extra });
  const carol = { contact: 2, contact_name: "Carol" };
  // In either order: the last record does not name the payment.
  for (const records of [[paidBy({}), paidBy(carol)], [paidBy(carol), paidBy({})]]) {
    const result = contactRequestRows({ received: records, transfers: [payment] });
    assert.deepEqual(result.rows.map((r) => [r.contact, r.label, r.payment]).sort(), [[1, "Paid", "9"], [2, "Paid", "9"]]);
    assert.deepEqual(result.paid, { 9: { name: null, memo: "Pizza", kind: "received" } });
  }
});

test("records of two requests paid to one mailbox keep their rows and messages, as does one of two payments there", () => {
  const payment = (id) => ({ id, direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-h", recipientMailbox: "mailbox-h", payee: 1 });
  const rent = received("h", "paid", { mailbox: "mailbox-h", memo: "Rent" });
  const tip = received("g", "paid", { mailbox: "mailbox-h", memo: "Tip" });
  // Two of Alice's requests paid to one mailbox: nothing says which payment
  // paid which, so each keeps its own row and message.
  const two = contactRequestRows({ received: [rent, tip], transfers: [payment("9")] });
  assert.deepEqual(two.paid, {});
  assert.deepEqual(two.rows.map((r) => [r.hash, r.label, r.memo, r.payment]).sort(), [["g", "Paid", "Tip", null], ["h", "Paid", "Rent", null]]);
  // One request and two payments to its mailbox: either could be its.
  const twice = contactRequestRows({ received: [rent], transfers: [payment("9"), payment("8")] });
  assert.deepEqual(twice.paid, {});
  assert.deepEqual(twice.rows.map((r) => [r.hash, r.memo]), [["h", "Rent"]]);
  // One request and one payment there: the payment is labelled with it.
  assert.deepEqual(contactRequestRows({ received: [rent], transfers: [payment("9")] }).paid, { 9: { name: "Alice", memo: "Rent", kind: "received" } });
});

test("a request's payment is told apart over the wallet's whole history, not the transfers shown", () => {
  const later = { id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-h", recipientMailbox: "mailbox-h", payee: 1 };
  const rent = received("h", "paid", { mailbox: "mailbox-h", memo: "Rent" });
  // The payment of Rent has left the transfers shown; a later one to its
  // mailbox, the only one shown, is not taken for it.
  const aged = contactRequestRows({ received: [rent], transfers: [later], mailboxPayments: { "mailbox-h": 2 } });
  assert.deepEqual(aged.paid, {});
  assert.deepEqual(aged.rows.map((r) => [r.hash, r.label, r.memo]), [["h", "Paid", "Rent"]]);
  // The only payment there in the whole history is its.
  assert.deepEqual(contactRequestRows({ received: [rent], transfers: [later], mailboxPayments: { "mailbox-h": 1 } }).paid, { 9: { name: "Alice", memo: "Rent", kind: "received" } });
});

test("a payment of a request names its contact only where the wallet recorded the payment went to them", () => {
  const payment = (payee) => ({ id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-h", recipientMailbox: "mailbox-h", payee });
  const paidBy = (extra) => received("h", "paid", { mailbox: "mailbox-h", ...extra });
  const carol = { contact: 2, contact_name: "Carol" };
  // Contested when it was paid, it went to nobody the wallet could tell,
  // also once the other contact's record has left the wallet's history.
  const unnamed = { 9: { name: null, memo: "Pizza", kind: "received" } };
  assert.deepEqual(contactRequestRows({ received: [paidBy({ contested: true }), paidBy({ ...carol, contested: true })], transfers: [payment(null)] }).paid, unnamed);
  assert.deepEqual(contactRequestRows({ received: [paidBy({ ...carol, contested: true })], transfers: [payment(null)] }).paid, unnamed);
  // Paid as Alice's alone, it names her, also once Carol sends a request to
  // that mailbox, which marks the records there contested.
  const named = { 9: { name: "Alice", memo: "Pizza", kind: "received" } };
  assert.deepEqual(contactRequestRows({ received: [paidBy({})], transfers: [payment(1)] }).paid, named);
  const forwarded = received("g", "open", { ...carol, mailbox: "mailbox-h", contested: true });
  assert.deepEqual(contactRequestRows({ received: [paidBy({ contested: true }), forwarded], transfers: [payment(1)] }).paid, named);
  // Recorded for another contact (whose card Alice passed on), it names
  // neither.
  assert.equal(contactRequestRows({ received: [paidBy({})], transfers: [payment(3)] }).paid[9].name, null);
});

test("a removed contact's request is kept from Someone, with nothing to pay", () => {
  // The wallet keeps the removed contact's id on its records, and no name.
  const removed = (hash, state, extra = {}) => received(hash, state, { contact_name: null, ...extra });
  const [paid, dismissed, cancelled] = rows({ received: [removed("p", "paid"), removed("m", "dismissed"), removed("n", "cancelled")] }).sort((a, b) => "pmn".indexOf(a.hash) - "pmn".indexOf(b.hash));
  assert.deepEqual([requestTitle(paid), paid.label, paid.muted], ["Someone requests", "Paid", false]);
  assert.deepEqual([requestTitle(dismissed), dismissed.label, dismissed.muted], ["Someone requests", "Declined", true]);
  assert.deepEqual([requestTitle(cancelled), cancelled.label, cancelled.muted], ["Someone deleted their request", "Deleted", true]);
  assert.deepEqual([paid, dismissed, cancelled].map((r) => r.request), [null, null, null]);
  const payment = { id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-p", recipientMailbox: "mailbox-p", payee: 1 };
  assert.deepEqual(contactRequestRows({ received: [removed("p", "paid", { mailbox: "mailbox-p" })], transfers: [payment] }).paid, { 9: { name: "Someone", memo: "Pizza", kind: "received" } });
});

test("a paid received request keeps its row beside the outgoing payment to its mailbox, which it labels and names", () => {
  const payment = { id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-b", recipientMailbox: "mailbox-b", payee: 1 };
  const input = { received: [received("b", "paid", { mailbox: "mailbox-b" })], transfers: [payment] };
  const result = contactRequestRows(input);
  assert.deepEqual(result.rows.map((r) => [requestTitle(r), r.label, r.payment, r.request]), [["Alice requests", "Paid", "9", null]]);
  assert.deepEqual(result.paid, { 9: { name: "Alice", memo: "Pizza", kind: "received" } });
  // Without the payment among the transfers the request still reads Paid.
  assert.equal(rows({ ...input, transfers: [] })[0].label, "Paid");
  // An incoming payment to that address answers nothing.
  assert.deepEqual(rows({ ...input, transfers: [{ ...payment, direction: "INCOMING" }] }).map((r) => r.payment), [null]);
});

test("a paid introduced request is a row once, from the wallet's record or from its introduction not yet dismissed", () => {
  const card = "card-1";
  const record = { card, hash: "h", mailbox: "mailbox-h", amount: 500, memo: "Coffee", timestamp: 1000, paid_at: 2000, payments: [4] };
  const listed = { request: "pay-h", hash: "h", mailbox: "mailbox-h", amount: 500, memo: "Coffee", timestamp: 1000, paid: true, settled: true, payments: [4] };
  const open = { ...listed, hash: "o", paid: false, settled: false, payments: [] };
  const fromRecord = paidIntroducedRows({ records: [record] });
  assert.deepEqual(fromRecord, [{
    id: "introduced-paid:h", card, hash: "h", mailbox: "mailbox-h", amount: 500, memo: "Coffee",
    created: "1970-01-01T00:16:40.000Z", paidAt: "1970-01-01T00:33:20.000Z", payments: ["4"],
  }]);
  // Listed paid before its introduction is dismissed: the same row, its time paid not yet recorded.
  const fromIntroduction = paidIntroducedRows({ introductions: [{ mailbox: card, requests: [listed, open] }] });
  assert.deepEqual(fromIntroduction.map((r) => [r.id, r.paidAt, r.payments]), [["introduced-paid:h", null, ["4"]]], "an open request is no paid row");
  // Both: one row, the record's.
  assert.deepEqual(paidIntroducedRows({ introductions: [{ mailbox: card, requests: [listed] }], records: [record] }), fromRecord);
  // The same request forwarded by another introducer is the same row, the
  // record's, and so it is between two introductions listing it paid.
  assert.deepEqual(paidIntroducedRows({ introductions: [{ mailbox: "card-2", requests: [listed, open] }], records: [record] }), fromRecord);
  assert.deepEqual(paidIntroducedRows({ introductions: [{ mailbox: card, requests: [listed] }, { mailbox: "card-2", requests: [listed] }] }).map((r) => r.id), ["introduced-paid:h"]);
});
