import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { ShieldedWallet as BrowserWallet } from "../dist/index.js";
import { _storage, ShieldedWallet, WalletNotFoundError } from "../dist/node.js";
import { glue, network, source, temp, wasm } from "./source.mjs";

// What the class answers without a network: the checks it makes itself,
// before anything is asked of the wallet module's services.
const root = temp();
const options = { dir: path.join(root, "wallets"), source: source(path.join(root, "source")), sync: false };
const open = async (name) => (await ShieldedWallet.initialize({ options: { ...options, name } })).wallet;
// Fund the fixture before opening it through the SDK. Only the test WASM
// exports mint. Its separate module instance keeps its storage binding local.
async function openFunded(name, amount) {
  const fixture = await import(`data:text/javascript;base64,${glue.toString("base64")}#fixture`);
  await fixture.default({ module_or_path: wasm });
  fs.mkdirSync(options.dir, { recursive: true });
  fixture.GlassWallet.use_storage(_storage(options.dir));
  const { wallet } = await fixture.GlassWallet.create(network, name);
  try {
    await wallet.mint(amount);
  } finally {
    wallet.free();
  }
  return open(name);
}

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
      // Sparse: a hole is no transfer, though `some` and `map` skip it.
      () => alice.batchTransfer(new Array(1)),
      () => alice.batchTransfer([, { receiverAddress: invoice.encodedInvoice }]),
      () => alice.transfer({ receiverAddress: invoice.encodedInvoice, intent: 42 }),
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice }, { receiverAddress: invoice.encodedInvoice }]),
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice, intent: "a" }, { receiverAddress: "other", intent: "a" }]),
      // One address in other texts: a prefix, capitals, a pay link, a second text of the wallet's address.
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice }, { receiverAddress: `scsv:${invoice.encodedInvoice}` }]),
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice }, { receiverAddress: invoice.encodedInvoice.toUpperCase() }]),
      () => alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice }, { receiverAddress: bob.getPayLink(invoice.encodedInvoice) }]),
      async () => alice.batchTransfer([{ receiverAddress: await bob.getAddress(), amountSats: 1 }, { receiverAddress: await bob.getAddress(), amountSats: 1 }]),
    ]) {
      const error = await refused(call());
      assert.ok(error instanceof TypeError, error.message);
      assert.equal(error.paymentOutcome, "not-made");
    }
    assert.equal((await refused(alice.batchTransfer([{ receiverAddress: invoice.encodedInvoice }, { receiverAddress: "no invoice" }]))).paymentOutcome, "not-made");
    assert.deepEqual(await alice.batchTransfer([]), []);
    await assert.rejects(bob.createInvoice({ amountSats: 0 }), /more than 0 sats/);
    assert.equal(alice.mint, undefined);
    await assert.rejects(bob.createInvoice({ amountSats: 1.5 }), /whole number of sats/);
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
    assert.deepEqual(await bob.getInvoiceStatus(invoice.encodedInvoice), { status: "OPEN", receivedSats: 0n, pendingSats: 0n, transferIds: [] });
    // A pay link is read as the invoice it carries.
    const link = bob.getPayLink(invoice.encodedInvoice);
    assert.deepEqual(alice.parseInvoice(link), alice.parseInvoice(invoice.encodedInvoice));
    assert.deepEqual(alice.parseInvoice(` ${link.replace("#pay=", "#x=1&pay=")} `), alice.parseInvoice(invoice.encodedInvoice));
    assert.deepEqual(await bob.getInvoiceStatus(link), await bob.getInvoiceStatus(invoice.encodedInvoice));
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { timeoutMs: 0 }), /not paid in time/);
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { timeoutMs: -1 }), TypeError);
    // Nothing asked for or waited for would be paid at once.
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { minSats: 0 }), /more than 0 sats/);
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { minSats: -1n }), { name: "TypeError", message: /more than 0 sats/ });
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { minSats: 1.5 }), { name: "TypeError", message: /whole number/ });
    // A total is a bigint, and may be waited for past what a number holds exactly.
    await assert.rejects(bob.waitForInvoice(invoice.encodedInvoice, { minSats: 2n ** 53n, timeoutMs: 0 }), /not paid in time/);
    await assert.rejects(bob.couriers.withTerms(invoice.encodedInvoice, { amount: 0 }), /more than 0 sats/);
    await assert.rejects(alice.waitForInvoice(invoice.encodedInvoice, { timeoutMs: 0 }), /not an invoice of this wallet/);
    const wait = bob.waitForInvoice("no invoice");
    assert.ok(wait instanceof Promise);
    await assert.rejects(wait);
    // A bill on the wallet's own address cannot tell its payment from another's.
    const bill = await bob.couriers.withTerms(first, { amount: 7 });
    assert.equal(bob.parseInvoice(bill).address, bob.parseInvoice(first).address);
    await assert.rejects(bob.waitForInvoice(bill, { timeoutMs: 0 }), { name: "TypeError", message: /make one with createInvoice/ });
    await assert.rejects(bob.waitForInvoice(bill, { timeoutMs: 0, minSats: 7 }), /not paid in time/);
    await assert.rejects(bob.waitForInvoice(first, { timeoutMs: 0 }), /not paid in time/);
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

test("a keyfile this version cannot read is replaced only when asked", async () => {
  const keyfile = await (async () => {
    const wallet = await open("exported");
    try {
      return await wallet.exportKeyfile();
    } finally {
      await wallet.cleanup();
    }
  })();
  await ShieldedWallet.remove({ ...options, name: "exported" });
  // As a newer version's keyfile would read to this one; no wallet of the directory is open.
  _storage(options.dir).setItem("glass_wallet_keyfile_newer", "00ff");
  assert.equal(await ShieldedWallet.exists({ ...options, name: "newer" }), true);
  await assert.rejects(ShieldedWallet.importKeyfile(keyfile, { ...options, name: "newer" }), /a keyfile this version cannot read, is stored here: pass replace/);
  await assert.rejects(
    ShieldedWallet.initialize({ mnemonicOrSeed: "abandon ".repeat(11) + "about", options: { ...options, name: "newer" } }),
    /a keyfile this version cannot read, is stored here: pass replace/,
  );
  await ShieldedWallet.importKeyfile(keyfile, { ...options, name: "newer" }, { replace: true });
  const wallet = await open("newer");
  await wallet.cleanup();
});

test("a transfer pays what was asked when it was called, whatever the caller changes before its turn", async () => {
  const payer = await openFunded("payer", 100n);
  const payee = await open("payee");
  try {
    const [a, b] = [(await payee.createInvoice()).invoice, (await payee.createInvoice()).invoice];
    // A call that takes the turn first: the batch waits behind it.
    const before = payer.claimProof("no proof").catch(() => {});
    const params = [
      { receiverAddress: a.encodedInvoice, amountSats: 1 },
      { receiverAddress: b.encodedInvoice, amountSats: 2 },
    ];
    const batch = refused(payer.batchTransfer(params));
    // Changed to one address twice, which the call's check would have refused.
    params[1].receiverAddress = a.encodedInvoice;
    params[1].amountSats = 50;
    await before;
    // The network is not reached: the transfers are made, not published.
    const error = await batch;
    assert.equal(error.paymentOutcome, "made", error.message);
    const made = (await payer.getTransfers()).transfers.map((t) => [t.address, t.totalValue]).sort((x, y) => x[1] - y[1]);
    assert.deepEqual(made, [
      [a.address, 1],
      [b.address, 2],
    ]);
  } finally {
    await payer.cleanup();
    await payee.cleanup();
  }
});

test("a call made once cleanup is called is refused at once, and spends nothing", async () => {
  const payee = await open("closing-payee");
  const { invoice } = await payee.createInvoice({ amountSats: 2 });
  await payee.cleanup();
  const wallet = await openFunded("closing", 10n);
  // A transfer asked for before is made (and not published: the network is not reached).
  const before = refused(wallet.transfer({ receiverAddress: invoice.encodedInvoice }));
  const cleanup = wallet.cleanup();
  // Asked for after, in the same tick.
  const after = [
    wallet.transfer({ receiverAddress: invoice.encodedInvoice, intent: "after" }),
    wallet.batchTransfer([{ receiverAddress: invoice.encodedInvoice }]),
    wallet.gifts.give(wallet.gifts.newSecret(), 1),
    wallet.claimProof("no proof"),
  ].map(refused);
  const reads = [
    wallet.getBalance(),
    wallet.getTransfers(),
    wallet.contacts.list(),
    wallet.steps.ratchetPending(),
    wallet.sync(),
    wallet.getLightningSendFeeEstimate({ encodedInvoice: "pay@example.com", amountSats: 10 }),
    wallet.getLightningSendFeeEstimate({ encodedInvoice: "lnbcrt1invoice", amountSats: 10 }),
    wallet.getWithdrawalFeeQuote({ withdrawalAddress: "bcrt1qaddress", amountSats: 1000 }),
    wallet.getLightningSendRequest("1"),
  ].map(refused);
  assert.equal((await before).paymentOutcome, "made");
  for (const error of await Promise.all(after)) {
    assert.match(error.message, /the wallet is closed/);
    assert.equal(error.paymentOutcome, "not-made");
  }
  for (const error of await Promise.all(reads)) assert.match(error.message, /the wallet is closed/);
  await cleanup;
  // Again, it is done.
  await wallet.cleanup();
  const again = await open("closing");
  try {
    // The funded balance less the transfer asked for before, and nothing after.
    assert.equal((await again.getBalance()).balance, 8n);
    const outgoing = (await again.getTransfers()).transfers.filter((t) => t.transferDirection === "OUTGOING");
    assert.deepEqual(outgoing.map((t) => t.totalValue), [2]);
  } finally {
    await again.cleanup();
  }
});

test("a call made just before cleanup is answered whole", async () => {
  const wallet = await open("answered");
  const { invoice } = await wallet.createInvoice({ amountSats: 3 });
  const other = await open("answered-other");
  const theirs = (await other.createInvoice({ amountSats: 3 })).invoice.encodedInvoice;
  await other.cleanup();
  // Asked for in the same tick as the cleanup, before it.
  const status = wallet.getInvoiceStatus(invoice.encodedInvoice);
  const refusal = refused(wallet.getInvoiceStatus(theirs));
  const cleanup = wallet.cleanup();
  assert.deepEqual(await status, { status: "OPEN", receivedSats: 0n, pendingSats: 0n, transferIds: [] });
  assert.match((await refusal).message, /not an invoice of this wallet/);
  await cleanup;
  await assert.rejects(wallet.getInvoiceStatus(invoice.encodedInvoice), /the wallet is closed/);
});

test("a wait longer than a timer holds is not cut short, and an interval or wait the timers cannot hold is refused", async () => {
  for (const syncIntervalMs of [2 ** 31, Infinity]) {
    await assert.rejects(ShieldedWallet.initialize({ options: { ...options, name: "slow", sync: true, syncIntervalMs } }), {
      name: "TypeError",
      message: /syncIntervalMs is at least 250 and at most 2147483647/,
    });
  }
  assert.equal(await ShieldedWallet.exists({ ...options, name: "slow" }), false);
  const wallet = await open("patient");
  const { invoice } = await wallet.createInvoice({ amountSats: 5 });
  for (const timeoutMs of [Infinity, NaN, "5"]) {
    await assert.rejects(wallet.waitForInvoice(invoice.encodedInvoice, { timeoutMs }), { name: "TypeError", message: /omit it to wait without end/ });
  }
  // The module takes a wait as an unsigned 32-bit number: a longer one is refused, not wrapped.
  await assert.rejects(wallet.gifts.give(wallet.gifts.newSecret(), 1, { waitMs: 2 ** 32 }), { name: "TypeError", paymentOutcome: "not-made" });
  // Thirty days: past what one timer holds, which would fire at once.
  const wait = wallet.waitForInvoice(invoice.encodedInvoice, { timeoutMs: 30 * 24 * 3600 * 1000 });
  const early = await Promise.race([wait.then(() => "paid", (e) => e.message), new Promise((resolve) => setTimeout(() => resolve("waiting"), 100))]);
  assert.equal(early, "waiting");
  await wallet.cleanup();
  await assert.rejects(wait, /the wallet was cleaned up/);
});

test("a long wait whose timer fires late, as after the machine slept, ends at its deadline", async (t) => {
  const wallet = await open("sleepy");
  const { invoice } = await wallet.createInvoice({ amountSats: 5 });
  const turns = async (n) => {
    for (let i = 0; i < n; i++) await new Promise((resolve) => setImmediate(resolve));
  };
  t.mock.timers.enable({ apis: ["setTimeout", "Date"], now: Date.now() });
  try {
    const day = 24 * 3600 * 1000;
    const wait = wallet.waitForInvoice(invoice.encodedInvoice, { timeoutMs: 30 * day });
    const outcome = wait.then(() => "paid", (e) => e.message);
    // Armed after the first look; then the machine sleeps 31 days, and the first part's timer fires on waking.
    await turns(50);
    t.mock.timers.setTime(Date.now() + 31 * day);
    t.mock.timers.tick(2 ** 31 - 1);
    assert.equal(await Promise.race([outcome, turns(50).then(() => "waiting")]), "the invoice was not paid in time");
  } finally {
    t.mock.timers.reset();
    await wallet.cleanup();
  }
});

test("an overdue invoice wait rejects even when the payment event runs before the timer", async (t) => {
  const listeners = new Map();
  const history = [];
  const engine = {
    contacts: {},
    couriers: {},
    steps: {},
    withdrawals: {},
    lightning: {},
    on(event, listener) {
      listeners.set(event, listener);
      return () => listeners.delete(event);
    },
    owns: async () => true,
    address: async () => "wallet",
    history: async () => history,
    requestStatus: async () => ({ status: "paid", received: 5, pending: 0, payments: [{ id: 1 }] }),
  };
  const wallet = new BrowserWallet({ parseRequest: () => ({ address: "invoice", amount: 5 }) }, engine, false);
  t.mock.timers.enable({ apis: ["setTimeout", "Date"], now: 100 });
  const wait = wallet.waitForInvoice("invoice", { timeoutMs: 10 });
  await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.setTime(111);
  const transfer = { direction: "received", counterparty: "invoice", amount: 5 };
  history.push(transfer);
  listeners.get("coin_received")({ transfer });
  await assert.rejects(wait, /not paid in time/);
  assert.equal(listeners.has("closed"), false);
  const paid = await wallet.waitForInvoice("invoice", { timeoutMs: 0 });
  assert.equal(paid.status, "PAID");
});
