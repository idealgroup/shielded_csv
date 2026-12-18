import assert from "node:assert/strict";
import test from "node:test";
import { connect } from "../dist/engine.js";
import { glue, network, wasm } from "./source.mjs";

// The engine under the class, with the module built from this checkout.
const module = await import(`data:text/javascript;base64,${glue.toString("base64")}`);
await module.default({ module_or_path: wasm });
const values = new Map();
const storage = { getItem: (k) => values.get(k) ?? null, setItem: (k, v) => values.set(k, v), removeItem: (k) => values.delete(k) };

test("a request for 0 sats is not paid its own amount", async () => {
  const sdk = await connect({ module, network, storage, name: "zero" });
  const { wallet } = await sdk.createWallet();
  try {
    // Made by the module itself, past the SDK's refusal of such a request: as another wallet could sign one.
    const request = await wallet.raw.new_request(0n, undefined);
    assert.equal(sdk.parseRequest(request).amount, 0);
    assert.equal(await wallet.raw.mint(10n), 10n);
    await assert.rejects(wallet.pay({ to: request }), { name: "TypeError", message: /asks for 0 sats/, paymentOutcome: "not-made" });
    await assert.rejects(wallet.pay({ to: request, amount: 0 }), { name: "TypeError", message: /more than 0 sats/, paymentOutcome: "not-made" });
    assert.equal(await wallet.balance(), 10);
    assert.deepEqual(await wallet.history().then((h) => h.filter((t) => t.direction === "sent")), []);
  } finally {
    await wallet.close();
  }
});
