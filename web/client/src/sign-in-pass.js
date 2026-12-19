// The sign-in pass. A faucet with `[faucet] sign_in_pass` (its `/status`
// says `sign_in_pass: true`) starts a campaign sign-in only with a one-time
// pass, which the wallet server hands out at `/sign-in-pass` once this
// browser has done the proof of work it asks of a sign-in: none for an
// address's first, then more for each further sign-in from the same address
// or network, and more still from a hosting provider, VPN or Tor exit
// (create-handler.js). The faucet page asks for it on its own origin, which
// routes that path to the wallet server, then starts the login with
// `&pass=…`. A pass is good for one login, for ten minutes; one refused
// (`?faucet=pass`) is replaced by choosing the sign-in again.
import { busyRetry } from "./get-coins.js";

const UNAVAILABLE = "Could not check this browser for sign-in. Try again in a minute.";

// A pass from the wallet server at `url`, solving each challenge it asks
// with `solve` (captcha.js), or null where it gives none (no faucet behind
// it, or the faucet asks for none).
export async function signInPass({ url = "/sign-in-pass", solve, fetch = globalThis.fetch }) {
  const ask = async (solved) => {
    let res, answer;
    try {
      ({ res, answer } = await busyRetry(async () => {
        const res = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify(solved ?? {}), cache: "no-store", signal: AbortSignal.timeout(15000) });
        return { res, answer: await res.json().catch(() => null) };
      }));
    } catch {
      throw new Error(UNAVAILABLE);
    }
    if (res.status === 429) throw new Error("The server is busy. Try again in a minute.");
    if (!res.ok || !answer || typeof answer !== "object") throw new Error(UNAVAILABLE);
    return answer;
  };
  let answer = await ask();
  // The work asked may rise while a challenge is solved: asked again, a few
  // times at most.
  for (let round = 0; answer.challenge && round < 3; round++) answer = await ask(await solve(answer.challenge));
  if (answer.challenge) throw new Error(UNAVAILABLE);
  if (answer.pass === null) return null;
  if (typeof answer.pass !== "string" || !answer.pass) throw new Error(UNAVAILABLE);
  return answer.pass;
}

// `href`, a login address at `faucet`, with a sign-in pass added where the
// faucet's status asks for one; `onChecking` is told before the work
// starts. Throws, with a message for the page, when the faucet or the
// wallet server cannot be reached.
export async function withSignInPass(href, { faucet, url = "/sign-in-pass", solve, onChecking = () => {}, fetch = globalThis.fetch }) {
  let status;
  try {
    const res = await fetch(`${faucet.replace(/\/$/, "")}/status`, { cache: "no-store", signal: AbortSignal.timeout(15000) });
    status = res.ok ? await res.json() : null;
  } catch {}
  if (!status || typeof status !== "object") throw new Error("The faucet is unavailable. Try again after it reconnects.");
  if (status.sign_in_pass !== true) return href;
  onChecking();
  const pass = await signInPass({ url, solve, fetch });
  if (pass === null) return href;
  const target = new URL(href);
  target.searchParams.set("pass", pass);
  return target.href;
}
