import assert from "node:assert/strict";
import test from "node:test";
import { removalGuard } from "./previous-network.js";

const CHANGED = /wallet has changed/;

test("the saved revision of a previous network's wallet is the one removed", () => {
  const guard = removalGuard();
  guard.saved("a");
  guard.ask("a");
  guard.check("a");
});

test("a revision stored after the save is not removed until it is saved too", () => {
  const guard = removalGuard();
  guard.saved("a");
  // Another tab saved a newer keyfile before the warning.
  assert.throws(() => guard.ask("b"), CHANGED);
  assert.throws(() => guard.check("b"), CHANGED, "nothing was agreed");
  // Asking again is not saving: the file in hand is still the older one.
  assert.throws(() => guard.ask("b"), CHANGED);
  assert.throws(() => guard.check("b"), CHANGED);
  guard.saved("b");
  guard.ask("b");
  // And again between the warning and the removal taking the lock.
  assert.throws(() => guard.check("c"), CHANGED);
  assert.throws(() => guard.ask("c"), CHANGED, "the saved file is behind until c is saved");
  assert.throws(() => guard.check("c"), CHANGED);
  guard.saved("c");
  guard.ask("c");
  guard.check("c");
});

test("without a saved file, the revision warned about is the one removed", () => {
  const guard = removalGuard();
  assert.throws(() => guard.check("a"), CHANGED, "no warning was shown");
  guard.ask("a");
  assert.throws(() => guard.check("b"), CHANGED);
  guard.ask("b");
  guard.check("b");
});

test("saving again withdraws an earlier agreement", () => {
  const guard = removalGuard();
  guard.ask("a");
  guard.saved("a");
  assert.throws(() => guard.check("a"), CHANGED);
});

test("a newer copy found elsewhere withdraws the agreement", () => {
  const guard = removalGuard();
  guard.ask("a");
  assert.throws(() => guard.changed(), CHANGED);
  assert.throws(() => guard.check("a"), CHANGED);
});
