// The site's restart answer (maintenance.js): told apart from any other
// 503, counted through a watched `fetch`, and carried by a failed call.

import assert from "node:assert/strict";
import test from "node:test";
import { RESTARTING, duringRestart, isRestarting, restarted, restartingError, restartsSeen, watchRestarts } from "./maintenance.js";

const answer = (status, headers = {}) => ({ status, headers: new Headers(headers) });
const RESTART = answer(503, { "X-Maintenance": "restart", "Retry-After": "60" });

test("only a 503 that carries the marker, or says so in its body, is the restart answer", () => {
  assert.equal(isRestarting(RESTART), true);
  // Header names are read whatever their case.
  assert.equal(isRestarting(answer(503, { "x-maintenance": "restart" })), true);
  // A service's own 503s: a timeout, a deferred route, a refusal with its word.
  assert.equal(isRestarting(answer(503)), false);
  assert.equal(isRestarting(answer(503), { error: "unavailable" }), false);
  assert.equal(isRestarting(answer(503, { "X-Maintenance": "other" })), false);
  // Caddy's bare upstream failure, and the marker on another status.
  assert.equal(isRestarting(answer(502)), false);
  assert.equal(isRestarting(answer(200, { "X-Maintenance": "restart" })), false);
  // A header that cannot be read: the body says it.
  assert.equal(isRestarting({ status: 503 }, { maintenance: "restart", retry_after: 60 }), true);
  assert.equal(isRestarting({ status: 503, headers: { get() { throw new Error("opaque"); } } }, null), false);
  assert.equal(isRestarting(null), false);
});

test("a restart error says the service is restarting", () => {
  const error = restartingError();
  assert.equal(error.message, RESTARTING);
  assert.equal(restarted(error), true);
  assert.equal(restarted(new Error("RPC returned status 503")), false);
});

test("a watched fetch counts restart answers and changes no response", async () => {
  const answers = [RESTART, answer(503), answer(200)];
  const scope = { fetch: async () => answers.shift() };
  watchRestarts(scope);
  watchRestarts(scope);
  const before = restartsSeen();
  assert.equal(await scope.fetch("/a"), RESTART);
  assert.equal(restartsSeen(), before + 1);
  assert.equal((await scope.fetch("/b")).status, 503);
  assert.equal((await scope.fetch("/c")).status, 200);
  assert.equal(restartsSeen(), before + 1);
});

test("a failure a service's 503 caused, after a restart answer, reads as one and keeps what it carried", async () => {
  const scope = { fetch: async () => RESTART };
  watchRestarts(scope);
  const since = restartsSeen();
  const cause = Object.assign(new Error("publisher rejected transaction: "), {
    paymentOutcome: "not-made",
    publisherCode: null,
    serviceUnavailable: true,
  });
  // Nothing met since: the error is the module's own.
  assert.equal(duringRestart(cause, since), cause);
  await scope.fetch("/publisher/tx");
  const shown = duringRestart(cause, since);
  assert.equal(shown.message, RESTARTING);
  assert.equal(shown.restarting, true);
  assert.equal(shown.paymentOutcome, "not-made");
  assert.equal(shown.serviceUnavailable, true);
  assert.equal(shown.cause, cause);
  assert.equal(duringRestart(shown, since), shown);
  // A frozen error is wrapped too.
  assert.equal(duringRestart(Object.freeze(Object.assign(new Error("x"), { serviceUnavailable: true })), since).restarting, true);
});

test("a failure with another cause keeps its own words while a restart answer is counted", async () => {
  const scope = { fetch: async () => RESTART };
  watchRestarts(scope);
  const since = restartsSeen();
  await scope.fetch("/vrpc/root");
  assert.notEqual(restartsSeen(), since);
  for (const error of [
    Object.assign(new Error("insufficient funds"), { paymentOutcome: "not-made" }),
    Object.assign(new Error("no backup of a wallet with these words"), { serviceUnavailable: false }),
    Object.assign(new Error("courier returned 503: busy"), { serviceUnavailable: "true" }),
  ]) {
    const shown = duringRestart(error, since);
    assert.equal(shown, error);
    assert.equal(restarted(shown), false);
  }
  // A thrown value that is no error is not the module's 503 either.
  assert.equal(duringRestart("refused", since), "refused");
  assert.equal(duringRestart(null, since), null);
});
