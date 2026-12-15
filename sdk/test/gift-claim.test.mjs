import assert from "node:assert/strict";
import test from "node:test";
import { Sdk, Wallet } from "../dist/engine.js";

// A wallet module that answers only what a gift's claim asks: the sweep is
// done and delivered, the coin is credited, and the storage refuses to
// remove the gift's keyfile the first time.
function setUp() {
  const coin = "c0ffee";
  const cleared = [];
  let refuse = true;
  const module = {
    gift_address: () => "gift",
    prepare_gift_sweep: async () => undefined,
    sweep_gift: async () => ({ delivered: true, coin }),
    clear_gift: (_network, secret) => {
      if (refuse) {
        refuse = false;
        throw new Error("the storage refused to remove it");
      }
      cleared.push(secret);
    },
  };
  // Every other call of the wallet answers nothing: the claim does not need it.
  const raw = new Proxy(
    {
      subscribe: () => {},
      history: () => [{ direction: "received", coin }],
    },
    { get: (target, name) => target[name] ?? (() => []) },
  );
  const sdk = new Sdk(module, { publisher: "http://publisher.invalid", courier: "http://courier.invalid" }, "http://wallet.invalid/", new Map());
  const wallet = new Wallet(raw, sdk, module, async () => {});
  return { wallet, coin, cleared };
}

test("a gift whose coin is credited is received, though its keyfile could not be removed", async () => {
  const { wallet, coin, cleared } = setUp();
  const errors = [];
  wallet.on("sync_error", (event) => errors.push(event));
  assert.deepEqual(await wallet.gifts.claim("secret"), { status: "received", coin });
  assert.deepEqual(errors.map((event) => event.step), ["gift_cleanup"]);
  assert.match(String(errors[0].error), /refused to remove/);
  assert.deepEqual(cleared, []);
  // Claimed again, it is received again, and the keyfile removed then.
  assert.deepEqual(await wallet.gifts.claim("secret"), { status: "received", coin });
  assert.deepEqual(cleared, ["secret"]);
  assert.equal(errors.length, 1);
});
