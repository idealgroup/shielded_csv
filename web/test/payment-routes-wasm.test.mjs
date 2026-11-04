// Real WASM wallet and webxdc worker, with the node proxy deliberately
// unreachable. This covers the failure after WalletService has persisted
// an outgoing transfer but before the payer receives a publication reply.
import assert from "node:assert/strict";
import { test } from "node:test";
import { Bridge, bundle, until } from "./harness.mjs";

class OfflineBridge extends Bridge {
  async answer(app, call, args) {
    if (call === "http") throw new Error("node unavailable for test");
    return super.answer(app, call, args);
  }
}

class StallingBridge extends OfflineBridge {
  stallFor = null;

  async answer(app, call, args) {
    if (call === "http" && app.addr === this.stallFor) return new Promise(() => {});
    return super.answer(app, call, args);
  }
}

test("failed publication retains chat delivery route through a WASM wallet reopen", { timeout: 45000 }, async () => {
  const bridge = new OfflineBridge(await bundle("payment-routes-wasm"));
  const payer = bridge.app("Alice");
  const payee = bridge.app("Bob");
  try {
    await Promise.all([payer.open(), payee.open()]);
    await Promise.all([payer.call("createWallet"), payee.call("createWallet")]);
    const request = await payee.call("createRequest", null, null);
    await assert.rejects(payer.call("payLightningInvoice", { invoice: request, amount_sats: 5 }), /RPC request failed/);
    const sent = (await payer.call("getHistory")).transfers.filter((t) => t.direction === "OUTGOING");
    assert.equal(sent.length, 1, "the transfer was saved before publication failed");
    const id = sent[0].id;
    assert.equal(JSON.parse(await payer.call("storageGet", "glass_paid_requests"))[id], request);
    assert.equal(await payer.call("storageGet", "glass_payment_routes"), null);

    await payer.close();
    await payer.open();
    await payer.call("unlockStored");
    await until(async () => JSON.parse((await payer.call("storageGet", "glass_paid_requests")) || "{}")[id] === request,
      { timeout: 5000, what: "the saved recipient route after reopening" });
    const reopened = (await payer.call("getHistory")).transfers.filter((t) => t.direction === "OUTGOING");
    assert.equal(reopened.length, 1, "recovery never starts a second payment");
  } finally {
    await bridge.closeAll();
  }
});

test("closing during publication recovers the persisted transfer's delivery route", { timeout: 45000 }, async () => {
  const bridge = new StallingBridge(await bundle("payment-routes-crash-wasm"));
  const payer = bridge.app("Alice");
  const payee = bridge.app("Bob");
  try {
    await Promise.all([payer.open(), payee.open()]);
    await Promise.all([payer.call("createWallet"), payee.call("createWallet")]);
    const request = await payee.call("createRequest", null, null);
    // The payer's first background cycle, begun as its wallet was made, is
    // done first: one still waiting on the node when the bridge stalls
    // would hold the wallet's queue, and the payment behind it.
    await until(async () => await payer.call("storageGet", "glass_cycled_at"), { timeout: 30000, what: "the payer's first cycle" });
    const oldKeyfile = await payer.call("storageGet", "glass_wallet_keyfile");

    bridge.stallFor = payer.addr;
    void payer.call("payLightningInvoice", { invoice: request, amount_sats: 5 }).catch(() => {});
    await until(async () => {
      const journal = await payer.call("storageGet", "glass_payment_routes");
      const keyfile = await payer.call("storageGet", "glass_wallet_keyfile");
      return journal && keyfile && keyfile !== oldKeyfile;
    }, { timeout: 10000, what: "the transfer and its delivery journal to persist" });
    assert.equal(await payer.call("storageGet", "glass_paid_requests"), null);

    await payer.close();
    bridge.stallFor = null;
    await payer.open();
    await payer.call("unlockStored");
    await until(async () => {
      const map = JSON.parse((await payer.call("storageGet", "glass_paid_requests")) || "{}");
      return Object.values(map).includes(request);
    }, { timeout: 10000, what: "the saved transfer's restored delivery route" });
    assert.equal(await payer.call("storageGet", "glass_payment_routes"), null);
    const sent = (await payer.call("getHistory")).transfers.filter((t) => t.direction === "OUTGOING");
    assert.equal(sent.length, 1);
  } finally {
    bridge.stallFor = null;
    await bridge.closeAll();
  }
});
