import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { GlassWallet } from "../pkg/glass_wallet.js";

// A host's own fetch (a wrapper, a mock) can answer with a Response it
// built, whose `url` is empty. The compiled wallet reads such an answer as
// any other: it never reads the response's URL. Whatever else a host's fetch
// answers or throws, the call settles with an error and nothing is thrown
// outside it; a URL with no host fails before fetch is called; and a request
// that outlives its deadline has its fetch aborted and its body's read
// cancelled.
test("WASM settles every call whatever a host's fetch answers", async () => {
  const nativeTimeout = globalThis.setTimeout;
  // The wallet's 30 s request deadline, shortened so a test can reach it.
  let deadlineMs = 30_000;
  globalThis.setTimeout = (handler, ms, ...args) => {
    const timer = nativeTimeout(handler, ms === 30_000 ? deadlineMs : ms, ...args);
    timer.unref();
    return timer;
  };
  const uncaught = [];
  const onUncaught = (error) => uncaught.push(error);
  process.on("uncaughtException", onUncaught);
  process.on("unhandledRejection", onUncaught);
  const nativeFetch = globalThis.fetch;
  let asked = [];
  const answering = (answer) => (request) => {
    asked.push(request);
    return answer(request);
  };
  try {
    await init({ module_or_path: await fs.readFile(new URL("../pkg/glass_wallet_bg.wasm", import.meta.url)) });
    const network = {
      publisher: "http://publisher.invalid", courier: "http://courier.invalid", chain: "local",
      publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100,
    };
    // Without proof services, the gift's status is asked of its courier
    // alone.
    const settle = (on = network) => Promise.race([
      GlassWallet.gift_status(on, GlassWallet.gift_secret()).then(() => "resolved", (error) => `rejected: ${error}`),
      new Promise((resolve) => nativeTimeout(() => resolve("unsettled"), 5000)),
    ]);
    const settles = async (label) => {
      asked = [];
      const settled = await settle();
      assert.notEqual(settled, "unsettled", label);
      assert.match(settled, /^rejected: /, label);
      assert.doesNotMatch(settled, /\n|    at /, label);
      assert.ok(asked.length > 0, `${label}: the call asked a service`);
      return settled;
    };

    globalThis.fetch = answering(async () => {
      const answer = new Response("unavailable", { status: 503 });
      assert.equal(answer.url, "");
      return answer;
    });
    await settles("a Response without a URL");

    // Other odd answers of a host's fetch settle the call too: none, a
    // Response another call has read, a throw, and a rejection, whose
    // message is the transport's own rather than the error's stack.
    const shared = new Response("unavailable", { status: 503 });
    const odd = [async () => undefined, async () => shared, async () => shared, () => { throw new Error("offline"); }, async () => { throw new TypeError("fetch failed"); }];
    for (const answer of odd) {
      globalThis.fetch = answering(answer);
      await settles("an odd answer");
    }
    assert.match(await settles("a rejection"), /error sending request/);

    // A proof service's URL with no host fails before fetch is called:
    // fetch would resolve a relative one against the page and read a
    // `data:` or `blob:` one itself.
    globalThis.fetch = answering(async () => new Response("unavailable", { status: 503 }));
    for (const url of ["vrpc.example", "data:text/plain,unavailable", "blob:http://courier.invalid/x"]) {
      asked = [];
      const settled = await settle({
        ...network, vrpc: url, validator_url: url,
        validator: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
      });
      assert.match(settled, /^rejected: .*builder error/, url);
      assert.equal(asked.length, 0, `${url}: fetch was called`);
    }

    // Past the deadline, the request's fetch is aborted, and a body still
    // being read is cancelled: a host's stream need not heed the signal.
    deadlineMs = 20;
    globalThis.fetch = answering(() => new Promise(() => {}));
    assert.match(await settles("a fetch that never answers"), /request timed out/);
    assert.ok(asked.every((request) => request.signal.aborted), "the timed-out fetch was aborted");
    let cancelled = 0;
    globalThis.fetch = answering(async () => new Response(new ReadableStream({
      start(controller) { controller.enqueue(new Uint8Array(1)); },
      cancel() { cancelled += 1; },
    }), { status: 503 }));
    assert.match(await settles("a body that never ends"), /request timed out/);
    assert.ok(asked.every((request) => request.signal.aborted), "the timed-out fetch was aborted");
    await new Promise((resolve) => nativeTimeout(resolve, 50));
    assert.equal(cancelled, asked.length, "the timed-out body's read was cancelled");
    deadlineMs = 30_000;

    await new Promise((resolve) => nativeTimeout(resolve, 50));
    assert.deepEqual(uncaught, []);
  } finally {
    process.off("uncaughtException", onUncaught);
    process.off("unhandledRejection", onUncaught);
    globalThis.fetch = nativeFetch;
    globalThis.setTimeout = nativeTimeout;
  }
});
