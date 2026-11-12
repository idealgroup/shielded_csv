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
