// The captcha on wallet creation. Without a faucet a new wallet mints its
// starting coins in the browser (demo.js), so where network.json names
// `captcha` (the wallet server's `/create`, see server.js) Create asks it
// first; past the few wallets a client may make in a day, it answers with an
// ALTCHA proof-of-work challenge, solved here in a worker (captcha-worker.js)
// and sent back. A speed bump for this app alone: `mint` is unbacked demo
// issuance, which any other client can call.

const network = JSON.parse(document.getElementById("network").textContent);
// With a faucet nothing is minted here, and its login limits the claims.
export const CAPTCHA = network.faucet ? null : (network.captcha ?? null);

// Null when the wallet may be made, else the challenge to solve first;
// `solved` is one solved, `{ challenge, solution }`.
export async function askCreate(solved) {
  let answer;
  try {
    const res = await fetch(CAPTCHA, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(solved ?? {}) });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    answer = await res.json();
  } catch {
    throw new Error("Could not reach the server");
  }
  return answer.challenge ?? null;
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
