import assert from "node:assert/strict";
import test from "node:test";
import { timeAgo } from "./time-ago.js";

const before = (seconds) => new Date(Date.now() - seconds * 1000).toISOString();

test("timeAgo words each range the way Activity shows it", () => {
  assert.equal(timeAgo(before(5)), "just now");
  assert.equal(timeAgo(before(60)), "1 min ago", "one minute is not pluralised");
  assert.equal(timeAgo(before(5 * 60)), "5 min ago");
  assert.equal(timeAgo(before(3600)), "1 hr ago");
  assert.equal(timeAgo(before(3 * 86400)), "3 days ago");
  assert.equal(timeAgo(before(65 * 86400)), "2 months ago");
});
