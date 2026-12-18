import assert from "node:assert/strict";
import test from "node:test";
import { loadMorps } from "../dist/engine.js";

test("a MORPS module receives its public directory once per family", async () => {
  const installed = [];
  const wallet = { load_prover() {}, set_morps_keys: (bytes) => installed.push(bytes.length) };
  const network = { morps_key: "ab".repeat(32) };
  const unexpected = () => assert.fail("unexpected read");
  await assert.rejects(loadMorps(wallet, {}, unexpected), /MORPS/);
  await loadMorps({ test_mock_proofs: () => true }, {}, unexpected);
  await assert.rejects(loadMorps({}, network, unexpected), /MORPS/);
  await assert.rejects(loadMorps(wallet, network, async () => { throw new Error("missing"); }), /missing/);
  await loadMorps(wallet, network, async () => new Uint8Array(4));
  await loadMorps(wallet, network, unexpected);
  await loadMorps(wallet, { morps_key: "cd".repeat(32) }, async () => new Uint8Array(8));
  assert.deepEqual(installed, [4, 8]);
});

test("the SDK checks the installed family before keyfile calls and retries a refused directory", async () => {
  const network = { morps_key: "ab".repeat(32) };
  let correct;
  const wallet = {
    set_morps_keys(bytes) { correct = bytes[0] === 1; },
    load_prover() { if (!correct) throw new Error("wrong MORPS family"); },
  };
  await assert.rejects(loadMorps(wallet, network, async () => Uint8Array.of(0)), /wrong MORPS family/);
  await loadMorps(wallet, network, async () => Uint8Array.of(1));
  assert.equal(correct, true);
});
