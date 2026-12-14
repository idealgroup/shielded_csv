import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet, WalletNotFoundError } from "../dist/node.js";
import { source, temp } from "./source.mjs";

// What the class answers without a network: the checks it makes itself,
// before anything is asked of the wallet module's services.
const root = temp();
const options = { dir: path.join(root, "wallets"), source: source(path.join(root, "source")), sync: false };
const open = async (name) => (await ShieldedWallet.initialize({ options: { ...options, name } })).wallet;
const refused = (promise) => promise.then(() => assert.fail("was not refused"), (error) => error);
test.after(() => fs.rmSync(root, { recursive: true, force: true }));

test("a wallet that has to exist is not made", async () => {
  await assert.rejects(ShieldedWallet.initialize({ create: false, options: { ...options, name: "nobody" } }), WalletNotFoundError);
  assert.equal(await ShieldedWallet.exists({ ...options, name: "nobody" }), false);
  const made = await ShieldedWallet.initialize({ options: { ...options, name: "somebody" } });
  assert.equal(typeof made.mnemonic, "string");
  await made.wallet.cleanup();
  const again = await ShieldedWallet.initialize({ create: false, options: { ...options, name: "somebody" } });
  assert.equal(again.mnemonic, undefined);
  await again.wallet.cleanup();
  await assert.rejects(ShieldedWallet.initialize({ options: { ...options, name: "fast", sync: true, syncIntervalMs: 0 } }), /syncIntervalMs is at least 250/);
  assert.equal(await ShieldedWallet.exists({ ...options, name: "fast" }), false);
});

test("a call that is wrong in itself is refused at once, as not made", async () => {
  const alice = await open("alice");
  const bob = await open("bob");
  try {
    const { invoice } = await bob.createInvoice({ amountSats: 16n, memo: "sixteen" });
    assert.equal(invoice.amountSats, 16);
    for (const call of [
      () => alice.transfer(),
      () => alice.transfer({ amountSats: 5 }),
      () => alice.transfer({ receiverAddress: invoice.encodedInvoice, intent: 42 }),
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice }, { receiverAddress: invoice.encodedInvoice }]),
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice, intent: "a" }, { receiverAddress: "other", intent: "a" }]),
    ]) {
      const error = await refused(call());
      assert.ok(error instanceof TypeError, error.message);
      assert.equal(error.paymentOutcome, "not-made");
    }
    assert.deepEqual(await alice.batchTransfer([]), []);
    await assert.rejects(bob.createInvoice({ amountSats: 0 }), /more than 0 sats/);
    await assert.rejects(alice.mint(0), /more than 0 sats/);
    await assert.rejects(alice.mint(1.5), /whole number of sats/);
    await assert.rejects(alice.getTransfers(-1), TypeError);
    await assert.rejects(alice.getTransferProof("x"), TypeError);
    assert.deepEqual(await alice.getTransfers(), { transfers: [], offset: 0 });
  } finally {
    await alice.cleanup();
    await bob.cleanup();
  }
});

test("an invoice is known by its address, and waited for without a thrown error", async () => {
  const alice = await open("alice");
  const bob = await open("bob");
  try {
    // The wallet's address is the same in every text of it.
    const [first, second] = [await bob.getAddress(), await bob.getAddress()];
    assert.notEqual(first, second);
    assert.equal(bob.parseInvoice(first).address, bob.parseInvoice(second).address);

    const { invoice } = await bob.createInvoice({ amountSats: 20 });
    assert.notEqual(invoice.address, bob.parseInvoice(first).address);
    assert.deepEqual(await bob.getInvoiceStatus(invoice.encodedInvoice), { status: "OPEN", receivedSats: 0, pendingSats: 0, transferIds: [] });
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { timeoutMs: 0 }), /not paid in time/);
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { timeoutMs: -1 }), TypeError);
    await assert.rejects(alice.waitForInvoice(invoice.encodedInvoice, { timeoutMs: 0 }), /not an invoice of this wallet/);
    const wait = bob.waitForInvoice("no invoice");
    assert.ok(wait instanceof Promise);
    await assert.rejects(wait);
    // Many waits at once are answered by one reading of the history.
    const invoices = [];
    for (let i = 0; i < 40; i++) invoices.push((await bob.createInvoice({ amountSats: 1 + i })).invoice.encodedInvoice);
    const waits = await Promise.all(invoices.map((text) => refused(bob.waitForInvoice(text, { timeoutMs: 0 }))));
    assert.ok(waits.every((error) => /not paid in time/.test(error.message)));
  } finally {
    await alice.cleanup();
    await bob.cleanup();
  }
});
