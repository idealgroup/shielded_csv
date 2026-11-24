import assert from "node:assert/strict";
import test from "node:test";
import { contactRequestRows, requestMeta, requestTitle } from "./contact-requests.js";

const sent = (hash, state, extra = {}) => ({
  contact: 1, contact_name: "Alice", request: `request-${hash}`, hash, address: `address-${hash}`,
  amount: 500, memo: "Rent", created: 1000, state, changed_at: 1000, ...extra,
});
const received = (hash, state, extra = {}) => ({
  contact: 1, contact_name: "Alice", hash, amount: 700, memo: "Pizza", received: 2000, state, changed_at: 2000, ...extra,
});
const rows = (input) => contactRequestRows(input).rows;

test("a sent request reads You asked <Name> and shows how it ended", () => {
  const [open, paid, declined, cancelled] = ["open", "paid", "declined", "cancelled"].map((state) => rows({ sent: [sent(state, state)] })[0]);
  assert.equal(requestTitle(open), "You asked Alice");
  assert.deepEqual([open.label, open.muted], ["Open", false]);
  assert.equal(requestTitle(paid), "Alice paid");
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
    requested: [{ hash: "b", request: "pay-b", fromName: "Alice", paid: false }],
  });
  assert.deepEqual(result.map((r) => r.id), ["from-b", "to-a"]);
  assert.equal(result[0].request, "pay-b");
});

test("a listed request the wallet has no record of yet shows as open or paid", () => {
  const listed = (hash, paid) => ({ hash, request: `pay-${hash}`, from: 1, fromName: "Alice", amount: 3, memo: "", created: "2026-01-01T00:00:00.000Z", paid });
  const result = rows({ requested: [listed("x", false), listed("y", true)] });
  assert.deepEqual(result.map((r) => [r.id, r.state]).sort(), [["from-x", "open"], ["from-y", "paid"]]);
  assert.equal(rows({ received: [received("z", "open")], requested: [listed("z", true)] })[0].state, "paid");
});

test("a paid sent request labels the payment to its address instead of a second row", () => {
  const payment = { id: "7", direction: "INCOMING", status: "COMPLETED", counterparty: "address-p" };
  const result = contactRequestRows({ sent: [sent("p", "paid")], transfers: [payment] });
  assert.deepEqual(result.rows, []);
  assert.deepEqual(result.paid, { 7: { name: "Alice", memo: "Rent", kind: "sent" } });
  // Without the payment on hand the request still reads Paid.
  assert.equal(rows({ sent: [sent("p", "paid")], transfers: [] })[0].label, "Paid");
  // Another address, an outgoing payment, or a preconfirmed one answers nothing.
  for (const other of [{ ...payment, counterparty: "other" }, { ...payment, direction: "OUTGOING" }, { ...payment, status: "PRECONFIRMED" }]) {
    assert.equal(rows({ sent: [sent("p", "paid")], transfers: [other] }).length, 1);
  }
});

test("only a request that ended unpaid can be hidden, by its hash", () => {
  const input = {
    sent: [sent("d", "declined"), sent("c", "cancelled"), sent("o", "open"), sent("p", "paid")],
    received: [received("m", "dismissed"), received("n", "cancelled"), received("q", "open")],
    hidden: ["d", "c", "o", "p", "m", "n", "q"],
  };
  assert.deepEqual(rows(input).map((r) => r.hash).sort(), ["o", "p", "q"]);
  assert.equal(rows({ ...input, hidden: [] }).length, 7);
});

test("a contact since removed is named plainly", () => {
  assert.equal(requestTitle(rows({ sent: [sent("a", "open", { contact_name: null })] })[0]), "You asked a contact");
  assert.equal(requestTitle(rows({ received: [received("a", "open", { contact_name: null })] })[0]), "A contact requests");
});

test("a paid received request labels the outgoing payment to its mailbox instead of a second row", () => {
  const payment = { id: "9", direction: "OUTGOING", status: "COMPLETED", counterparty: "pays-b", recipientMailbox: "mailbox-b" };
  const input = { received: [received("b", "paid", { mailbox: "mailbox-b" })], transfers: [payment] };
  const result = contactRequestRows(input);
  assert.deepEqual(result.rows, []);
  assert.deepEqual(result.paid, { 9: { name: "Alice", memo: "Pizza", kind: "received" } });
  // Without the payment among the transfers the request still reads Paid.
  assert.equal(rows({ ...input, transfers: [] })[0].label, "Paid");
  // An incoming payment to that address answers nothing.
  assert.equal(rows({ ...input, transfers: [{ ...payment, direction: "INCOMING" }] }).length, 1);
});
