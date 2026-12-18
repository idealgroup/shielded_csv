import assert from "node:assert/strict";
import test from "node:test";
import { loadMorps } from "../dist/engine.js";

test("a MORPS module receives its public directory once per family", async () => {
  const installed = [];
  const wallet = { set_morps_keys: (bytes) => installed.push(bytes.length) };
  const network = { morps_key: "ab".repeat(32) };
  const unexpected = () => assert.fail("unexpected read");
  await loadMorps(wallet, {}, unexpected);
  await assert.rejects(loadMorps({}, network, unexpected), /MORPS/);
  await assert.rejects(loadMorps(wallet, network, async () => { throw new Error("missing"); }), /missing/);
  await loadMorps(wallet, network, async () => new Uint8Array(4));
  await loadMorps(wallet, network, unexpected);
  await loadMorps(wallet, { morps_key: "cd".repeat(32) }, async () => new Uint8Array(8));
  assert.deepEqual(installed, [4, 8]);
});
