import assert from "node:assert/strict";
import fs from "node:fs/promises";
import test from "node:test";
import init, { ShieldedCsvWallet } from "../pkg/shielded_csv_wallet.js";
// Exercise the compiled binding's contact calls, with a browser-storage shim
// and a courier that takes every post. No external service is used.
test("WASM contacts: the public card, re-signed requests, contacts and bare addresses", async () => {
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
  const nativeTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (...args) => {
    const timer = nativeTimeout(...args);
    timer.unref();
    return timer;
  };
  const posts = [];
  globalThis.fetch = async (request) => {
    posts.push(`${request.method} ${new URL(request.url).pathname}`);
    const response = Response.json({ id: "00".repeat(32) });
    Object.defineProperty(response, "url", { value: request.url });
    return response;
  };
  await init({ module_or_path: await fs.readFile(new URL("../pkg/shielded_csv_wallet_bg.wasm", import.meta.url)) });
  const network = { publisher: "http://publisher.invalid", courier: "https://courier.invalid", chain: "local", publisher_key: "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5", uniqueness_window: 200, max_anchor_age: 100 };
  // One wallet lives in the browser store: take the other's card, then replace it.
  const other = (await ShieldedCsvWallet.create(network)).wallet;
  const othersCard = await other.public_card();
  other.free();
  ShieldedCsvWallet.clear_keyfile();
  const { wallet } = await ShieldedCsvWallet.create(network);
  try {
    // The public card is one address until it is rotated (each call signs it afresh).
    const addressOf = (card) => ShieldedCsvWallet.parse_request(network, card).address;
    const card = await wallet.public_card();
    assert.match(card, /^rscsv1/);
    assert.equal(addressOf(await wallet.public_card()), addressOf(card));
    assert.notEqual(addressOf(await wallet.rotate_public_card()), addressOf(card));

    // A request is signed again with other terms or another courier, on its own address.
    const request = await wallet.new_request();
    const { address } = ShieldedCsvWallet.parse_request(network, request);
    // A signed, amountless request on our courier is still no Lightning
    // standing request without the identity that binds payout instructions.
    assert.equal(ShieldedCsvWallet.usable_lightning_request(network, request), false);
    assert.equal(ShieldedCsvWallet.usable_lightning_request({}, request), false);
    assert.equal(ShieldedCsvWallet.parse_request(network, request).identity, null);
    const priced = ShieldedCsvWallet.parse_request(network, wallet.with_terms(request, 5n, "dinner"));
    assert.deepEqual([priced.address, priced.amount, priced.memo], [address, 5, "dinner"]);
    const moved = ShieldedCsvWallet.parse_request(network, wallet.with_courier(request, "https://other.invalid"));
    assert.deepEqual([moved.address, moved.courier], [address, "https://other.invalid"]);
    assert.equal(ShieldedCsvWallet.parse_request(network, wallet.with_courier(request, undefined)).courier, null);
    // A card moved to another courier stays a card: its mark is signed again with the rest.
    const movedCard = ShieldedCsvWallet.parse_request(network, wallet.with_courier(card, "https://other.invalid"));
    assert.deepEqual([movedCard.card, movedCard.address, movedCard.courier], [true, addressOf(card), "https://other.invalid"]);
    assert.equal(priced.card, false);

    // Sharing a card with payments is a wallet setting, off by default.
    assert.equal(wallet.share_card(), false);
    await wallet.set_share_card(true);
    assert.equal(wallet.share_card(), true);
    await wallet.set_share_card(false);

    // A bare address is not a payment.
    assert.throws(() => ShieldedCsvWallet.parse_request(network, address));

    // Adding a contact sends nothing (a post to a mailbox is a post to its address) and leaves the contact pending.
    const mailboxPosts = () => posts.filter((post) => /^POST \/[0-9a-f]{64}$/.test(post)).length;
    assert.deepEqual(wallet.contacts(), []);
    const before = mailboxPosts();
    const id = await wallet.add_contact("Bob", othersCard);
    const [bob] = wallet.contacts();
    assert.deepEqual([bob.id, bob.name, bob.pending, bob.requests.length], [id, "Bob", true, 0]);
    assert.equal(mailboxPosts(), before, "adding a contact posts no introduction");
    // Whom a payment can tell is the wallet's decision: nobody for a pending
    // contact's card, which takes anonymous payments only, or for a request
    // no contact sent.
    assert.equal(wallet.attribution(othersCard), null);
    assert.equal(wallet.attribution(request), null);
    // Whom a payment goes to is the wallet's decision too: the pending
    // contact whose card it pays, though it tells that contact nothing, and
    // nobody for a request no contact sent.
    assert.deepEqual(wallet.payee(othersCard), { contact: id, name: "Bob" });
    assert.equal(wallet.payee(request), null);
    assert.deepEqual(wallet.requests(), []);
    assert.deepEqual(wallet.received_requests(), []);
    await wallet.rename_contact(id, "Robert");
    assert.equal(wallet.contacts()[0].name, "Robert");
    assert.deepEqual(wallet.introductions(), []);
    assert.deepEqual(wallet.requests(), []);
    // A request to a contact that has not accepted travels in an introduction, and is kept with it.
    const sent = await wallet.send_contact_request(id, 5n, "dinner");
    assert.equal(mailboxPosts(), before + 1);
    assert.deepEqual(wallet.contacts()[0].requests.map((r) => r.hash), [sent.hash]);
    // It cannot be taken back until the contact has accepted.
    await assert.rejects(wallet.cancel_contact_request(id, sent.hash), /accepted/i);
    // A pending contact cannot be sent a cancellation: removing it sends nothing and forgets its requests.
    await wallet.remove_contact(id);
    assert.equal(mailboxPosts(), before + 1);
    assert.deepEqual([wallet.contacts(), wallet.sent_requests()], [[], []]);
    await assert.rejects(wallet.remove_contact(id), /no contact/);
  } finally {
    wallet.free();
  }
});
