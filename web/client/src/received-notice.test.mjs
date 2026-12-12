import assert from "node:assert/strict";
import test from "node:test";
import { routeReceived } from "./received-notice.js";

const pay = (counterparty, amount = 5) => ({ id: `${counterparty}-${amount}`, direction: "INCOMING", counterparty, amount });
const code = { tab: "request", view: "show", mode: "qr", address: "shown" };

test("a payment to another address while Request shows its code does not switch, and says so", () => {
  const { activity, notice } = routeReceived([pay("other")], code, (tx) => (tx.counterparty === "other" ? "Bob" : undefined));
  assert.equal(activity, false);
  assert.equal(notice, "Received ₿ 5 from Bob");
});

test("a payment to the request on show switches to Activity", () => {
  assert.deepEqual(routeReceived([pay("shown", 7)], code), { activity: true, notice: null });
});

test("the shown request is not finished while the pad, the contacts or Send are in use", () => {
  for (const where of [{ view: "pad" }, { mode: "contacts" }, { tab: "send" }]) {
    const { activity, notice } = routeReceived([pay("shown")], { ...code, ...where });
    assert.equal(activity, false);
    assert.match(notice, /^Received ₿ 5/);
  }
});

test("several arrivals make one notice with their total", () => {
  const { activity, notice } = routeReceived([pay("a", 5), pay("b", 1000)], { ...code, tab: "send" });
  assert.equal(activity, false);
  assert.equal(notice, "Received ₿ 1 005 in 2 payments");
});

test("on Activity nothing switches and nothing is announced", () => {
  assert.deepEqual(routeReceived([pay("other")], { ...code, tab: "activity" }), { activity: false, notice: null });
  assert.deepEqual(routeReceived([], code), { activity: false, notice: null });
});
