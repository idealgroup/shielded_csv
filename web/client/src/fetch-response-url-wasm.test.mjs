import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";

// A host's own fetch (a wrapper, a mock) can answer with a Response it
// built, whose `url` is empty. The compiled wallet reads such an answer as
// any other: it never reads the response's URL, so the call settles and
// nothing is thrown outside it.
test("WASM reads an answer whose Response has no URL, and its call settles", async () => {
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  const uncaught = [];
  const onUncaught = (error) => uncaught.push(error);
  process.on("uncaughtException", onUncaught);
  process.on("unhandledRejection", onUncaught);
  const nativeFetch = globalThis.fetch;
  const asked = [];
  globalThis.fetch = async (request) => {
    asked.push(request.method);
    const answer = new Response("unavailable", { status: 503 });
    assert.equal(answer.url, "");
    return answer;
  };
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
    const network = {
      publisher: "http://publisher.invalid", courier: "http://courier.invalid", chain: "local",
      publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100,
    };
    const settled = await Promise.race([
      GlassWallet.gift_status(network, GlassWallet.gift_secret()).then(() => "resolved", () => "rejected"),
      new Promise((resolve) => nativeTimeout(() => resolve("unsettled"), 5000)),
    ]);
    assert.notEqual(settled, "unsettled");
    assert.ok(asked.length > 0, "the call asked a service");
    await new Promise((resolve) => nativeTimeout(resolve, 50));
    assert.deepEqual(uncaught, []);
  } finally {
    process.off("uncaughtException", onUncaught);
    process.off("unhandledRejection", onUncaught);
    globalThis.fetch = nativeFetch;
    globalThis.setTimeout = nativeTimeout;
  }
});
