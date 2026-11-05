// The Telegram wallet end to end (docs/telegram-wallet.md): Alice's and
// Bob's Mini Apps as worker threads running the real wallet module and the
// Telegram host (telegram/host.js), the real relay bot (crates/tg-relay)
// between them, pointed at a fake Telegram Bot API here, and the local node
// under them. Pairing through Telegram's contact picker, a payment, a new
// device, and an app whose page storage the client cleared.
import { spawn, execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { bundle, ensureNode, network, sleep, until } from "./harness.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, "../..");
const TOKEN = "4242:TEST-relay-token";
const DEMO = 100;
const COURIER = JSON.parse(fs.readFileSync(path.join(HERE, "../client/network.json"), "utf8")).courier;

// ---- A fake Telegram Bot API ------------------------------------------------

class FakeTelegram {
  constructor() {
    this.updates = [];
    this.nextUpdate = 1;
    this.sent = [];
    // Accounts that started the bot: the only ones it may message.
    this.started = new Set();
    this.names = new Map([[101, "Alice"], [202, "Bob"], [303, "Carol"], [505, "Dan"]]);
  }

  async listen() {
    this.server = http.createServer((req, res) => {
      let body = "";
      req.on("data", (c) => (body += c));
      req.on("end", async () => {
        const method = req.url.split("/").pop();
        const args = body ? JSON.parse(body) : {};
        const ok = (result) => res.end(JSON.stringify({ ok: true, result }));
        if (!req.url.startsWith(`/bot${TOKEN}/`)) return res.end(JSON.stringify({ ok: false, description: "Unauthorized" }));
        if (method === "getMe") return ok({ id: 1, is_bot: true, username: "test_wallet_bot" });
        if (method === "setChatMenuButton") return ok(true);
        if (method === "getChat") return ok({ id: args.chat_id, type: "private", first_name: this.names.get(args.chat_id) ?? "" });
        if (method === "sendMessage") {
          if (!this.started.has(args.chat_id)) return res.end(JSON.stringify({ ok: false, error_code: 403, description: "Forbidden: bot can't initiate conversation with a user" }));
          this.sent.push(args);
          return ok({ message_id: this.sent.length });
        }
        if (method === "getUpdates") {
          const end = Date.now() + 1000;
          while (Date.now() < end && !this.updates.some((u) => u.update_id >= (args.offset ?? 0))) await sleep(50);
          return ok(this.updates.filter((u) => u.update_id >= (args.offset ?? 0)));
        }
        res.end(JSON.stringify({ ok: false, description: `unknown method ${method}` }));
      });
    });
    await new Promise((r) => this.server.listen(0, "127.0.0.1", r));
    return `http://127.0.0.1:${this.server.address().port}`;
  }

  update(message) {
    // Sending the bot a message, Start included, starts it.
    if (message.from?.id) this.started.add(message.from.id);
    this.updates.push({ update_id: this.nextUpdate++, message: { message_id: this.nextUpdate, date: 0, ...message } });
  }
}

// initData as Telegram signs it for this bot.
function initData(user) {
  const fields = { auth_date: String(Math.floor(Date.now() / 1000)), query_id: "test", user: JSON.stringify(user) };
  const check = Object.keys(fields).sort().map((k) => `${k}=${fields[k]}`).join("\n");
  const secret = crypto.createHmac("sha256", "WebAppData").update(TOKEN).digest();
  const hash = crypto.createHmac("sha256", secret).update(check).digest("hex");
  return new URLSearchParams({ ...fields, hash }).toString();
}

// ---- Telegram wallet apps -------------------------------------------------

// The account's CloudStorage, shared by its devices.
const clouds = new Map();

function cloudOf(id) {
  if (!clouds.has(id)) clouds.set(id, new Map());
  return clouds.get(id);
}

class TgApp {
  // `browser`: the browser wallet instead, with no Telegram, at `location`.
  constructor(user, bundlePath, net, { browser = false, location = undefined } = {}) {
    this.user = user;
    this.browser = browser;
    this.location = location;
    this.addr = `tg:${user.id}`;
    this.bundle = bundlePath;
    this.network = net;
    this.storage = { local: {}, session: {} };
    this.device = {};
    this.secure = {};
    this.calls = new Map();
    this.ids = 0;
    this.events = [];
    this.links = [];
  }

  async open() {
    const worker = new Worker(new URL("./tg-worker.mjs", import.meta.url), {
      workerData: {
        bundle: this.bundle,
        network: this.network,
        initData: initData(this.user),
        user: this.user,
        storage: this.storage,
        device: this.device,
        secure: this.secure,
        browser: this.browser,
        location: this.location,
      },
    });
    this.worker = worker;
    const cloud = cloudOf(this.user.id);
    await new Promise((resolve, reject) => {
      worker.once("error", (e) => {
        console.error(`[${this.user.first_name}'s app] ${e.stack}`);
        reject(e);
      });
      worker.on("message", (m) => {
        if (m.t === "ready") resolve();
        else if (m.t === "result") {
          const call = this.calls.get(m.id);
          this.calls.delete(m.id);
          if ("err" in m) call?.reject(new Error(m.err));
          else call?.resolve(m.ok);
        } else if (m.t === "dump") this.calls.get(m.id)?.resolve(m);
        else if (m.t === "cloud") {
          const [a, b] = m.args;
          let value = true;
          if (m.method === "setItem") cloud.set(a, String(b));
          else if (m.method === "getItem") value = cloud.get(a) ?? "";
          else if (m.method === "getItems") value = Object.fromEntries(a.map((k) => [k, cloud.get(k) ?? ""]));
          else if (m.method === "removeItems") for (const k of a) cloud.delete(k);
          else if (m.method === "getKeys") value = [...cloud.keys()];
          worker.postMessage({ t: "cloudres", id: m.id, value });
        } else if (m.t === "event") {
          if (process.env.DEBUG) console.error(`[${this.user.first_name}] event ${JSON.stringify(m.event).slice(0, 160)}`);
          this.events.push(m.event);
        }
        else if (m.t === "link") this.links.push(m.url);
      });
    });
  }

  call(fn, ...args) {
    const id = ++this.ids;
    return new Promise((resolve, reject) => {
      this.calls.set(id, { resolve, reject });
      this.worker.postMessage({ t: "call", id, fn, args });
    });
  }

  async close() {
    if (!this.worker) return;
    const id = ++this.ids;
    const dumped = new Promise((resolve) => this.calls.set(id, { resolve, reject: resolve }));
    this.worker.postMessage({ t: "dump", id });
    const dump = await Promise.race([dumped, sleep(3000).then(() => null)]);
    if (dump?.storage) {
      this.storage = dump.storage;
      this.device = dump.device;
      this.secure = dump.secure;
    }
    await this.worker.terminate();
    this.worker = null;
  }
}

// ---- The run --------------------------------------------------------------

let stopNode = () => {};
let fake;
let relayBot;
let storeFile;
let alice;
let bob;
let bobWords;
// Every mailbox the relay bot wrote, as text, to check what it ever held.
let mailboxText = "";
let watch;

function relayBinary() {
  const found = process.env.TG_RELAY_BIN ?? ["target/debug/glass-tg-relay", "target/release/glass-tg-relay"].map((p) => path.join(ROOT, p)).find((p) => fs.existsSync(p));
  if (found) return found;
  execFileSync("cargo", ["build", "-p", "glass-tg-relay"], { cwd: ROOT, stdio: "ignore" });
  return path.join(ROOT, "target/debug/glass-tg-relay");
}

async function freePort() {
  const server = http.createServer();
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const { port } = server.address();
  await new Promise((r) => server.close(r));
  return port;
}

const balance = async (app) => (await app.call("getBalance")).available;
const contact = async (app, addr) => (await app.call("contacts")).find((c) => c.id === addr);

before(async () => {
  stopNode = await ensureNode();
  fake = new FakeTelegram();
  const api = await fake.listen();
  const port = await freePort();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "tg-relay-"));
  storeFile = path.join(dir, "store.json");
  relayBot = spawn(relayBinary(), ["--app-url", "https://wallet.test/app", "--listen", `127.0.0.1:${port}`, "--data", storeFile, "--api", api], {
    env: { ...process.env, TG_BOT_TOKEN: TOKEN },
    stdio: process.env.DEBUG ? "inherit" : "ignore",
  });
  const relay = `http://127.0.0.1:${port}`;
  await until(async () => (await fetch(`${relay}/health`).catch(() => null))?.ok, { timeout: 20000, what: "the relay bot" });
  watch = setInterval(() => {
    try {
      mailboxText += fs.readFileSync(storeFile, "utf8");
    } catch {}
  }, 100);
  // The Telegram build names the courier (a browser wallet pays its
  // requests through it) and the browser wallet's page (its contact links).
  const net = { ...network, courier: COURIER, relay, bot: "https://t.me/test_wallet_bot", wallet: "https://wallet.test/" };
  const out = await bundle("telegram-wallet", { entry: "tg-entry.mjs", define: { TELEGRAM: "true" } });
  alice = new TgApp({ id: 101, first_name: "Alice" }, out, net);
  bob = new TgApp({ id: 202, first_name: "Bob" }, out, net);
  fake.started.add(101);
  fake.started.add(202);
  await Promise.all([alice.open(), bob.open()]);
  await Promise.all([alice.call("createWallet"), bob.call("createWallet")]);
  bobWords = await bob.call("storedMnemonic");
}, { timeout: 180000 });

after(async () => {
  clearInterval(watch);
  for (const app of [alice, bob]) await app?.close();
  relayBot?.kill();
  fake?.server.close();
  stopNode();
});

test("a new wallet keeps its words in secure storage and a sealed copy in the cloud", { timeout: 30000 }, async () => {
  assert.equal(await balance(alice), DEMO);
  await until(async () => {
    await alice.close();
    await alice.open();
    return alice.secure.glass_words && alice.device.glass_local;
  }, { timeout: 15000, what: "the words and the mirror on Alice's device" });
  assert.equal(alice.secure.glass_words.split(" ").length, 12);
  assert.ok(!alice.device.glass_local.includes(alice.secure.glass_words.split(" ")[0]), "the mirror is sealed");
  await until(() => cloudOf(101).has("sync_index"), { what: "Alice's copy in the cloud" });
  await alice.call("unlockStored");
});

test("picking a contact in Telegram pairs the two wallets without the bot seeing a wallet key", { timeout: 90000 }, async () => {
  await alice.call("pickContact");
  const picker = fake.sent.findLast((m) => m.chat_id === 101 && m.reply_markup?.keyboard);
  assert.equal(picker?.reply_markup.keyboard[0][0].request_users.max_quantity, 1);
  // Alice picks Bob in Telegram's picker.
  fake.update({ chat: { id: 101, type: "private" }, from: { id: 101, first_name: "Alice" }, users_shared: { request_id: 1, users: [{ user_id: 202, first_name: "Bob" }] } });
  await until(async () => (await contact(alice, "tg:202"))?.key && (await contact(bob, "tg:101"))?.key, { timeout: 60000, what: "Alice and Bob to be contacts" });
  assert.equal((await contact(alice, "tg:202")).name, "Bob");
  assert.equal((await contact(bob, "tg:101")).name, "Alice");
  const keys = [(await contact(alice, "tg:202")).key, (await contact(bob, "tg:101")).key];
  assert.ok(mailboxText.includes("hello_card"), "the pairing went through the bot");
  for (const key of keys) assert.ok(!mailboxText.includes(key), "no wallet key in the bot's mailboxes");
  assert.ok(fake.sent.some((m) => m.chat_id === 202 && m.text === "Alice wants to add you as a contact. Open your wallet to accept."), "Bob was told who is adding him");
  // The bot sent the hello at the pick, under the key Alice's wallet gave
  // with it: Alice was not asked to open her wallet again.
  assert.ok(fake.sent.some((m) => m.chat_id === 101 && /^Asked Bob to add you back/.test(m.text)), "Alice was told it is on its way");
  assert.ok(!fake.sent.some((m) => m.chat_id === 101 && /Open it to finish/.test(m.text)));
});

test("a payment to a contact reaches them through the bot and is credited", { timeout: 120000 }, async () => {
  await alice.call("payTo", "tg:202", 5, "");
  // A heads-up as soon as the publisher has promised to publish it: shown
  // as incoming from Alice, unless the proof came in the same collection.
  await until(() => bob.events.some((e) => e.type === "incoming_announced"), { timeout: 30000, what: "Bob to hear the payment is coming" });
  const heads = (await bob.call("getHistory")).transfers.find((t) => t.status === "PRECONFIRMED");
  if (heads) assert.deepEqual([heads.amount, heads.payer], [5, "Alice"]);
  await until(async () => (await balance(bob)) === DEMO + 5, { timeout: 90000, what: "Bob to be credited" });
  for (const text of ["Alice is paying you.", "Alice paid you. Open your wallet to receive it."]) {
    assert.ok(fake.sent.some((m) => m.chat_id === 202 && m.text === text), `Bob was told: ${text}`);
  }
  // Once credited, it is no longer shown as coming.
  assert.ok(!(await bob.call("getHistory")).transfers.some((t) => t.status === "PRECONFIRMED"));
  assert.equal(await balance(alice), DEMO - 5);
  // Handled messages leave the bot.
  await until(() => {
    const saved = JSON.parse(fs.readFileSync(storeFile, "utf8"));
    return !Object.values(saved.boxes ?? {}).some((items) => items.length);
  }, { timeout: 20000, what: "the mailboxes to empty" });
});

test("an invite shared in a group pairs whoever starts the bot with it, without a pick", { timeout: 90000 }, async () => {
  const link = await alice.call("inviteFriends");
  const shared = new URL(alice.links.at(-1));
  assert.equal(shared.searchParams.get("url"), link, "the invite went to the share sheet");
  const code = new URL(link).searchParams.get("start");
  assert.match(code, /^i101_[0-9a-z]+_[0-9a-f]{16}$/);
  // Carol, who has never used the bot, taps it in the group and starts it.
  assert.ok(!fake.started.has(303));
  fake.update({ chat: { id: 303, type: "private" }, from: { id: 303, first_name: "Carol" }, text: `/start ${code}` });
  await until(() => fake.sent.some((m) => m.chat_id === 303 && /^Alice invited you/.test(m.text)), { timeout: 15000, what: "Carol's welcome" });
  const carol = new TgApp({ id: 303, first_name: "Carol" }, alice.bundle, alice.network);
  await carol.open();
  try {
    await carol.call("createWallet");
    await until(async () => (await contact(carol, "tg:101"))?.key && (await contact(alice, "tg:303"))?.key, { timeout: 60000, what: "Carol and Alice to be contacts" });
    assert.equal((await contact(alice, "tg:303")).name, "Carol");
    // A forged invite (another inviter under the same signature) does nothing.
    fake.update({ chat: { id: 404, type: "private" }, from: { id: 404, first_name: "Dan" }, text: `/start ${code.replace("i101_", "i202_")}` });
    await until(() => fake.sent.some((m) => m.chat_id === 404 && /expired/.test(m.text)), { timeout: 15000, what: "Dan to be told the invite is not good" });
  } finally {
    await carol.close();
  }
});

test("picking someone who never started the bot gives a button that types them an invite", { timeout: 60000 }, async () => {
  assert.ok(!fake.started.has(505));
  fake.update({ chat: { id: 101, type: "private" }, from: { id: 101, first_name: "Alice" }, users_shared: { request_id: 1, users: [{ user_id: 505, first_name: "Dan", username: "dan_k" }] } });
  const told = await until(() => fake.sent.find((m) => m.chat_id === 101 && m.reply_markup?.inline_keyboard?.[0]?.[0]?.text === "Invite Dan"), { timeout: 30000, what: "Alice to get an invite button for Dan" });
  assert.match(told.text, /^Dan has not opened the wallet bot yet/);
  const url = new URL(told.reply_markup.inline_keyboard[0][0].url);
  assert.equal(url.origin + url.pathname, "https://t.me/dan_k", "the chat with Dan");
  const code = /\?start=(i101_[0-9a-z]+_[0-9a-f]{16})$/.exec(url.searchParams.get("text"))?.[1];
  assert.ok(code, "Alice's own invite, typed in");
  // Dan taps it: Alice is his contact once his wallet is made.
  fake.update({ chat: { id: 505, type: "private" }, from: { id: 505, first_name: "Dan" }, text: `/start ${code}` });
  await until(() => fake.sent.some((m) => m.chat_id === 505 && /^Alice invited you/.test(m.text)), { timeout: 15000, what: "Dan's welcome" });
});

test("a new device opens the wallet from the cloud with the 12 words", { timeout: 60000 }, async () => {
  await sleep(3000);
  const phone = new TgApp(bob.user, bob.bundle, bob.network);
  await phone.open();
  try {
    assert.equal(await phone.call("walletSynced"), true);
    await phone.call("unlockSynced", bobWords);
    assert.equal(await balance(phone), DEMO + 5);
    assert.equal((await contact(phone, "tg:101"))?.name, "Alice");
  } finally {
    await phone.close();
  }
});

test("an app whose page storage the client cleared comes back from the device mirror", { timeout: 60000 }, async () => {
  await sleep(3000);
  await alice.close();
  alice.storage = { local: {}, session: {} };
  await alice.open();
  assert.equal(await alice.call("hasStoredWallet"), true);
  await alice.call("unlockStored");
  assert.equal(await balance(alice), DEMO - 5);
  assert.ok((await contact(alice, "tg:202"))?.key, "Bob is still a contact");
});

test("a browser wallet and a Telegram wallet pay each other's requests, and add each other by a contact link", { timeout: 300000 }, async () => {
  const out = await bundle("browser-wallet", { entry: "browser-entry.mjs", define: { XDC: "false", BRIDGE: "false", CHAT: "true" } });
  const dana = new TgApp({ id: 0, first_name: "Dana" }, out, { ...network, courier: COURIER }, { browser: true, location: { origin: "https://wallet.test", pathname: "/", href: "https://wallet.test/" } });
  await dana.open();
  try {
    await dana.call("createWallet");
    const start = await balance(alice);
    // Part one: a request, pasted. Telegram's names the courier, so the
    // browser wallet's proof reaches it; the browser's is paid from
    // Telegram the same way.
    const aliceRequest = (await alice.call("createLightningInvoice", { amount_sats: 0 })).encoded_invoice;
    assert.ok((await dana.call("parseRequest", aliceRequest)).courier, "a Telegram request names the courier");
    await dana.call("payLightningInvoice", { invoice: aliceRequest, amount_sats: 3 });
    await until(async () => (await balance(alice)) === start + 3, { timeout: 90000, what: "Alice to be credited from the browser" });
    const danaRequest = (await dana.call("createLightningInvoice", { amount_sats: 0 })).encoded_invoice;
    await alice.call("payLightningInvoice", { invoice: danaRequest, amount_sats: 2 });
    await until(async () => (await balance(dana)) === DEMO - 3 + 2, { timeout: 90000, what: "Dana to be credited from Telegram" });

    // Part two: Alice's contact link, opened in Dana's browser wallet.
    const link = await alice.call("makeContactLink");
    assert.ok(link.startsWith("https://wallet.test/#contact="), "a Telegram link opens the browser wallet");
    const read = await dana.call("readContactLink", link);
    assert.equal(read.name, "Alice");
    assert.ok((await dana.call("telegramLinkFor", link)).startsWith("https://t.me/test_wallet_bot?startapp=c"), "the link opens in the Telegram wallet too");
    await dana.call("setMyName", "Dana");
    const accepted = await dana.call("acceptContactLink", link);
    assert.equal(accepted.name, "Alice");
    assert.equal((await contact(dana, accepted.addr)).waiting, true, "waiting for Alice's wallet to answer");
    const danaAddr = (await until(async () => (await alice.call("contacts")).find((c) => c.route === "courier" && c.name === "Dana"), { timeout: 60000, what: "Dana in Alice's contacts" })).id;
    await until(async () => !(await contact(dana, accepted.addr))?.waiting, { timeout: 60000, what: "Alice's card to reach Dana" });
    assert.equal((await contact(alice, danaAddr)).route, "courier");
    // Dana names Alice her own way; Alice's later cards keep to it.
    await dana.call("renameContact", accepted.addr, "Alice T");
    assert.ok(alice.events.some((e) => e.type === "contact_added" && e.name === "Dana"));
    // Through the courier, not the bot: nothing of it in the mailboxes.
    assert.ok(!mailboxText.includes(danaAddr.slice(2)), "the bot never saw Dana's key");

    // Paying by the spare each card left, both ways.
    const aliceBefore = await balance(alice);
    await dana.call("payTo", accepted.addr, 4, "");
    await until(async () => (await balance(alice)) === aliceBefore + 4, { timeout: 90000, what: "Alice to be paid by her contact" });
    const danaBefore = await balance(dana);
    await alice.call("payTo", danaAddr, 1, "");
    await until(async () => (await balance(dana)) === danaBefore + 1, { timeout: 90000, what: "Dana to be paid by her contact" });
    // The spare Dana used came back: Alice's wallet sent a new one.
    await until(async () => JSON.parse((await dana.call("storageGet", "glass_chat_contacts")) || "{}")[accepted.addr]?.spare, { timeout: 60000, what: "a new spare from Alice" });
    assert.equal((await contact(dana, accepted.addr)).name, "Alice T", "a new card keeps the name Dana gave");

    // Asking: Alice asks Dana, whose browser wallet shows it in its inbox.
    await alice.call("requestFrom", danaAddr, 2, "lunch");
    const asked = await until(async () => (await dana.call("inbox")).find((e) => e.from === "Alice T" && e.memo === "lunch"), { timeout: 60000, what: "Alice's ask in Dana's inbox" });
    assert.equal(asked.untrusted, false);
    const aliceAsked = await balance(alice);
    await dana.call("payLightningInvoice", { invoice: asked.request, amount_sats: 2 });
    await until(async () => (await balance(alice)) === aliceAsked + 2, { timeout: 90000, what: "Alice to be paid what she asked" });
    assert.equal((await dana.call("inbox")).length, 0, "a paid request leaves the inbox");
    assert.ok((await dana.call("getHistory")).transfers.some((t) => t.direction === "OUTGOING" && t.payee === "Alice T"), "Dana's history names whom she paid");

    // Dana removes Alice: gone from her contacts, and what Alice sends
    // afterwards opens under no key Dana holds.
    await dana.call("removeContact", accepted.addr);
    assert.equal(await contact(dana, accepted.addr), undefined);
    await alice.call("requestFrom", danaAddr, 1, "after");
    await sleep(15000);
    assert.ok(!(await dana.call("inbox")).some((e) => e.memo === "after"), "a removed contact's request is dropped");
  } finally {
    await dana.close();
  }
});

// Alice's entry for Bob as her page keeps it (spare request included),
// read from the page's storage as her app leaves it on closing.
async function storedContact(app, addr) {
  await app.close();
  const entry = JSON.parse(app.storage.local.glass_chat_contacts || "{}")[addr];
  await app.open();
  await app.call("unlockStored");
  return entry;
}

test("deleting a wallet leaves nothing of it with Telegram, the bot or the page", { timeout: 90000 }, async () => {
  assert.ok(cloudOf(202).has("sync_index"), "Bob's copy is in the cloud before");
  const before = await storedContact(alice, "tg:202");
  assert.ok(before?.key && before.spare, "Alice holds Bob's key and a request to pay him by");
  // Bob's phone has the wallet too, and is closed while he deletes it.
  const phone = new TgApp(bob.user, bob.bundle, bob.network);
  await phone.open();
  await phone.call("unlockSynced", bobWords);
  await phone.close();
  await bob.call("deleteWallet");
  // In the cloud, only a marker sealed under the old words: it holds no
  // wallet, so the account starts again at Create.
  const index = JSON.parse(cloudOf(202).get("sync_index") || "[]");
  assert.deepEqual(index.map((e) => e.k), ["gone"], "a gone marker in the copies' place");
  assert.deepEqual(
    [...cloudOf(202).keys()].filter((k) => k.startsWith("sync_") && k !== "sync_index").sort(),
    index.flatMap((e) => Array.from({ length: e.n }, (_, i) => `sync_${e.id}_${i}`)).sort(),
    "no copies in the cloud",
  );
  await bob.close();
  assert.equal(bob.device.glass_local, undefined, "no mirror on the device");
  assert.equal(bob.device.glass_words, undefined);
  assert.equal(bob.secure.glass_words, undefined, "no words in secure storage");
  assert.deepEqual(Object.keys(bob.storage.local).filter((k) => k.startsWith("glass_")), [], "nothing in the page's storage");
  await bob.open();
  assert.equal(await bob.call("hasStoredWallet"), false);
  assert.equal(await bob.call("walletSynced"), false, "nothing to open with the words");
  await bob.call("createWallet");
  assert.equal(await balance(bob), DEMO, "a fresh wallet");

  // Alice was told, sealed under Bob's old key: Bob stays a contact with
  // nothing left to pay him by.
  await until(async () => (await contact(alice, "tg:202"))?.gone, { timeout: 20000, what: "Alice to hear Bob deleted his wallet" });
  assert.equal((await contact(alice, "tg:202")).key, null);
  assert.ok(alice.events.some((e) => e.type === "contact_gone" && e.name === "Bob"));
  assert.ok(fake.sent.some((m) => m.chat_id === 101 && m.text === "Bob deleted their wallet. Payments to them stop until they add you again."), "Alice was notified");
  await assert.rejects(alice.call("payTo", "tg:202", 1, ""), "no paying a deleted wallet");

  // Bob adds Alice again from his new wallet: her entry for him takes the
  // new key and a request of the new wallet, and says he has a new wallet.
  fake.update({ chat: { id: 202, type: "private" }, from: { id: 202, first_name: "Bob" }, users_shared: { request_id: 1, users: [{ user_id: 101, first_name: "Alice" }] } });
  await until(async () => (await contact(alice, "tg:202"))?.key && (await contact(bob, "tg:101"))?.key, { timeout: 60000, what: "Bob and Alice to pair again" });
  const renewed = await contact(alice, "tg:202");
  assert.notEqual(renewed.key, before.key, "Bob's new wallet's key");
  assert.equal(renewed.gone, false);
  assert.ok(renewed.renewed, "marked as a new wallet");
  assert.ok(alice.events.some((e) => e.type === "contact_renewed" && e.name === "Bob"));
  const after = await storedContact(alice, "tg:202");
  assert.ok(after.spare && after.spare !== before.spare, "the old wallet's request is gone");
  assert.equal((await contact(bob, "tg:101")).renewed, null, "Alice's wallet is the one Bob knew");

  // The phone opens the deleted wallet: it learns it was deleted, steps
  // aside (the mailbox is the new wallet's), and goes from the phone alone.
  await phone.open();
  try {
    await phone.call("unlockStored");
    await until(async () => (await phone.call("walletDisplaced")) === "deleted", { timeout: 20000, what: "the phone to learn its wallet was deleted" });
    await assert.rejects(phone.call("payTo", "tg:101", 1, ""), /deleted on another device/);
    const told = fake.sent.filter((m) => m.chat_id === 101 && /deleted their wallet/.test(m.text)).length;
    const cloudBefore = cloudOf(202).get("sync_index");
    await phone.call("deleteWallet");
    await phone.close();
    await phone.open();
    assert.equal(await phone.call("hasStoredWallet"), false, "gone from the phone");
    assert.equal(await phone.call("walletSynced"), true, "the account's new wallet is still in the cloud");
    assert.equal(cloudOf(202).get("sync_index"), cloudBefore, "the cloud untouched");
    assert.equal(fake.sent.filter((m) => m.chat_id === 101 && /deleted their wallet/.test(m.text)).length, told, "contacts not told twice");
    assert.equal(await balance(bob), DEMO, "Bob's new wallet still works");

    // A second wallet on the account (one made before the app refused a
    // second, say): made on the phone while the cloud looks empty, then
    // the cloud holds Bob's entries and, after them, its own. Its claim is
    // the last: Bob's wallet steps aside, and Use here takes it back.
    const cloud = cloudOf(202);
    const saved = new Map(cloud);
    await phone.close();
    cloud.clear();
    await phone.open();
    await phone.call("createWallet");
    await until(() => cloud.has("sync_index"), { what: "the phone's wallet in the cloud" });
    await sleep(1500);
    const theirs = JSON.parse(cloud.get("sync_index"));
    for (const [k, v] of saved) if (k !== "sync_index") cloud.set(k, v);
    cloud.set("sync_index", JSON.stringify([...JSON.parse(saved.get("sync_index")), ...theirs]));
    await until(async () => (await bob.call("walletDisplaced")) === "other", { timeout: 20000, what: "Bob's wallet to step aside" });
    await assert.rejects(bob.call("payTo", "tg:101", 1, ""), /another wallet/);
    await bob.call("useWalletHere");
    assert.equal(await bob.call("walletSyncMode"), "active");
    await until(async () => (await phone.call("walletDisplaced")) === "other", { timeout: 20000, what: "the phone's wallet to step aside" });
  } finally {
    await phone.close();
  }
});
