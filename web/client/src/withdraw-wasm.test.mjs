import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";
import { MAX_BRIDGE_STATUS_BYTES, createWithdrawRails } from "./withdraw.js";

// Withdraw is offered by the compiled wallet's own reading of the bridge's
// status, as client-wallet.js wires it: a Lightning URL the wallet refuses
// for both routes stops Withdraw, where a non-empty string would not.
test("WASM: Withdraw is offered only for a status the wallet accepts", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const full = {
    bridge: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
    lightning: "https://pay.test/payout",
    depth: 1,
    scripts: ["p2wpkh", "p2tr"],
    min_value: 800,
  };
  const railsFor = (status) => createWithdrawRails({
    url: "https://bridge.test",
    fetch: async () => new Response(JSON.stringify(status)),
    usable: async (body) => ShieldedCsvWallet.usable_bridge_status(body),
  });
  for (const [name, status, available] of [
    ["a usable status", full, true],
    ["a Lightning URL with no host", { ...full, lightning: "https://#payout" }, false],
    ["a Lightning URL a browser cannot parse", { ...full, lightning: "http://[1:2]/payout" }, false],
    ["an IPv4 address out of range", { ...full, lightning: "http://256.0.0.1/payout" }, false],
    ["no bridge key", { ...full, bridge: undefined }, false],
    ["a policy that does not parse", { ...full, scripts: ["p2xx"] }, false],
  ]) {
    const rails = railsFor(status);
    await rails.check();
    assert.equal(rails.available, available, name);
    assert.equal(rails.configured, true, name);
  }
});

// The browser reads a status only as far as the wallet does
// (`MAX_BRIDGE_STATUS_BYTES`, `MAX_RESPONSE_BYTES` in the wallet): the
// compiled wallet takes a status of exactly that many bytes and refuses one
// byte more, so the two bounds agree.
test("WASM: the wallet reads a status as far as the browser does", async () => {
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const full = JSON.stringify({
    bridge: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
    lightning: "https://pay.test/payout",
    depth: 1,
    scripts: ["p2tr"],
    min_value: 800,
  });
  const padded = (length) => `${full.slice(0, -1)}${" ".repeat(length - full.length)}}`;
  assert.equal(ShieldedCsvWallet.usable_bridge_status(padded(MAX_BRIDGE_STATUS_BYTES)), true);
  assert.equal(ShieldedCsvWallet.usable_bridge_status(padded(MAX_BRIDGE_STATUS_BYTES + 1)), false);
});
