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

const network = JSON.parse(document.getElementById("network").textContent);
export const CAPTCHA = network.captcha ?? null;
// Whether Create waits for the server before it makes the wallet.
export const GATED = Boolean(CAPTCHA && !network.faucet);

// The app server’s separate welcome retry endpoint.
export const WELCOME_RETRY = CAPTCHA ? new URL("welcome-retry", new URL(CAPTCHA, location.href)).href : null;

// The server response, including a creation challenge or welcome result;
// `solved` is one solved, `{ challenge, solution }`, and `request` the new
// wallet's request for the faucet's welcome.
async function createAnswer(solved, request, url = CAPTCHA) {
  let answer;
  try {
    const res = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ...solved, request }), signal: AbortSignal.timeout(15000) });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    answer = await res.json();
  } catch {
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

// Ask the server to have the faucet welcome a wallet just made, paying
// `request`, solving the challenge first when it asks for one: a wallet
// already made has nothing to wait for, so no one is asked to tap.
export async function welcome(request) {
  let answer = await createAnswer(undefined, request);
  if (answer.challenge) answer = await createAnswer(await solve(answer.challenge), request);
  if (answer.welcome !== true) throw new Error("The faucet could not queue coins. Try again in a minute.");
}

// Retries always solve a challenge and never spend a free wallet creation.
export async function retryWelcome(request) {
  let answer = await createAnswer(undefined, request, WELCOME_RETRY);
  if (answer.challenge) answer = await createAnswer(await solve(answer.challenge), request, WELCOME_RETRY);
  if (answer.welcome !== true) throw new Error("The faucet could not queue coins. Refresh faucet status before retrying.");
}
