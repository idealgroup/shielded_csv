// The captcha on wallet creation. Where network.json names `captcha` (the
// wallet server's `/create`, see server.js), a new wallet asks it first;
// past the few wallets a client may make in a day, it answers with an
// ALTCHA proof-of-work challenge, solved here in a worker
// (captcha-worker.js) and sent back. A speed bump only: `mint` is unbacked
// demo issuance any other client can call, and a script solves the
// challenge as well as this page.
//
// Without a faucet a new wallet mints its starting coins in the browser
// (demo.js), so Create waits for the server's leave (`GATED`). With one,
// nothing is minted here: the wallet is made at once, and the server, once
// it lets a new wallet through, has the faucet pay its request a welcome
// (`welcome`).

import { faucetReceipt } from "./get-coins.js";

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
    res = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ...solved, request }), signal: AbortSignal.timeout(15000) });
    answer = await res.json();
  } catch {
    throw new Error("Could not reach the server");
  }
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

// `{ challenge, solution }`, once a worker has solved `challenge`.
export function solve(challenge) {
  const worker = new Worker(CAPTCHA_WORKER_URL);
  return new Promise((resolve, reject) => {
    worker.onmessage = ({ data }) => (data?.counter === undefined ? reject(new Error("Could not verify")) : resolve({ challenge, solution: data }));
    worker.onerror = () => reject(new Error("Could not verify"));
    worker.postMessage({ type: "work", challenge });
  }).finally(() => worker.terminate());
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
  let answer = await createAnswer(undefined, request);
  if (answer.challenge) answer = await createAnswer(await solved(answer.challenge, recheck), request);
  if (answer.welcome !== true) throw welcomeFailure(answer.error);
  const receipt = faucetReceipt(answer);
  return details ? receipt : receipt.payment_status;
}

// Retries always solve a challenge and never spend a free wallet creation.
export async function retryWelcome(request, { details = false, recheck = null } = {}) {
  if (!WELCOME_RETRY) throw welcomeFailure("disabled");
  let answer = await createAnswer(undefined, request, WELCOME_RETRY);
  if (answer.challenge) answer = await createAnswer(await solved(answer.challenge, recheck), request, WELCOME_RETRY);
  if (answer.welcome !== true) throw welcomeFailure(answer.error);
  const receipt = faucetReceipt(answer);
  return details ? receipt : receipt.payment_status;
}
