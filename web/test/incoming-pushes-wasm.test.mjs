// The real WASM wallet and webxdc replay worker, with node calls refused.
// A forwarded proof arriving while the wallet is locked must survive a
// close/reopen and enter the wallet's durable pending-proof list.
import assert from "node:assert/strict";
import { test } from "node:test";
import { Bridge, bundle, until } from "./harness.mjs";

class OfflineBridge extends Bridge {
  async answer(app, call, args) {
    if (call === "http") throw new Error("node unavailable for test");
    return super.answer(app, call, args);
  }
}

test("a push staged while locked survives closing the mini-app", { timeout: 30000 }, async () => {
  const bridge = new OfflineBridge(await bundle("incoming-pushes-wasm"));
  const app = bridge.app("Alice");
  const proof = "d".repeat(64); // Invalid demo proof: it stays pending while the node is unavailable.
  try {
    await app.open();
    await app.call("createWallet");
    await app.close();

    await app.open(); // Stored wallet exists, but is still locked.
    app.push({ proof, name: "Bob" });
    await until(async () => JSON.parse((await app.call("storageGet", "glass_chat_pending_pushes")) || "[]")
      .some((item) => item.push.proof === proof), { timeout: 5000, what: "the incoming proof to be staged" });
    await app.close();

    await app.open();
    await app.call("unlockStored");
    await until(async () => JSON.parse((await app.call("storageGet", "glass_chat_proofs")) || "[]")
      .some((item) => item.proof === proof), { timeout: 5000, what: "the saved proof to be processed" });
    await until(async () => JSON.parse((await app.call("storageGet", "glass_chat_pending_pushes")) || "[]").length === 0,
      { timeout: 5000, what: "the staged update to be acknowledged" });
    assert.deepEqual(JSON.parse((await app.call("storageGet", "glass_chat_pending_pushes")) || "[]"), []);
  } finally {
    await bridge.closeAll();
  }
});
