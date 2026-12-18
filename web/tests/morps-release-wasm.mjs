// Run after the production web build, before building the Mock WASM test fixtures.
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../client/pkg/glass_wallet.js";

test("the release wallet requires the pinned MORPS family and rejects Mock proofs", async () => {
  const { network: config } = JSON.parse(await fs.readFile(new URL("../dist/sdk/manifest.json", import.meta.url), "utf8"));
  const network = {
    publisher: "http://publisher.invalid", chain: "local", uniqueness_window: 200, max_anchor_age: 100,
    publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
  };
  const mock = await fs.readFile(new URL("../../crates/wallet/tests/fixtures/pending-format56-no-sent.bin", import.meta.url));
  await init({ module_or_path: await fs.readFile(new URL("../client/pkg/glass_wallet_bg.wasm", import.meta.url)) });
  assert.equal(GlassWallet.test_mock_proofs, undefined);
  assert.equal(GlassWallet.prototype.mint, undefined);
  assert.throws(() => GlassWallet.load_prover(network), /morps_key/);
  network.morps_key = config.morps_key;
  assert.throws(() => GlassWallet.load_prover(network), /key directory/);
  GlassWallet.set_morps_keys(await fs.readFile(new URL("../dist/morps-keys.bin", import.meta.url)));
  assert.throws(() => GlassWallet.load_prover({ ...network, morps_key: "00".repeat(32) }), /key directory/);
  GlassWallet.load_prover(network);
  assert.throws(() => GlassWallet.checked_keyfile(network, mock, true), /different proof system/);
});
