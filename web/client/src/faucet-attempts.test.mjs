import assert from "node:assert/strict";
import test from "node:test";
import { FAUCET_ATTEMPT_KEY, FAUCET_SUBMISSION_LOCK, faucetSubmissionBusy, forgetFaucetAttempt, readFaucetAttempt, rememberFaucetAttempt, waitForFaucetSubmission, withFaucetSubmission } from "./faucet-attempts.js";

function session(initial = []) {
  const values = new Map(initial);
  return {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
    removeItem: (key) => values.delete(key),
  };
}

const ask = (patch = {}) => ({
  faucet: true, provider: "github", request: "public-payment-request", address: "recipient",
  state: "asked", created: "2026-11-14T00:00:00.000Z", before: [], ...patch,
});

test("forgetting one attempt cannot erase a newer attempt's return record", () => {
  const storage = session();
  rememberFaucetAttempt(storage, ask(), "newer-attempt");
  assert.equal(forgetFaucetAttempt(storage, "older-attempt"), false);
  assert.equal(readFaucetAttempt(storage).attempt, "newer-attempt");
  assert.equal(forgetFaucetAttempt(storage, "newer-attempt"), true);
  assert.equal(readFaucetAttempt(storage), null);
});

test("unreadable markers are ignored and persistence failures stop initiation", () => {
  for (const raw of ["not JSON", "null", "[]", '{"attempt":7}', '{"attempt":""}']) {
    assert.equal(readFaucetAttempt(session([[FAUCET_ATTEMPT_KEY, raw]])), null);
  }
  const failed = { getItem() { throw new Error("storage blocked"); }, setItem() { throw new Error("storage full"); } };
  assert.equal(readFaucetAttempt(failed), null);
  assert.throws(() => rememberFaucetAttempt(failed, ask(), "attempt"), /storage full/);
  const cleanup = session();
  rememberFaucetAttempt(cleanup, ask(), "attempt");
  cleanup.removeItem = () => { throw new Error("storage blocked"); };
  assert.equal(forgetFaucetAttempt(cleanup, "attempt"), false, "cleanup failure does not change an accepted ask's result");
});

function lockManager() {
  let held = false;
  let release;
  let released = Promise.resolve();
  return {
    async query() { return { held: held ? [{ name: FAUCET_SUBMISSION_LOCK, mode: "exclusive" }] : [], pending: [] }; },
    async request(name, options, operation) {
      assert.equal(name, FAUCET_SUBMISSION_LOCK);
      if (options.ifAvailable) {
        if (held) return operation(null);
        held = true;
        released = new Promise((resolve) => { release = resolve; });
        try { return await operation({ name, mode: "exclusive" }); }
        finally { held = false; release(); }
      }
      assert.equal(options.mode, "shared");
      if (options.signal?.aborted) throw options.signal.reason;
      if (held) await new Promise((resolve, reject) => {
        const aborted = () => reject(options.signal.reason);
        options.signal?.addEventListener("abort", aborted, { once: true });
        released.then(() => {
          options.signal?.removeEventListener("abort", aborted);
          resolve();
        });
      });
      return operation({ name, mode: "shared" });
    },
  };
}

test("a page can cancel its wait and failures release the submission lock", async () => {
  const locks = lockManager();
  let fail;
  const first = withFaucetSubmission(locks, () => new Promise((resolve, reject) => { fail = reject; }));
  const controller = new AbortController();
  const waiting = waitForFaucetSubmission(locks, { signal: controller.signal });
  controller.abort(new Error("page closed"));
  await assert.rejects(waiting, /page closed/);
  fail(new Error("network failed"));
  await assert.rejects(first, /network failed/);
  assert.equal(await faucetSubmissionBusy(locks), false);
  assert.deepEqual(await withFaucetSubmission(locks, async () => "retry"), { acquired: true, value: "retry" });
});

test("shared wake-up locks and unrelated wallet locks do not mean a submission is active", async () => {
  const locks = { request() { throw new Error("probe never submits"); }, query: async () => ({ held: [
    { name: "shielded-csv-wallet", mode: "exclusive" },
    { name: FAUCET_SUBMISSION_LOCK, mode: "shared" },
  ] }) };
  assert.equal(await faucetSubmissionBusy(locks), false);
});
