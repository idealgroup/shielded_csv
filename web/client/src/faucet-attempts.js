// An ask is shared by wallet tabs, but only the tab that left for a sign-in
// can infer that its return without a callback interrupted that attempt.
// Keep its public request record in sessionStorage too, so a callback can
// still be attached when the shared Activity row was removed elsewhere.
export const FAUCET_ATTEMPT_KEY = "shielded_csv_faucet_attempt";
export const FAUCET_SUBMISSION_LOCK = "shielded-csv-faucet-submit";

export function faucetCoordinationAvailable(locks) {
  return typeof locks?.request === "function" && typeof locks?.query === "function";
}

function coordinationUnavailable() {
  return new Error("Faucet requests need Web Locks. Open this wallet over HTTPS in a current browser.");
}

// This lock covers the actual preflight and HTTP submission, not the time
// spent at an external OAuth provider. A tab closing releases it too. When
// this shared primitive is unavailable, refuse before starting preflight;
// a per-tab busy flag cannot protect another tab's in-flight request.
export async function withFaucetSubmission(locks, operation) {
  if (!faucetCoordinationAvailable(locks)) throw coordinationUnavailable();
  return locks.request(FAUCET_SUBMISSION_LOCK, { ifAvailable: true }, async (lock) => (
    lock ? { acquired: true, value: await operation() } : { acquired: false }
  ));
}

export async function faucetSubmissionBusy(locks) {
  if (!faucetCoordinationAvailable(locks)) throw coordinationUnavailable();
  const { held } = await locks.query();
  return held.some((lock) => lock.name === FAUCET_SUBMISSION_LOCK && lock.mode === "exclusive");
}

// A queued shared lock wakes when an exclusive submission finishes, without
// periodically polling. Its callback releases immediately. The caller can
// abort this waiter when its page unmounts or its observed ask changes.
export async function waitForFaucetSubmission(locks, { signal } = {}) {
  if (!faucetCoordinationAvailable(locks)) throw coordinationUnavailable();
  await locks.request(FAUCET_SUBMISSION_LOCK, { mode: "shared", signal }, () => {});
}

// No callback does not prove failure: the sign-in may still be open in
// another tab. An uncertain ask needs an explicit retry/restart affordance.
export function faucetAskIsUncertain(ask, submissionBusy) {
  return Boolean(ask?.state === "asked" && !submissionBusy);
}

export function rememberFaucetAttempt(storage, entry, attempt = crypto.randomUUID()) {
  const remembered = { ...entry, attempt };
  // Failure must reach the caller: it cannot leave for OAuth without a
  // durable return record in this tab.
  storage.setItem(FAUCET_ATTEMPT_KEY, JSON.stringify(remembered));
  return remembered;
}

export function readFaucetAttempt(storage) {
  try {
    const entry = JSON.parse(storage.getItem(FAUCET_ATTEMPT_KEY));
    return entry && !Array.isArray(entry) && typeof entry.attempt === "string" && entry.attempt
      ? entry
      : null;
  } catch {
    return null;
  }
}

export function forgetFaucetAttempt(storage, attempt) {
  if (readFaucetAttempt(storage)?.attempt !== attempt) return false;
  try {
    storage.removeItem(FAUCET_ATTEMPT_KEY);
    return true;
  } catch {
    // Cleanup failure cannot turn an accepted payment request into a
    // refusal. Matching the attempt and its state still guards a return.
    return false;
  }
}

export function ownsFaucetAttempt(entry, remembered) {
  return Boolean(entry?.attempt && remembered?.attempt === entry.attempt);
}

export function faucetAttemptReturn(entry, remembered, { outcome = null, navigationType = "navigate", persisted = false } = {}) {
  if (!ownsFaucetAttempt(entry, remembered)) return null;
  if (outcome && entry.provider) return outcome;
  // A normal navigation may be an unrelated new tab that inherited its
  // opener's sessionStorage. It has not returned from this attempt.
  if (!persisted && navigationType !== "reload" && navigationType !== "back_forward") return null;
  if (entry.state !== "asked") return null;
  return entry.provider
    ? { state: "failed", note: "Sign-in did not finish. Choose a sign-in to try again." }
    : { state: "interrupted", note: "Welcome submission was interrupted. Retry to check the same request." };
}
