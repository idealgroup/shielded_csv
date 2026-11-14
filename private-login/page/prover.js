// The prover, in a hidden frame of the wallet app. The app posts it the ID
// token Google returned; it proves the token (circuits/google_login) and
// posts back the proof and its public values, which are all the faucet is
// sent. The token is used for the proof and nothing else: it is not stored,
// logged or sent anywhere.
//
//   app -> frame   { type: "prove", jwt, nonce, keys }
//   frame -> app   { type: "ready" } once, then { type: "step", step }…,
//                  then { type: "proved", proof, public_inputs }
//                    or { type: "failed", reason, message }
//
// It also checks a proof it is handed, for the app's Find out more: the
// same check the faucet's verifier makes, in the browser.
//
//   app -> frame   { type: "verify", proof, public_inputs }
//   frame -> app   { type: "verified", ok }
import initACVM from "@noir-lang/acvm_js";
import initNoirC from "@noir-lang/noirc_abi";
import acvmUrl from "@noir-lang/acvm_js/web/acvm_js_bg.wasm?url";
import noircUrl from "@noir-lang/noirc_abi/web/noirc_abi_wasm_bg.wasm?url";
import circuitUrl from "../../circuits/google_login/google_login.json?url";
import { circuitInputs, decodeToken } from "../inputs.mjs";
import { prove, verify } from "../prove.mjs";

const app = window.parent;
const post = (message) => app.postMessage(message, location.origin);

// Threads need cross-origin isolation, which the app's server gives this
// frame and the app; without it the prover runs about three times longer.
const threads = () => (globalThis.crossOriginIsolated ? Math.min(navigator.hardwareConcurrency || 1, 8) : 1);
const circuit = () => Promise.all([
  fetch(circuitUrl).then((res) => res.json()),
  initACVM(fetch(acvmUrl)),
  initNoirC(fetch(noircUrl)),
]).then(([compiled]) => compiled);

async function run({ jwt, nonce, keys }) {
  const { header, payload } = decodeToken(jwt);
  // The sign-in this browser started, not one handed to it.
  if (payload.nonce !== nonce) return post({ type: "failed", reason: "expired" });
  // The key list the faucet itself reads: the proof must be under a key the
  // faucet knows, whatever is fetched here.
  const jwks = await fetch(keys).then((res) => res.json());
  const key = jwks.keys.find((k) => k.kid === header.kid);
  if (!key) return post({ type: "failed", reason: "key" });
  const proved = await prove(await circuit(), circuitInputs(jwt, key.n), { threads: threads(), onStep: (step) => post({ type: "step", step }) });
  post({ type: "proved", ...proved });
}

async function check({ proof, public_inputs }) {
  post({ type: "verified", ok: await verify(await circuit(), { proof, public_inputs }, { threads: threads() }) });
}

let started = false;
window.addEventListener("message", (event) => {
  // Only the app that framed this page, on this origin, and only once.
  if (event.origin !== location.origin || event.source !== app || started) return;
  const job = { prove: run, verify: check }[event.data?.type];
  if (!job) return;
  started = true;
  // The message only: never the token or what it holds.
  job(event.data).catch((error) => post({ type: "failed", reason: "error", message: String(error?.message || error) }));
});
post({ type: "ready" });
