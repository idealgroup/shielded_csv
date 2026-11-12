import assert from "node:assert/strict";
import test from "node:test";
import { refreshFaucet, createFaucetRefresher } from "../client/src/faucet-status.js";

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

function controlledRefresh() {
  const { shown, args } = state();
  const pending = [];
  globalThis.fetch = () => new Promise((resolve, reject) => pending.push({ resolve, reject }));
  const refresh = createFaucetRefresher({ ...args,
    onLoading: value => { shown.loading = value; },
    onUsable: value => { shown.usable = value; },
  });
  const respond = (index, body) => pending[index].resolve({ ok: true, json: async () => body });
  return { shown, refresh, respond, pending };
}

test("an older refresh finishing cannot end loading for the newer refresh", async () => {
  const { shown, refresh, respond } = controlledRefresh();
  const first = refresh();
  const second = refresh();
  respond(0, { providers: ["old"] });
  respond(1, { enabled: true });
  await first;
  assert.equal(shown.loading, true);
  assert.equal(shown.usable, false);
  assert.deepEqual(shown.status.providers, ["github"]);
  respond(2, { providers: ["new"] });
  respond(3, { enabled: false });
  await second;
  assert.equal(shown.loading, false);
  assert.equal(shown.usable, true);
  assert.deepEqual(shown.status.providers, ["new"]);
});

test("late old replies cannot overwrite newer status or retry capability", async () => {
  const { shown, refresh, respond } = controlledRefresh();
  const first = refresh();
  const second = refresh();
  respond(2, { providers: ["new"] });
  respond(3, { enabled: false });
  await second;
  respond(0, { providers: ["old"] });
  respond(1, { enabled: true });
  await first;
  assert.deepEqual(shown.status.providers, ["new"]);
  assert.equal(shown.retry, false);
  assert.equal(shown.usable, true);
  assert.equal(shown.loading, false);
});

test("failed latest status disables actions despite retained status and enabled retries", async () => {
  const { shown, refresh, respond, pending } = controlledRefresh();
  const first = refresh();
  respond(0, { providers: [], welcome_available: true });
  respond(1, { enabled: true });
  await first;
  assert.equal(shown.usable, true);
  const previous = shown.status;
  const second = refresh();
  assert.equal(shown.usable, false);
  pending[2].reject(new TypeError("offline"));
  respond(3, { enabled: true });
  await second;
  assert.equal(shown.status, previous);
  assert.equal(shown.retry, true);
  assert.equal(shown.usable, false);
  assert.equal(shown.error, "The faucet did not answer");
  const third = refresh();
  respond(4, { providers: ["github"] });
  respond(5, { enabled: true });
  await third;
  assert.equal(shown.usable, true);
});

test("fresh status cannot reuse the previous refresh's retry permission", async () => {
  const { shown, refresh, respond } = controlledRefresh();
  const first = refresh();
  respond(0, { providers: [], welcome_available: true });
  respond(1, { enabled: true });
  await first;
  assert.equal(shown.retry, true);

  const second = refresh();
  assert.equal(shown.retry, false);
  respond(2, { providers: [], welcome_available: true });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(shown.usable, true);
  assert.equal(shown.retry, false);
  assert.equal(shown.loading, true);

  respond(3, { enabled: false });
  await second;
  assert.equal(shown.retry, false);
});
