// The private Google sign-in's proving page (docs/wallet.md, Faucet).
//
// The wallet app sends the browser to Google with a nonce from the faucet,
// and Google sends it back here with an ID token in the URL fragment, which
// no server sees. This page proves it holds such a token
// (circuits/google_login), sends the faucet the proof and the wallet's token
// requests, and returns to the app, which fetches the tokens as after any
// sign-in. The token is used for the proof and nothing else: it is not
// stored, logged or sent anywhere, and the fragment is dropped from the
// address at once.
import initACVM from "@noir-lang/acvm_js";
import initNoirC from "@noir-lang/noirc_abi";
import acvmUrl from "@noir-lang/acvm_js/web/acvm_js_bg.wasm?url";
import noircUrl from "@noir-lang/noirc_abi/web/noirc_abi_wasm_bg.wasm?url";
import circuitUrl from "../../circuits/google_login/google_login.json?url";
import { circuitInputs, decodeToken } from "../inputs.mjs";
import { prove } from "../prove.mjs";

// What the app left for this sign-in (web/client/src/get-coins.js):
// `{ faucet, keys, tokens, nonce, expiry }`, `keys` being where the faucet
// reads Google's signing keys.
export const PENDING = "glass_private_login";
const STEPS = { witness: "Reading the sign-in…", prover: "Starting the prover…", proof: "Proving your sign-in…" };

const show = (title, detail) => {
  document.getElementById("title").textContent = title;
  if (detail !== undefined) document.getElementById("detail").textContent = detail;
};
// Back to the app with the sign-in's outcome, as a login's redirect gives it.
const back = (outcome, next) => {
  const query = new URLSearchParams({ faucet: outcome });
  if (outcome === "issued") query.set("provider", "google-private");
  if (next) query.set("next", String(next));
  location.replace(`/?${query}`);
};

async function run() {
  const fragment = new URLSearchParams(location.hash.slice(1));
  history.replaceState(null, "", location.pathname);
  const pending = JSON.parse(sessionStorage.getItem(PENDING) || "null");
  sessionStorage.removeItem(PENDING);
  const jwt = fragment.get("id_token");
  if (fragment.get("error") || !jwt) return back(fragment.get("error") ? "denied" : "expired");
  if (!pending) return back("expired");

  const { header, payload } = decodeToken(jwt);
  // The sign-in this browser started, not one handed to it.
  if (payload.nonce !== pending.nonce) return back("expired");
  // The key list the faucet itself reads: the proof must be under a key
  // the faucet knows, whatever this page fetched.
  const jwks = await fetch(pending.keys).then((res) => res.json());
  const key = jwks.keys.find((k) => k.kid === header.kid);
  if (!key) throw new Error("The sign-in was signed with a key Google does not publish.");

  const [circuit] = await Promise.all([
    fetch(circuitUrl).then((res) => res.json()),
    initACVM(fetch(acvmUrl)),
    initNoirC(fetch(noircUrl)),
  ]);
  // Threads need cross-origin isolation; without it the proof takes longer.
  const threads = globalThis.crossOriginIsolated ? Math.min(navigator.hardwareConcurrency || 1, 8) : 1;
  const proved = await prove(circuit, circuitInputs(jwt, key.n), { threads, onStep: (step) => show(STEPS[step]) });

  show("Getting coins…");
  const res = await fetch(`${pending.faucet.replace(/\/$/, "")}/private/google/join`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ tokens: pending.tokens, expiry: pending.expiry, ...proved }),
  });
  const answer = await res.json().catch(() => null);
  const known = ["issued", "claimed", "expired", "request"];
  back(known.includes(answer?.outcome) ? answer.outcome : "failed", answer?.next);
}

run().catch((error) => {
  // The message only: never the token or what it holds.
  show("Could not sign in", error?.message || "Try again from the wallet.");
  document.getElementById("back").hidden = false;
});
