import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";
// Exercise the actual compiled binding, with a browser-storage shim and a
// controlled courier response. No external service or funded wallet is used.
test("WASM marks only typed service verdicts as terminal gift errors", async () => {
  class BrowserWindow {
    static [Symbol.hasInstance](value) { return value === globalThis; }
  }
  globalThis.Window = BrowserWindow;
  globalThis.window = globalThis;
  const saved = new Map();
  globalThis.localStorage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
    removeItem: (key) => saved.delete(key),
  };
  // Browser deadline timers need not keep this Node test process alive.
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  let rejectCourier = false;
  globalThis.fetch = async (request) => {
    const response = rejectCourier ? new Response("already received; holds no coin", { status: 503 }) : Response.json({ lists: [] });
    Object.defineProperty(response, "url", { value: request.url });
    return response;
  };
  await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", courier: "https://courier.invalid", chain: "local", uniqueness_window: 200, max_anchor_age: 100 };
  const made = await GlassWallet.create(network);
  const request = await made.wallet.new_request();
  // The courier's lists are sealed to each mailbox's key, which a test
  // cannot make: a reply that does not open is a plain failure, not a verdict.
  await assert.rejects(GlassWallet.sweep_gift(network, "01".repeat(16), request, 0), (e) => e.giftCode === undefined && e.message.includes("malformed"));
  rejectCourier = true;
  await assert.rejects(GlassWallet.sweep_gift(network, "01".repeat(16), request, 0), (e) => e.giftCode === undefined && e.message.includes("already received"));
  made.wallet.free();
});
