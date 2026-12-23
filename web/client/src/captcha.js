// The captcha on wallet creation. Where network.json names `captcha` (the
// wallet server's `/create`, see server.js), a new wallet asks it first;
// past a client's first, it answers with an ALTCHA proof-of-work challenge
// whose work doubles with each further wallet (create-handler.js), solved
// here in workers (captcha-worker.js) and sent back; with a faucet, a client
// past its caps on new welcomes is refused (`limit`). A speed bump only: `mint` is unbacked
// demo issuance any other client can call, and a script solves the
// challenge as well as this page.
//
// Without a faucet a new wallet mints its starting coins in the browser
// (demo.js), so Create waits for the server's leave (`GATED`). With one,
// nothing is minted here: the wallet is made at once, and the server, once
// it lets a new wallet through, has the faucet pay its request a welcome
// (`welcome`).

import { busyRetry, faucetReceipt } from "./get-coins.js";
import { isRestarting, restartingError } from "./maintenance.js";

const network = JSON.parse(document.getElementById("network").textContent);
export const CAPTCHA = network.captcha ?? null;
// Whether Create waits for the server before it makes the wallet.
export const GATED = Boolean(CAPTCHA && !network.faucet);

// Welcome endpoints share the configured app-server origin and path prefix.
const welcomeBase = CAPTCHA ? new URL(CAPTCHA, location.href) : null;
export const WELCOME_RETRY = welcomeBase ? new URL("welcome-retry", welcomeBase).href : null;
export const WELCOME_STATUS = welcomeBase ? new URL("welcome-status", welcomeBase).href : "/welcome-status";

// The server response, including a creation challenge or welcome result;
// `solved` is one solved, `{ challenge, solution }`, and `request` the new
// wallet's request for the faucet's welcome.
const WELCOME_FAILURES = {
  disabled: "Getting coins is not configured on this network.",
  request: "This faucet cannot pay this wallet request. Check the wallet network and courier.",
  empty: "The faucet has no coins available for a new welcome. Wait for it to be refilled.",
  full: "The faucet queue is full. Wait for a slot to become available.",
  unavailable: "The faucet is unavailable. Try again after it reconnects.",
  // The app server's own refusal: the client is at its caps (create-handler.js).
  limit: "Too many new wallets from this network. Try again later.",
};

function welcomeFailure(reason) {
  const error = new Error(WELCOME_FAILURES[reason] ?? "The faucet did not accept the request.");
  error.reason = reason;
  error.permanent = reason === "disabled" || reason === "request";
  return error;
}

async function createAnswer(solved, request, url = CAPTCHA) {
  let res, answer;
  try {
    ({ res, answer } = await busyRetry(async () => {
      const res = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ...solved, request }), signal: AbortSignal.timeout(15000) });
      return { res, answer: await res.json() };
    }));
  } catch {
    throw new Error("Could not reach the server");
  }
  if (isRestarting(res, answer)) throw restartingError();
  if (res.status === 429) throw new Error("The server is busy. Try again in a minute.");
  if (!answer || typeof answer !== "object" || Array.isArray(answer)) {
    throw new Error("Could not reach the server");
  }
  // Known structured refusals are useful even when the app server uses 4xx/5xx.
  // Unrecognized HTTP failures remain transport errors, not arbitrary text.
  if (!res.ok && (answer.welcome !== false || !Object.hasOwn(WELCOME_FAILURES, answer.error))) {
    throw new Error("Could not reach the server");
  }
  return answer;
}

// Null when creation is allowed, otherwise the challenge to solve.
export async function askCreate(solved, request) {
  return (await createAnswer(solved, request)).challenge ?? null;
}

// `{ challenge, solution }`, once workers have solved `challenge`: up to
// four, each trying every fourth counter, until the challenge expires, since
// a client that has asked for many welcomes is given long ones. Each worker
// holds a quarter of the counters, so one that fails (out of memory on a
// small phone, say) fails the solve rather than leaving the rest searching
// for an answer that may be its, and so does one that cannot be started,
// stopping those already started. A challenge already expired (one left on
// the Verify prompt, say) fails at once: the server would refuse its answer.
export function solve(challenge) {
  const expiresAt = challenge.parameters?.expiresAt;
  if (expiresAt !== undefined && expiresAt * 1000 <= Date.now()) return Promise.reject(new Error("Could not verify"));
  const count = Math.min(4, Math.max(1, globalThis.navigator?.hardwareConcurrency || 1));
  const workers = [];
  let expiry;
  return new Promise((resolve, reject) => {
    const fail = () => reject(new Error("Could not verify"));
    if (expiresAt !== undefined) expiry = setTimeout(fail, expiresAt * 1000 - Date.now());
    // Built inside the promise, so a worker that cannot be started rejects
    // it rather than throwing, and `finally` stops the ones that were.
    try {
      for (let i = 0; i < count; i++) workers.push(new Worker(CAPTCHA_WORKER_URL));
    } catch {
      return fail();
    }
    workers.forEach((worker, i) => {
      worker.onmessage = ({ data }) => (data?.counter === undefined ? fail() : resolve({ challenge, solution: data }));
      worker.onerror = fail;
      worker.postMessage({ type: "work", challenge, counterStart: i, counterStep: count, timeout: 0 });
    });
  }).finally(() => {
    clearTimeout(expiry);
    workers.forEach((worker) => worker.terminate());
  });
}

// The server's answer once every challenge it asks for is solved: it may
// ask again when the work required rose while one was being solved.
async function admitted(request, recheck, url) {
  let answer = await createAnswer(undefined, request, url);
  for (let round = 0; answer.challenge && round < 3; round++) {
    answer = await createAnswer(await solved(answer.challenge, recheck), request, url);
  }
  return answer;
}

async function solved(challenge, recheck) {
  const answer = await solve(challenge);
  await recheck?.();
  return answer;
}

// Ask the server to have the faucet welcome a wallet just made, paying
// `request`, solving the challenge first when it asks for one: a wallet
// already made has nothing to wait for, so no one is asked to tap.
// Callers tracking exact payment targets opt into details; older callers
// retain the status-string result.
// `recheck` runs once the challenge is solved, before the POST that carries
// the solution and authorizes the payment: solving takes a while, and the
// wallet `request` pays may have changed meanwhile. It throws to stop.
export async function welcome(request, { details = false, recheck = null } = {}) {
  const answer = await admitted(request, recheck, CAPTCHA);
  if (answer.welcome !== true) throw welcomeFailure(answer.error);
  const receipt = faucetReceipt(answer);
  return details ? receipt : receipt.payment_status;
}

// Retries always solve a challenge; one the faucet answers with a new
// payout counts like a wallet creation.
export async function retryWelcome(request, { details = false, recheck = null } = {}) {
  if (!WELCOME_RETRY) throw welcomeFailure("disabled");
  const answer = await admitted(request, recheck, WELCOME_RETRY);
  if (answer.welcome !== true) throw welcomeFailure(answer.error);
  const receipt = faucetReceipt(answer);
  return details ? receipt : receipt.payment_status;
}
