import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import { circuitInputs, readPublicInputs, PUBLIC_INPUTS, MAX_AUD, MAX_NONCE } from "../inputs.mjs";
import { prove, verify } from "../prove.mjs";
import { CIRCUIT, createVerifier, serve } from "../verifier.mjs";
import { testKey, testToken } from "./token.mjs";

const circuit = JSON.parse(fs.readFileSync(CIRCUIT));
const AUD = "407408718192-abcdefghijklmnopqrstuvwxyz012345.apps.googleusercontent.com";
const NONCE = "0smxgYwFQo24WdPW0TqqIzDGYA9oGXVJFkx09emVGOg";
const key = testKey();
const threads = 4;

// A public BoundedVec: the storage, then the length.
const readVec = (fields, max) => Buffer.from(fields.slice(0, Number(BigInt(fields[max]))).map((f) => Number(BigInt(f)))).toString();
const modulusOf = (fields) => fields.slice(0, 18).reduce((n, limb, i) => n | (BigInt(limb) << BigInt(120 * i)), 0n);

test("a proof of a signed token verifies, shows only the key, client, nonce and nullifier, and binds them", async () => {
  const verifier = await createVerifier({ circuit, threads });
  const server = await serve(verifier, 0);
  const url = `http://127.0.0.1:${server.address().port}`;
  const ask = async (body) => (await fetch(`${url}/verify`, { method: "POST", body: JSON.stringify(body) })).json();
  try {
    const token = testToken(key, { aud: AUD, nonce: NONCE });
    const proved = await prove(circuit, circuitInputs(token, key.modulus), { threads });
    const fields = proved.public_inputs;
    assert.equal(fields.length, PUBLIC_INPUTS);
    assert.equal(modulusOf(fields), BigInt("0x" + Buffer.from(key.modulus, "base64url").toString("hex")));
    assert.equal(readVec(fields.slice(18, 18 + MAX_AUD + 1), MAX_AUD), AUD);
    assert.equal(readVec(fields.slice(18 + MAX_AUD + 1, PUBLIC_INPUTS - 1), MAX_NONCE), NONCE);
    const nullifier = fields.at(-1);
    assert.deepEqual(await ask(proved), { ok: true });
    // The service computes the same nullifier from the account id alone,
    // which is how the faucet's ordinary Google login names the account.
    const tag = async (sub) => fetch(`${url}/nullifier`, { method: "POST", body: JSON.stringify({ sub }) });
    assert.deepEqual(await (await tag("110169484474386276334")).json(), { nullifier });
    assert.notEqual((await (await tag("110169484474386276335")).json()).nullifier, nullifier);
    for (const bad of ["", "x".repeat(33), 5, null]) assert.equal((await tag(bad)).status, 400);
    // The same values as a reader of the proof sees them, and the check
    // the wallet's Find out more makes in the browser.
    assert.deepEqual(readPublicInputs(fields), { modulus: modulusOf(fields).toString(16), aud: AUD, nonce: NONCE, nullifier });
    assert.equal(readPublicInputs(fields.slice(1)), null);
    assert.equal(await verify(circuit, proved, { threads }), true);
    assert.equal(await verify(circuit, { ...proved, public_inputs: [...fields.slice(0, -1), "0x01"] }, { threads }), false);

    // Any public value changed: the proof no longer verifies.
    for (const index of [0, 18, 18 + MAX_AUD, 18 + MAX_AUD + 1, PUBLIC_INPUTS - 1]) {
      const changed = [...fields];
      changed[index] = "0x" + (BigInt(changed[index]) ^ 1n).toString(16);
      assert.deepEqual(await ask({ ...proved, public_inputs: changed }), { ok: false }, `public value ${index}`);
    }
    // A damaged proof, and malformed bodies.
    const damaged = Buffer.from(proved.proof, "base64");
    damaged[100] ^= 1;
    assert.deepEqual(await ask({ ...proved, proof: damaged.toString("base64") }), { ok: false });
    assert.deepEqual(await ask({ ...proved, proof: "" }), { ok: false });
    assert.deepEqual(await ask({ ...proved, public_inputs: fields.slice(1) }), { ok: false });
    assert.deepEqual(await ask({ proof: proved.proof }), { ok: false });

    // The same account gives the same nullifier under another nonce, and
    // another account another.
    const again = await prove(circuit, circuitInputs(testToken(key, { aud: AUD, nonce: "another-nonce" }), key.modulus), { threads });
    assert.equal(again.public_inputs.at(-1), nullifier);
    assert.deepEqual(await ask(again), { ok: true });
    const other = await prove(circuit, circuitInputs(testToken(key, { aud: AUD, nonce: NONCE, sub: "110169484474386276335" }), key.modulus), { threads });
    assert.notEqual(other.public_inputs.at(-1), nullifier);

    // Written for the faucet's own test of how it reads these values
    // (crates/cli/src/faucet/private_google.rs), when asked to.
    if (process.env.WRITE_FIXTURE) {
      fs.writeFileSync(new URL("./public-inputs.fixture.json", import.meta.url),
        JSON.stringify({ modulus: key.modulus, aud: AUD, nonce: NONCE, public_inputs: fields }, null, 1) + "\n");
    }
  } finally {
    server.close();
    await verifier.destroy();
  }
});

test("a token the circuit's checks reject cannot be proved", async () => {
  const inputs = (options, signer = key) => circuitInputs(testToken(signer, { aud: AUD, nonce: NONCE, ...options }), key.modulus);
  // Not Google's issuer.
  await assert.rejects(prove(circuit, inputs({ iss: "https://accounts.example.com" }), { threads }));
  // Signed by another key than the public modulus.
  await assert.rejects(prove(circuit, inputs({}, testKey()), { threads }));
  // The public audience or nonce is not the token's.
  const lied = inputs({});
  lied.nonce = { storage: [...Buffer.from("x".repeat(43)), 0], len: 43 };
  await assert.rejects(prove(circuit, lied, { threads }));
  // Decoding from anywhere but the byte after the dot.
  const shifted = inputs({});
  shifted.base64_decode_offset += 4;
  await assert.rejects(prove(circuit, shifted, { threads }));
});
