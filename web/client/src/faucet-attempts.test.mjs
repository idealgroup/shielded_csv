import assert from "node:assert/strict";
import test from "node:test";
import { FAUCET_ATTEMPT_KEY, FAUCET_SUBMISSION_LOCK, faucetAskIsUncertain, faucetAttemptReturn, faucetCoordinationAvailable, faucetSubmissionBusy, forgetFaucetAttempt, ownsFaucetAttempt, readFaucetAttempt, rememberFaucetAttempt, waitForFaucetSubmission, withFaucetSubmission } from "./faucet-attempts.js";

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

test("a tab remembers its public ask with a fresh, stable attempt identifier", () => {
  const storage = session();
  const entry = ask();
  const remembered = rememberFaucetAttempt(storage, entry);
  assert.match(remembered.attempt, /^[0-9a-f-]{36}$/);
  assert.equal(entry.attempt, undefined, "the shared input record is not mutated");
  assert.deepEqual(readFaucetAttempt(storage), remembered);
  assert.equal(ownsFaucetAttempt(remembered, readFaucetAttempt(storage)), true);
  assert.notEqual(rememberFaucetAttempt(session(), entry).attempt, remembered.attempt);
});

test("an unrelated tab cannot interrupt another tab's active OAuth ask", () => {
  const originating = session();
  const entry = rememberFaucetAttempt(originating, ask(), "first-attempt");
  const unrelated = session();
  for (const navigationType of ["navigate", "reload", "back_forward"]) {
    assert.equal(faucetAttemptReturn(entry, readFaucetAttempt(unrelated), { navigationType }), null);
  }
  assert.equal(faucetAttemptReturn(entry, null, { persisted: true }), null);
  assert.equal(entry.state, "asked");
});

test("a new tab inheriting sessionStorage is not a return from the OAuth attempt", () => {
  const originating = session();
  const entry = rememberFaucetAttempt(originating, ask(), "first-attempt");
  const cloned = session([[FAUCET_ATTEMPT_KEY, originating.getItem(FAUCET_ATTEMPT_KEY)]]);
  assert.equal(faucetAttemptReturn(entry, readFaucetAttempt(cloned), { navigationType: "navigate" }), null);
  // The mount handler may drop this inherited marker in the new tab without
  // touching either the originating tab's marker or the shared ask.
  assert.equal(forgetFaucetAttempt(cloned, entry.attempt), true);
  assert.equal(readFaucetAttempt(cloned), null);
  assert.equal(readFaucetAttempt(originating).attempt, entry.attempt);
});

test("the owning tab can retry an unfinished sign-in after reload or cached Back", () => {
  const storage = session();
  const entry = rememberFaucetAttempt(storage, ask(), "own-attempt");
  const expected = { state: "failed", note: "Sign-in did not finish. Choose a sign-in to try again." };
  assert.deepEqual(faucetAttemptReturn(entry, readFaucetAttempt(storage), { navigationType: "reload" }), expected);
  assert.deepEqual(faucetAttemptReturn(entry, readFaucetAttempt(storage), { navigationType: "back_forward" }), expected);
  assert.deepEqual(faucetAttemptReturn(entry, readFaucetAttempt(storage), { persisted: true }), expected);
});

test("an interrupted owned welcome remains uncertain and retryable", () => {
  const storage = session();
  const entry = rememberFaucetAttempt(storage, ask({ provider: null }), "welcome-attempt");
  assert.deepEqual(faucetAttemptReturn(entry, readFaucetAttempt(storage), { navigationType: "reload" }), {
    state: "interrupted", note: "Welcome submission was interrupted. Retry to check the same request.",
  });
  assert.equal(faucetAttemptReturn({ ...entry, state: "queued" }, readFaucetAttempt(storage), { navigationType: "reload" }), null);
});

test("a callback updates its own attempt and cannot overwrite a newer shared ask", () => {
  const storage = session();
  const entry = rememberFaucetAttempt(storage, ask(), "older-attempt");
  const remembered = readFaucetAttempt(storage);
  const outcome = { state: "queued", note: "" };
  assert.equal(faucetAttemptReturn(entry, remembered, { outcome, navigationType: "navigate" }), outcome);
  assert.equal(faucetAttemptReturn({ ...entry, attempt: "newer-attempt" }, remembered, { outcome }), null);
  assert.equal(faucetAttemptReturn(null, remembered, { outcome }), null, "the caller can separately restore the remembered row");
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

test("a live welcome submission in another tab cannot be replaced", async () => {
  const locks = lockManager();
  let finish;
  let submissions = 0;
  const first = withFaucetSubmission(locks, async () => {
    submissions += 1;
    return new Promise((resolve) => { finish = resolve; });
  });
  assert.equal(await faucetSubmissionBusy(locks), true);
  assert.deepEqual(await withFaucetSubmission(locks, async () => { submissions += 1; }), { acquired: false });
  assert.equal(submissions, 1);
  assert.equal(faucetAskIsUncertain(ask({ provider: null }), await faucetSubmissionBusy(locks)), false);
  finish("queued");
  assert.deepEqual(await first, { acquired: true, value: "queued" });
  assert.equal(await faucetSubmissionBusy(locks), false);
});

test("submission completion wakes another tab without periodic polling", async () => {
  const locks = lockManager();
  let finish;
  const first = withFaucetSubmission(locks, () => new Promise((resolve) => { finish = resolve; }));
  let awakened = false;
  const waiting = waitForFaucetSubmission(locks).then(() => { awakened = true; });
  await Promise.resolve();
  assert.equal(awakened, false);
  finish();
  await first;
  await waiting;
  assert.equal(awakened, true);
  assert.equal(await faucetSubmissionBusy(locks), false);
});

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

test("an abandoned sign-in is restartable regardless of how the wallet was opened", () => {
  // Typed URLs, bookmarks, unrelated tabs and app hand-offs need no local
  // return marker. They also must not change the shared ask into a failure.
  const shared = Object.freeze(ask());
  assert.equal(faucetAskIsUncertain(shared, false), true);
  assert.equal(faucetAskIsUncertain(shared, true), false);
  assert.equal(shared.state, "asked");
  assert.equal(faucetAskIsUncertain({ ...shared, state: "queued" }, false), false);
});

test("shared wake-up locks and unrelated wallet locks do not mean a submission is active", async () => {
  const locks = { request() { throw new Error("probe never submits"); }, query: async () => ({ held: [
    { name: "glass-wallet", mode: "exclusive" },
    { name: FAUCET_SUBMISSION_LOCK, mode: "shared" },
  ] }) };
  assert.equal(await faucetSubmissionBusy(locks), false);
});

test("browsers without Web Locks cannot silently submit an uncoordinated request", async () => {
  let submitted = 0;
  for (const locks of [undefined, null, {}, { request() {} }, { query() {} }]) {
    assert.equal(faucetCoordinationAvailable(locks), false);
    await assert.rejects(withFaucetSubmission(locks, async () => { submitted += 1; }), /Web Locks.*HTTPS/);
    await assert.rejects(faucetSubmissionBusy(locks), /Web Locks.*HTTPS/);
    await assert.rejects(waitForFaucetSubmission(locks), /Web Locks.*HTTPS/);
  }
  assert.equal(submitted, 0, "neither tab can enter preflight or HTTP without a shared lock");
  assert.equal(faucetCoordinationAvailable(lockManager()), true);
});
