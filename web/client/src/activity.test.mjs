import assert from "node:assert/strict";
import test from "node:test";
import { activityHistory } from "./activity.js";

function activity(incoming) {
  return (limit) => activityHistory({ history: [], receipt: false, incoming, requests: [] }, limit);
}

const candidate = (coin, timestamp, amount = 3) => ({ coin, address: `address-${coin}`, amount, timestamp });

test("replacement candidates produce one Activity row per coin before applying the limit", () => {
  const incoming = [candidate("other", 1, 2), candidate("same", 2), candidate("third", 3, 4), candidate("same", 4)];
  const result = activity(incoming)(3);
  const rows = result.transfers;
  assert.deepEqual(rows.map((t) => t.id), ["incoming-same", "incoming-third", "incoming-other"]);
  assert.deepEqual(rows.map((t) => t.amount), [3, 4, 2]);
  assert.ok(rows.every((t) => t.status === "PRECONFIRMED"));
  assert.equal(rows[0].created, new Date(4000).toISOString(), "use the most recently retained candidate");
});

test("Activity leaves all verification candidates intact and keeps a stable payment ID", () => {
  const old = Object.freeze(candidate("same", 1));
  const replacement = Object.freeze(candidate("same", 2));
  const incoming = Object.freeze([old, replacement]);
  const before = activity(incoming)();
  const after = activity(Object.freeze([replacement]))();
  assert.equal(before.transfers.length, 1);
  assert.equal(after.transfers[0].id, before.transfers[0].id);
  assert.equal(incoming.length, 2);
  assert.equal(incoming[0], old);
  assert.equal(incoming[1], replacement);
});

test("a preconfirmed payment keeps its coin identity when its received transfer replaces it", () => {
  const incoming = candidate("welcome-coin", 1, 5);
  const before = activityHistory({ history: [], receipt: false, incoming: [incoming], requests: [] }).transfers[0];
  const after = activityHistory({
    history: [{
      id: 7, coin: incoming.coin, direction: "received", amount: 5,
      counterparty: incoming.address, status: "confirmed", confirmation: "confirmed", timestamp: 2,
    }],
    receipt: false, incoming: [], requests: [],
  }).transfers[0];

  assert.equal(before.status, "PRECONFIRMED");
  assert.equal(after.status, "COMPLETED");
  assert.notEqual(after.id, before.id, "the Activity row ID changes on receipt");
  assert.equal(before.coin, incoming.coin);
  assert.equal(after.coin, before.coin, "the coin identifies the same payment through receipt");
});

test("the shared mapper preserves confirmation progress and payment requests", () => {
  const result = activityHistory({
    incoming: [], receipt: true,
    history: [
      { id: 7, coin: "sent-coin", direction: "sent", amount: "3", status: "delivered", confirmation: "published", timestamp: Number.NaN },
      { id: 8, direction: "received", amount: "2", status: "confirmed", confirmation: "confirmed", timestamp: 1 },
    ],
    requests: [{ id: "hash-1", request: "request", address: "payee", amount: "5", timestamp: 2, paid: false, contested: true }],
  });
  assert.equal(result.transfers[0].status, "PENDING");
  assert.equal(result.transfers[0].memo, "Preconfirmed");
  assert.equal(result.transfers[0].confirmation, "published", "whether the publisher holds it, for a gift's Take back");
  assert.equal(result.transfers[0].coin, "sent-coin");
  assert.equal(result.transfers[0].created, null, "invalid timestamps cannot break Activity");
  assert.equal(result.transfers[1].direction, "INCOMING");
  assert.equal(result.transfers[1].status, "COMPLETED");
  assert.equal(result.requested[0].amount, 5);
  assert.equal(result.requested[0].id, "hash-1", "keyed by the wallet's id for who asked");
  assert.equal(result.requested[0].created, new Date(2000).toISOString());
  assert.equal(result.requested[0].paid, false);
  assert.equal(result.requested[0].contested, true, "another contact sent one to its mailbox");
});

test("payments to each mailbox are counted over the whole history, before the limit", () => {
  const sent = (id, mailbox) => ({ id, coin: `coin-${id}`, direction: "sent", amount: "1", status: "confirmed", confirmation: "confirmed", timestamp: id, recipient_mailbox: mailbox });
  const result = activityHistory({ incoming: [], receipt: false, requests: [], history: [sent(3, "mailbox-h"), sent(2, "mailbox-g"), sent(1, "mailbox-h"), sent(0, null)] }, 1);
  assert.deepEqual(result.transfers.map((t) => t.id), ["3"]);
  assert.deepEqual(result.mailboxPayments, { "mailbox-h": 2, "mailbox-g": 1 });
});

test("the wallet's request outcomes pass through to the app", () => {
  const sentRequests = [{ hash: "a", state: "declined" }];
  const receivedRequests = [{ hash: "b", state: "open" }];
  const result = activityHistory({ history: [], receipt: false, incoming: [], requests: [], sentRequests, receivedRequests });
  assert.deepEqual([result.sentRequests, result.receivedRequests], [sentRequests, receivedRequests]);
});

test("a received payment carries the card its payer attached", () => {
  const history = [
    { id: 1, coin: "a", direction: "received", amount: 5, counterparty: "me", status: "confirmed", confirmation: "confirmed", timestamp: 2, payer_card: "rscsv1payer" },
    { id: 2, coin: "b", direction: "received", amount: 5, counterparty: "me", status: "confirmed", confirmation: "confirmed", timestamp: 3 },
  ];
  const { transfers } = activityHistory({ history, receipt: false, incoming: [], requests: [] });
  assert.deepEqual(transfers.map((t) => t.payerCard), ["rscsv1payer", null]);
});

test("a sent payment carries the contact the wallet names it for", () => {
  const history = [
    { id: 2, coin: "b", direction: "sent", amount: 5, counterparty: "you", status: "confirmed", confirmation: "confirmed", timestamp: 3, recipient_mailbox: "m", payee: 0 },
    { id: 1, coin: "a", direction: "sent", amount: 5, counterparty: "you", status: "confirmed", confirmation: "confirmed", timestamp: 2, recipient_mailbox: "m" },
  ];
  const { transfers } = activityHistory({ history, receipt: false, incoming: [], requests: [] });
  assert.deepEqual(transfers.map((t) => t.payee), [0, null]);
});

test("an introduced request's paid and settled are the wallet's, not read from the history", () => {
  const request = (mailbox, paid, settled) => ({ request: `r-${mailbox}`, hash: `h-${mailbox}`, mailbox, amount: 1, memo: null, timestamp: 1, paid, settled });
  // A confirmed payment to "unsettled" does not settle it: the wallet says.
  const history = [{ id: 1, coin: "c1", direction: "sent", amount: 1, counterparty: "addr", status: "confirmed", confirmation: "confirmed", timestamp: 1, recipient_mailbox: "unsettled" }];
  const { introductions } = activityHistory({
    history, receipt: false, incoming: [], requests: [],
    introductions: [{ card: "card", mailbox: "intro", timestamp: 1, requests: [request("settled", true, true), request("unsettled", true, false), request("open", false, false)] }],
  }, 20);
  assert.deepEqual(introductions[0].requests.map((r) => [r.mailbox, r.paid, r.settled]), [["settled", true, true], ["unsettled", true, false], ["open", false, false]]);
});

test("failed incoming payments are listed newest first, apart from the transfers", () => {
  const failed = [{ coin: "old", address: "address-old", amount: 2 }, { coin: "new", address: "address-new", amount: 7 }];
  const result = activityHistory({ history: [], receipt: false, incoming: [], failed, requests: [] });
  assert.deepEqual(result.failedIncoming, [
    { id: "failed-new", coin: "new", amount: 7, counterparty: "address-new" },
    { id: "failed-old", coin: "old", amount: 2, counterparty: "address-old" },
  ]);
  assert.deepEqual(result.transfers, []);
});
