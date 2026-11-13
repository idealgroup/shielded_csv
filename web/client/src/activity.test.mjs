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

test("the shared mapper preserves confirmation progress and payment requests", () => {
  const result = activityHistory({
    incoming: [], receipt: true,
    history: [
      { id: 7, direction: "sent", amount: "3", status: "delivered", confirmation: "published", timestamp: Number.NaN },
      { id: 8, direction: "received", amount: "2", status: "confirmed", confirmation: "confirmed", timestamp: 1 },
    ],
    requests: [{ request: "request", address: "payee", amount: "5", timestamp: 2, paid: false }],
  });
  assert.equal(result.transfers[0].status, "PENDING");
  assert.equal(result.transfers[0].memo, "Preconfirmed");
  assert.equal(result.transfers[0].created, null, "invalid timestamps cannot break Activity");
  assert.equal(result.transfers[1].direction, "INCOMING");
  assert.equal(result.transfers[1].status, "COMPLETED");
  assert.equal(result.requested[0].amount, 5);
  assert.equal(result.requested[0].created, new Date(2000).toISOString());
  assert.equal(result.requested[0].paid, false);
});
