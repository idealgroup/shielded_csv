import assert from "node:assert/strict";
import test from "node:test";
import { isoTime, timeAgo, timeAgoAt } from "./time-ago.js";

const before = (seconds) => new Date(Date.now() - seconds * 1000).toISOString();

test("timeAgo words each range the way Activity shows it", () => {
  assert.equal(timeAgo(before(5)), "just now");
  assert.equal(timeAgo(before(60)), "1 min ago", "one minute is not pluralised");
  assert.equal(timeAgo(before(5 * 60)), "5 min ago");
  assert.equal(timeAgo(before(3600)), "1 hr ago");
  assert.equal(timeAgo(before(86400)), "1 day ago", "one day is not pluralised");
  assert.equal(timeAgo(before(3 * 86400)), "3 days ago");
  assert.equal(timeAgo(before(30 * 86400)), "1 month ago", "one month is not pluralised");
  assert.equal(timeAgo(before(65 * 86400)), "2 months ago");
});

test("a time out of a Date's range, or none, is no time rather than a throw", () => {
  assert.equal(isoTime(1_800_000_000), "2027-01-15T08:00:00.000Z");
  for (const bad of [1e20, -1e20, "x", undefined, NaN]) {
    assert.equal(isoTime(bad), null, String(bad));
    assert.equal(timeAgoAt(bad), null, String(bad));
  }
});
