import assert from "node:assert/strict";
import { test } from "node:test";
import { transferProgress } from "./transfer-progress.js";

test("delivery does not skip publication or confirmation", () => {
  const t = { direction: "sent", status: "delivered", courier: "https://courier.test" };
  assert.deepEqual(transferProgress({ ...t, confirmation: "published" }, true),
    { status: "PENDING", memo: "Preconfirmed" });
  assert.deepEqual(transferProgress({ ...t, confirmation: "published" }, false),
    { status: "PENDING", memo: null });
  assert.deepEqual(transferProgress({ ...t, confirmation: "l2_confirmed" }, true),
    { status: "PENDING", memo: "L2 confirmed" });
  assert.deepEqual(transferProgress({ ...t, confirmation: "confirmed" }, false),
    { status: "COMPLETED", memo: null });
});

test("delivery failure retains its independent confirmation progress", () => {
  assert.deepEqual(transferProgress({ status: "delivery_failed", confirmation: "published" }, true),
    { status: "PENDING", memo: "Preconfirmed · Not delivered, retrying" });
  assert.deepEqual(transferProgress({ status: "delivery_failed", confirmation: "confirmed" }, false),
    { status: "COMPLETED", memo: "Not delivered, retrying" });
});

test("a full recipient mailbox says so instead of retrying", () => {
  assert.deepEqual(transferProgress({ status: "delivery_failed", confirmation: "published", mailbox_full: true }, true),
    { status: "PENDING", memo: "Preconfirmed · Receiver Mailbox full on courier service." });
});

test("a failed proof upload preserves the successful pending handoff label", () => {
  assert.deepEqual(transferProgress({ status: "delivery_failed", confirmation: "confirmed", handoff_delivered: true, proof_delivered: false }, false),
    { status: "COMPLETED", memo: "Proof delivery retrying" });
});


test("a failed replacement pending handoff does not claim to be a proof retry", () => {
  // A delivered old candidate expired. Its replacement has not been handed over.
  const t = { status: "delivery_failed", handoff_delivered: true, proof_delivered: false };
  for (const [confirmation, memo] of [
    ["pending", "Not delivered, retrying"],
    ["published", "Preconfirmed · Not delivered, retrying"],
    ["l2_confirmed", "L2 confirmed · Not delivered, retrying"],
  ]) {
    assert.deepEqual(transferProgress({ ...t, confirmation }, true),
      { status: "PENDING", memo });
  }
});
