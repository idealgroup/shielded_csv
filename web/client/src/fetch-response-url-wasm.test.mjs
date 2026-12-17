import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";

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
    await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
    const network = {
      publisher: "http://publisher.invalid", courier: "http://courier.invalid", chain: "local",
      publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100,
    };
    // Without proof services, the gift's status is asked of its courier
    // alone, whose refusal reads "courier returned <status>: <body>".
    const settle = (on = network) => Promise.race([
      ShieldedCsvWallet.gift_status(on, ShieldedCsvWallet.gift_secret()).then(() => "resolved", (error) => `rejected: ${error}`),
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
    assert.match(await settles("a Response without a URL"), /courier returned 503: unavailable/);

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

    // A body another reader read a chunk of, then released, is not the
    // whole body; nor is one read to its end and released.
    const partlyRead = async (chunks) => {
      const answer = new Response(new ReadableStream({
        start(controller) {
          for (const chunk of ["unavail", "able"]) controller.enqueue(new TextEncoder().encode(chunk));
          controller.close();
        },
      }), { status: 503 });
      const reader = answer.body.getReader();
      for (let i = 0; i < chunks; i++) await reader.read();
      reader.releaseLock();
      return answer;
    };
    for (const chunks of [1, 3]) {
      globalThis.fetch = answering(() => partlyRead(chunks));
      const settled = await settles(`a body ${chunks} reads in`);
      assert.match(settled, /courier request failed: response body already read/);
    }

    // Only a Response is an answer, read through this realm's own getters:
    // a look-alike, an object on Response's prototype and none at all are
    // refused, whatever they claim.
    // A proxy of one is refused by a browser's brand checks and by Node 24's
    // (private fields); Node 22's check is `instanceof` plus a symbol, which
    // the proxy forwards, so there the proxied Response itself is read.
    // Either way the call settles with what the Response holds or a refusal.
    globalThis.fetch = answering(async () => new Proxy(new Response("unavailable", { status: 503 }), {}));
    assert.match(
      await settles("a proxied Response"),
      /courier request failed: fetch answered with something other than a Response|courier returned 503: unavailable/,
    );
    const notResponses = {
      "a look-alike": () => ({ status: 503, headers: new Headers(), body: null, bodyUsed: false }),
      "an object on Response's prototype": () => Object.create(Response.prototype),
      "no answer": () => undefined,
    };
    for (const [label, answer] of Object.entries(notResponses)) {
      globalThis.fetch = answering(async () => answer());
      assert.match(await settles(label), /courier request failed: fetch answered with something other than a Response/, label);
    }
    // A subclass's overrides are not read: its status and body are its own
    // state, here a 503 and its text, whatever its getters say.
    class Odd extends Response {
      get status() { return 70_000; }
      get headers() { throw new Error("headers"); }
      get body() { return { getReader() { throw new Error("getReader"); } }; }
      get bodyUsed() { return true; }
    }
    globalThis.fetch = answering(async () => new Odd("unavailable", { status: 503 }));
    assert.match(await settles("a subclass of Response"), /courier returned 503: unavailable/);

    // A host may install a subclass as the global Response or Uint8Array,
    // which the module's own objects are then made with: the built-in
    // getters under it are still found, and its overrides are not read.
    const globals = { Response: globalThis.Response, Uint8Array: globalThis.Uint8Array };
    try {
      const installed = [
        ["Response", class HostResponse extends globals.Response {}],
        ["Response", class HostResponse extends globals.Response {
          get status() { return 70_000; }
          get body() { return null; }
          get headers() { throw new Error("headers"); }
        }],
        ["Uint8Array", class HostBytes extends globals.Uint8Array {}],
        ["Uint8Array", class HostBytes extends globals.Uint8Array {
          get [Symbol.toStringTag]() { return "Nothing"; }
          get length() { return 0; }
        }],
      ];
      for (const [name, subclass] of installed) {
        globalThis[name] = subclass;
        globalThis.fetch = answering(async () => new globals.Response("unavailable", { status: 503 }));
        assert.match(await settles(`${subclass.name} as the global ${name}`), /courier returned 503: unavailable/);
        globalThis[name] = globals[name];
      }
    } finally {
      Object.assign(globalThis, globals);
    }

    // A host-built stream may enqueue anything; only Uint8Array chunks
    // are body bytes.
    const chunks = { "1e12": 1e12, "5": 5, "a string": "unavailable", "a Uint16Array": new Uint16Array(2), "a proxied Uint8Array": new Proxy(new Uint8Array(2), {}) };
    for (const [label, chunk] of Object.entries(chunks)) {
      globalThis.fetch = answering(async () => new Response(new ReadableStream({
        start(controller) {
          controller.enqueue(chunk);
          controller.close();
        },
      }), { status: 503 }));
      assert.match(await settles(`a chunk of ${label}`), /courier request failed: response body chunk is not a Uint8Array/);
    }

    // A Uint8Array of another realm is body bytes, as fetch reads it.
    globalThis.fetch = answering(async () => new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(vm.runInNewContext(`new Uint8Array([${[...new TextEncoder().encode("unavailable")]}])`));
        controller.close();
      },
    }), { status: 503 }));
    assert.match(await settles("a chunk of another realm"), /courier returned 503: unavailable/);

    // A single chunk past the courier's 1 MiB limit is refused, by its
    // length, before it is copied.
    globalThis.fetch = answering(async () => new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(new Uint8Array(32 << 20));
        controller.close();
      },
    }), { status: 503 }));
    assert.match(await settles("an oversized chunk"), /courier request failed: response body too large/);

    // A stream that fails with an error whose message cannot be read.
    globalThis.fetch = answering(async () => new Response(new ReadableStream({
      start(controller) {
        const failure = new Error("unread");
        Object.defineProperty(failure, "message", { get() { throw new Error("no message"); } });
        controller.error(failure);
      },
    }), { status: 503 }));
    assert.match(await settles("an unreadable error"), /courier request failed: request failed/);

    // A host's promise whose `constructor` getter, `then` getter or `then`
    // throws: each is a failed request.
    const tampered = [
      ["constructor", { get() { throw new Error("constructor"); } }],
      ["then", { get() { throw new Error("then getter"); } }],
      ["then", { value() { throw new Error("then"); } }],
    ];
    for (const [key, descriptor] of tampered) {
      globalThis.fetch = answering(() => {
        const answer = Promise.resolve(new Response("unavailable", { status: 503 }));
        Object.defineProperty(answer, key, descriptor);
        return answer;
      });
      assert.match(await settles(`a promise with a throwing ${key}`), /error sending request/);
    }

    // A proof service's URL with no host fails before fetch is called:
    // fetch would resolve a relative one against the page and read a
    // `data:` or `blob:` one itself.
    globalThis.fetch = answering(async () => new Response("unavailable", { status: 503 }));
    for (const url of ["vrpc.example", "data:text/plain,unavailable", "blob:http://courier.invalid/x"]) {
      asked = [];
      const settled = await settle({
        ...network, vrpc: url, validator_url: url,
        validator: "b0".repeat(49), // a service key's 49 bytes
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
