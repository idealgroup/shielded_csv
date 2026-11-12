import assert from "node:assert/strict";
import test from "node:test";
import { refreshFaucet } from "../client/src/faucet-status.js";

function state() {
  const shown = { status: { providers: ["github"] }, retry: true, error: "" };
  return { shown, args: {
    faucet: "/faucet", retry: "/welcome-retry",
    onStatus: value => { shown.status = value; },
    onRetry: value => { shown.retry = value; },
    onError: value => { shown.error = value; },
  } };
}

test("faucet status arrives while the retry check is still pending", async () => {
  let finishRetry;
  const requested = [];
  const fresh = { providers: ["google"] };
  globalThis.fetch = async url => {
    requested.push(url);
    if (url === "/welcome-retry") return new Promise(resolve => { finishRetry = resolve; });
    return { ok: true, json: async () => fresh };
  };
  const { shown, args } = state();
  const loading = refreshFaucet(args);
  assert.deepEqual(requested, ["/faucet/status", "/welcome-retry"]);
  assert.deepEqual(shown.status.providers, ["github"]);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(shown.status, fresh);
  finishRetry({ ok: true, json: async () => ({ enabled: true }) });
  await loading;
  assert.equal(shown.retry, true);
});

test("a non-JSON retry response cannot hide successful faucet status", async () => {
  globalThis.fetch = async url => ({ ok: true, json: async () => {
    if (url === "/welcome-retry") throw new SyntaxError("HTML response");
    return { providers: ["github"] };
  } });
  const { shown, args } = state();
  await refreshFaucet(args);
  assert.deepEqual(shown.status.providers, ["github"]);
  assert.equal(shown.retry, false);
  assert.equal(shown.error, "");
});

test("a failed refresh retains the previous faucet status", async () => {
  globalThis.fetch = async () => { throw new TypeError("offline"); };
  const { shown, args } = state();
  const previous = shown.status;
  await refreshFaucet(args);
  assert.equal(shown.status, previous);
  assert.equal(shown.error, "The faucet did not answer");
  assert.equal(shown.retry, false);
});
