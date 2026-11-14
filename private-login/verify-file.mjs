// Check a sign-in proof saved from the wallet's Find out more:
//
//   node verify-file.mjs glass-sign-in-proof.json
//
// Says whether the proof verifies under the circuit in
// circuits/google_login, and what it shows in public. It does not say the
// key is one of Google's or that the nonce was the faucet's: the faucet
// checks those when the proof is presented.
import fs from "node:fs";
import { readPublicInputs } from "./inputs.mjs";
import { createVerifier } from "./verifier.mjs";

const file = process.argv[2];
if (!file) {
  console.error("usage: node verify-file.mjs <proof.json>");
  process.exit(64);
}
const { proof, public_inputs } = JSON.parse(fs.readFileSync(file, "utf8"));
const verifier = await createVerifier();
const ok = await verifier.verify(proof, public_inputs);
await verifier.destroy();
const shown = readPublicInputs(public_inputs);
console.log(ok ? "The proof verifies." : "The proof does NOT verify.");
if (shown) {
  console.log(`  signed for the app  ${shown.aud}`);
  console.log(`  one-time number     ${shown.nonce}`);
  console.log(`  signing key         ${shown.modulus.slice(0, 16)}… (${shown.modulus.length * 4} bits)`);
  console.log(`  account tag         ${shown.nullifier}`);
}
process.exit(ok ? 0 : 1);
