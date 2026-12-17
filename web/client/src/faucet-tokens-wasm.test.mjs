import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

// The compiled binding's side of the faucet's claim tokens: the requests a
// sign-in sends derive from the seed, so the same wallet makes the same ones
// after a reload, and a response the published key did not sign is refused.
// The faucet's side, and a whole issue and redeem, are in the Rust tests
// (crates/cli/tests/faucet.rs).
test("WASM token requests are the wallet's own, repeatable, and complete only from signed responses", async () => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  const stores = [new Map(), new Map()];
  let saved = stores[0];
  globalThis.localStorage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  };
  globalThis.fetch = async () => { throw new Error("offline"); };
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", courier: "https://courier.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  // Two valid compressed P-384 points stand in for day keys: the generator
  // and its negation.
  const point = "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7";
  const keys = [{ day: 20771, key: `03${point}` }, { day: 20772, key: `02${point}` }];
  const issuer = "https://faucet.test";

  const wallet = (await ShieldedCsvWallet.create(network)).wallet;
  const asked = wallet.faucet_token_requests(issuer, "github", keys);
  // Two `TokenRequest`s: type 0x0001, a key id byte and a 49-byte point.
  assert.match(asked, /^[0-9a-f]{208}$/);
  assert.equal(asked.slice(0, 4), "0001");
  assert.equal(asked.slice(104, 108), "0001");
  assert.equal(wallet.faucet_token_requests(issuer, "github", keys), asked);
  assert.notEqual(wallet.faucet_token_requests(issuer, "x", keys), asked);
  assert.notEqual(wallet.faucet_token_requests("https://other.test", "github", keys), asked);
  wallet.free();
  const reopened = await ShieldedCsvWallet.open(network);
  assert.equal(reopened.faucet_token_requests(issuer, "github", keys), asked);

  assert.throws(() => reopened.faucet_token_requests(issuer, "github", []), /no token keys/);
  assert.throws(() => reopened.faucet_token_requests(issuer, "github", [{ day: 1, key: "00" }]), /malformed token key/);
  // Responses of the wrong length, and ones no key signed.
  assert.throws(() => reopened.faucet_tokens(issuer, "github", keys, "00"), /malformed/);
  assert.throws(() => reopened.faucet_tokens(issuer, "github", keys, "00".repeat(2 * 145)), /does not verify/);
  reopened.free();

  // Another wallet makes other requests.
  saved = stores[1];
  const other = (await ShieldedCsvWallet.create(network)).wallet;
  assert.notEqual(other.faucet_token_requests(issuer, "github", keys), asked);
  other.free();
});
